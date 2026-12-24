package com.oneforall.oneforall.ui

import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBars
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Add
import androidx.compose.material.icons.filled.Download
import androidx.compose.material.icons.filled.Public
import androidx.compose.material.icons.filled.Security
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material.icons.outlined.Download
import androidx.compose.material.icons.outlined.Settings
import androidx.compose.material3.FloatingActionButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationRail
import androidx.compose.material3.NavigationRailItem
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.windowsizeclass.WindowWidthSizeClass
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.zIndex
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.oneforall.oneforall.R
import com.oneforall.oneforall.ui.browser.BrowserScreen
import com.oneforall.oneforall.ui.downloads.AddDownloadBottomSheet
import com.oneforall.oneforall.ui.downloads.DownloadsScreen
import com.oneforall.oneforall.ui.downloads.TaskDetailsScreen
import com.oneforall.oneforall.ui.settings.SettingsCategory
import com.oneforall.oneforall.ui.settings.SettingsHubScreen
import com.oneforall.oneforall.ui.settings.SettingsSubScreenHost
import com.oneforall.oneforall.ui.theme.LocalOneForAllSpacing

enum class RootDestination(
  val titleRes: Int,
  val selectedIcon: ImageVector,
  val unselectedIcon: ImageVector,
) {
  DOWNLOADS(R.string.nav_downloads, Icons.Filled.Download, Icons.Outlined.Download),
  SETTINGS(R.string.nav_settings, Icons.Filled.Settings, Icons.Outlined.Settings),
}

/**
 * Adaptive Material 3 Expressive root scaffold for One for all.
 *
 * - Compact Small Top Bar (`50.dp` + status bar insets)
 * - Compact Small Bottom Navigation Bar (`56.dp` + navigation bar insets) with ONLY Downloads & Settings
 *   (switches to NavigationRail on Medium/Expanded large screens)
 * - Download top-right actions: compact pill Orbot toggle chip + `Spacer(8.dp)` + Browser icon button
 * - Browser stays completely uninitialized/paused until the user taps the Browser icon.
 */
@Composable
fun AppScaffold(
  viewModel: OneForAllViewModel,
  widthSizeClass: WindowWidthSizeClass,
  onRequestNotificationPermission: () -> Unit,
  browserContent: (@Composable (onClose: () -> Unit) -> Unit)? = null,
) {
  val snapshot by viewModel.snapshot.collectAsStateWithLifecycle()
  val isRefreshingTrackers by viewModel.isRefreshingTrackers.collectAsStateWithLifecycle()
  val isRefreshingFilters by viewModel.isRefreshingFilters.collectAsStateWithLifecycle()
  val toastMessage by viewModel.toastMessage.collectAsStateWithLifecycle()
  val batteryOptBannerDismissed by viewModel.batteryOptBannerDismissed.collectAsStateWithLifecycle()

  val snackbarHostState = remember { SnackbarHostState() }
  LaunchedEffect(toastMessage) {
    val msg = toastMessage ?: return@LaunchedEffect
    snackbarHostState.showSnackbar(msg)
    viewModel.clearToastMessage()
  }

  var activeRoot by rememberSaveable { mutableStateOf(RootDestination.DOWNLOADS) }
  var selectedTaskId by rememberSaveable { mutableStateOf<String?>(null) }
  var selectedSettingsCategory by rememberSaveable { mutableStateOf<SettingsCategory?>(null) }
  var isBrowserOpen by rememberSaveable { mutableStateOf(false) }
  var browserMounted by rememberSaveable { mutableStateOf(false) }
  var showAddDownloadDialog by rememberSaveable { mutableStateOf(false) }
  var fabLaunchContext by remember { mutableStateOf<FabOverlayLaunchContext?>(null) }

  LaunchedEffect(isBrowserOpen) {
    if (isBrowserOpen && !browserMounted) {
      browserMounted = true
    }
  }

  // Drive Rust's dedicated 250ms live telemetry poller strictly while TaskDetailsScreen is open.
  LaunchedEffect(selectedTaskId, isBrowserOpen) {
    viewModel.setObservedStatsTask(if (!isBrowserOpen) selectedTaskId else null)
  }

  val shouldMountBrowser = browserMounted || isBrowserOpen
  val useNavigationRail = widthSizeClass != WindowWidthSizeClass.Compact
  val inspectedTask =
    selectedTaskId?.let { id -> snapshot.tasks.firstOrNull { it.id == id } }
  val openCategory = selectedSettingsCategory

  if (!isBrowserOpen && selectedTaskId != null && inspectedTask == null) {
    selectedTaskId = null
  }

  Box(modifier = Modifier.fillMaxSize()) {
    // Primary app content (kept above hidden BrowserScreen so touches and semantics route cleanly)
    Box(modifier = Modifier.fillMaxSize().zIndex(if (isBrowserOpen) -1f else 0f)) {
      if (!isBrowserOpen && selectedTaskId != null && inspectedTask != null) {
        TaskDetailsScreen(
          task = inspectedTask,
          snapshot = snapshot,
          liveStatsFlow = viewModel.observedTaskStats,
          onBack = { selectedTaskId = null },
          onPauseResume = viewModel::pauseOrResume,
          onSetExpectedChecksum = viewModel::setExpectedChecksum,
          onTriggerVerifyAndRepair = viewModel::triggerChecksumVerifyAndRepair,
        )
      } else if (!isBrowserOpen && openCategory != null) {
        SettingsSubScreenHost(
          category = openCategory,
          snapshot = snapshot,
          isRefreshingTrackers = isRefreshingTrackers,
          isRefreshingFilters = isRefreshingFilters,
          onBack = { selectedSettingsCategory = null },
          onSaveSettings = viewModel::saveSettings,
          onRefreshTrackers = viewModel::refreshTrackers,
          onAddTrackerSub = viewModel::addTrackerSub,
          onRemoveTrackerSub = viewModel::removeTrackerSub,
          onToggleTrackerSub = viewModel::toggleTrackerSub,
          onSaveCustomTrackers = viewModel::saveCustomTrackers,
          onSetSiteAdblock = viewModel::setSiteAdblock,
          onRefreshAdblockFilters = viewModel::refreshAdblockFilters,
        )
      } else if (!isBrowserOpen) {
        Scaffold(
          snackbarHost = { SnackbarHost(hostState = snackbarHostState) },
          contentWindowInsets = WindowInsets(0, 0, 0, 0),
          topBar = {
            CompactMainTopBar(
              title =
                when (activeRoot) {
                  RootDestination.DOWNLOADS -> stringResource(R.string.app_name)
                  RootDestination.SETTINGS -> stringResource(R.string.nav_settings)
                },
              showDownloadActions = activeRoot == RootDestination.DOWNLOADS,
              orbotEnabled = snapshot.torSocks5hEnabled,
              onToggleOrbot = { viewModel.setOrbotEnabled(!snapshot.torSocks5hEnabled) },
              onOpenBrowser = {
                browserMounted = true
                isBrowserOpen = true
              },
            )
          },
    bottomBar = {
      if (!useNavigationRail) {
        CompactBottomNavBar(
          selected = activeRoot,
          onSelect = { activeRoot = it },
        )
      }
    },
    floatingActionButton = {
      if (activeRoot == RootDestination.DOWNLOADS) {
        FloatingActionButton(
          onClick = {
            // Capture RAM-cached clipboard URL & sniffed browser assets in <0.1ms (zero Binder IPC!)
            fabLaunchContext =
              FabOverlayLaunchContext(
                initialClipboardUrl = viewModel.cachedClipboardUrl.value,
                defaultConnections = snapshot.settings.defaultConnections,
                savePath = snapshot.settings.defaultDownloadDir,
                sniffedAssets = viewModel.getInstantSniffedAssets(),
              )
            showAddDownloadDialog = true
          },
          containerColor = MaterialTheme.colorScheme.primaryContainer,
          contentColor = MaterialTheme.colorScheme.onPrimaryContainer,
          modifier = Modifier.testTag("add_download_fab"),
        ) {
          Icon(
            imageVector = Icons.Filled.Add,
            contentDescription = stringResource(R.string.action_add_download),
          )
        }
      }
    },
  ) { innerPadding ->
    Row(modifier = Modifier.fillMaxSize().padding(innerPadding)) {
      if (useNavigationRail) {
        NavigationRail(
          containerColor = MaterialTheme.colorScheme.surfaceContainerLow,
          modifier = Modifier.fillMaxHeight().testTag("adaptive_navigation_rail"),
        ) {
          Spacer(modifier = Modifier.height(8.dp))
          RootDestination.entries.forEach { dest ->
            val isSelected = activeRoot == dest
            NavigationRailItem(
              selected = isSelected,
              onClick = { activeRoot = dest },
              icon = {
                Icon(
                  imageVector = if (isSelected) dest.selectedIcon else dest.unselectedIcon,
                  contentDescription = stringResource(dest.titleRes),
                )
              },
              label = { Text(stringResource(dest.titleRes)) },
              modifier = Modifier.testTag("rail_item_${dest.name.lowercase()}"),
            )
          }
        }
      }

      AnimatedContent(
        targetState = activeRoot,
        transitionSpec = {
          val movingForward = targetState.ordinal > initialState.ordinal
          val offsetSign = if (movingForward) 1 else -1
          (fadeIn(animationSpec = tween(220, easing = FastOutSlowInEasing)) +
            slideInHorizontally(animationSpec = tween(220, easing = FastOutSlowInEasing)) {
              offsetSign * (it / 16)
            }) togetherWith
            (fadeOut(animationSpec = tween(160, easing = FastOutSlowInEasing)) +
              slideOutHorizontally(animationSpec = tween(160, easing = FastOutSlowInEasing)) {
                -offsetSign * (it / 16)
              })
        },
        label = "root_destination_transition",
        modifier = Modifier.weight(1f).fillMaxSize(),
      ) { destination ->
        when (destination) {
          RootDestination.DOWNLOADS ->
            DownloadsScreen(
              tasks = snapshot.tasks,
              continueDownloadsScreenOff = snapshot.settings.continueDownloadsScreenOff,
              batteryOptBannerDismissed = batteryOptBannerDismissed,
              onDismissBatteryBanner = viewModel::dismissBatteryOptBanner,
              onOpenTaskDetails = { id -> selectedTaskId = id },
              onPauseResumeTask = viewModel::pauseOrResume,
              onPauseResumeTasks = viewModel::pauseOrResumeTasks,
              onDeleteTasks = viewModel::deleteTasks,
              onUpdateTaskUrl = viewModel::updateTaskUrl,
              onRenameTask = viewModel::renameTask,
            )
          RootDestination.SETTINGS ->
            SettingsHubScreen(
              snapshot = snapshot,
              onSelectCategory = { cat -> selectedSettingsCategory = cat },
              onSaveSettings = viewModel::saveSettings,
            )
        }
      }
    }
  }
      }

  // Isolated leaf overlay host so 250ms download ticks NEVER recompose the open FAB sheet!
  if (!isBrowserOpen && showAddDownloadDialog) {
    val launchCtx =
      fabLaunchContext
        ?: FabOverlayLaunchContext(
          initialClipboardUrl = viewModel.cachedClipboardUrl.value,
          defaultConnections = snapshot.settings.defaultConnections,
          savePath = snapshot.settings.defaultDownloadDir,
          sniffedAssets = viewModel.getInstantSniffedAssets(),
        )
    Box(modifier = Modifier.fillMaxSize().zIndex(2f)) {
      AddDownloadOverlayHost(
        viewModel = viewModel,
        launchContext = launchCtx,
        onRequestNotificationPermission = onRequestNotificationPermission,
        onDismiss = {
          showAddDownloadDialog = false
          fabLaunchContext = null
        },
      )
    }
  }
    }

    // On-demand lazy Browser overlay: stays uninitialized until first Browser tap, then remains
    // mounted (hidden & paused) so hardware AV1 WebView surfaces are never torn down mid-frame.
    if (shouldMountBrowser) {
      Box(
        modifier =
          Modifier.fillMaxSize()
            .zIndex(if (isBrowserOpen) 1f else -1f)
            .graphicsLayer { alpha = if (isBrowserOpen) 1f else 0f },
      ) {
        if (browserContent != null) {
          if (isBrowserOpen) {
            browserContent { isBrowserOpen = false }
          }
        } else {
          BrowserScreen(
            viewModel = viewModel,
            isVisible = isBrowserOpen,
            onRequestNotificationPermission = onRequestNotificationPermission,
            onClose = { isBrowserOpen = false },
            onOpenDownloads = {
              activeRoot = RootDestination.DOWNLOADS
              isBrowserOpen = false
            },
          )
        }
      }
    }
  }
}

private data class FabOverlayLaunchContext(
  val initialClipboardUrl: String?,
  val defaultConnections: Int,
  val savePath: String,
  val sniffedAssets: List<LocalSniffedAssetUi>,
)

@Composable
private fun AddDownloadOverlayHost(
  viewModel: OneForAllViewModel,
  launchContext: FabOverlayLaunchContext,
  onRequestNotificationPermission: () -> Unit,
  onDismiss: () -> Unit,
) {
  // Collects ONLY probe state — completely isolated from 250ms active download snapshot ticks!
  val urlProbeState by viewModel.urlProbeState.collectAsStateWithLifecycle()

  AddDownloadBottomSheet(
    probeState = urlProbeState,
    defaultConnections = launchContext.defaultConnections,
    savePath = launchContext.savePath,
    initialClipboardUrl = launchContext.initialClipboardUrl,
    sniffedAssets = launchContext.sniffedAssets,
    onReadClipboardAsync = viewModel::readClipboardTextAsync,
    onProbeUrl = { url, immediate ->
      viewModel.probeDownloadUrl(url = url, immediate = immediate)
    },
    onProbeUrlWithHeaders = { url, headers, immediate ->
      viewModel.probeDownloadUrl(url = url, headers = headers, immediate = immediate)
    },
    onClearProbe = viewModel::clearUrlProbe,
    onDismiss = {
      viewModel.clearUrlProbe()
      onDismiss()
    },
    onConfirmDirect = {
      url,
      fileName,
      originalExt,
      maxConnections,
      checksum,
      mimeType,
      knownTotalBytes,
      knownSupportsRange,
      ->
      onRequestNotificationPermission()
      viewModel.enqueueDownload(
        url = url,
        fileName = fileName,
        maxConnections = maxConnections,
        expectedChecksum = checksum,
        customHeaders = viewModel.buildBrowserContextHeaders(url),
        originalExt = originalExt,
        mimeType = mimeType,
        knownTotalBytes = knownTotalBytes,
        knownSupportsRange = knownSupportsRange,
      )
      viewModel.clearUrlProbe()
      onDismiss()
    },
    onConfirmMedia = { format, fileName, originalExt, maxConnections, videoId ->
      onRequestNotificationPermission()
      val headerTarget = format.url.ifBlank { format.webpageUrl.orEmpty() }
      viewModel.enqueueMediaDownload(
        format = format,
        suggestedFilename = fileName,
        maxConnections = maxConnections,
        videoId = videoId,
        originalExt = originalExt,
        extraHeaders =
          if (headerTarget.isNotBlank()) viewModel.buildBrowserContextHeaders(headerTarget)
          else emptyMap(),
      )
      viewModel.clearUrlProbe()
      onDismiss()
    },
  )
}

@Composable
private fun CompactMainTopBar(
  title: String,
  showDownloadActions: Boolean,
  orbotEnabled: Boolean,
  onToggleOrbot: () -> Unit,
  onOpenBrowser: () -> Unit,
) {
  val spacing = LocalOneForAllSpacing.current

  Surface(
    color = MaterialTheme.colorScheme.surface,
    tonalElevation = 1.dp,
    modifier = Modifier.fillMaxWidth().windowInsetsPadding(WindowInsets.statusBars),
  ) {
    Row(
      modifier =
        Modifier.fillMaxWidth()
          .height(spacing.topBarHeight)
          .padding(start = 14.dp, end = 6.dp),
      verticalAlignment = Alignment.CenterVertically,
    ) {
      Text(
        text = title,
        style = MaterialTheme.typography.titleMedium,
        fontWeight = FontWeight.Bold,
        maxLines = 1,
        overflow = TextOverflow.Ellipsis,
        modifier = Modifier.weight(1f),
      )

      if (showDownloadActions) {
        // 1. Compact pill Orbot On/Off toggle chip with Tor icon & active tint
        val orbotBg =
          if (orbotEnabled) {
            MaterialTheme.colorScheme.secondaryContainer
          } else {
            MaterialTheme.colorScheme.surfaceContainerHigh
          }
        val orbotFg =
          if (orbotEnabled) {
            MaterialTheme.colorScheme.onSecondaryContainer
          } else {
            MaterialTheme.colorScheme.onSurfaceVariant
          }

        Surface(
          shape = CircleShape,
          color = orbotBg,
          border =
            if (orbotEnabled) {
              BorderStroke(1.dp, MaterialTheme.colorScheme.secondary)
            } else {
              null
            },
          modifier =
            Modifier.height(34.dp)
              .clip(CircleShape)
              .clickable(onClick = onToggleOrbot)
              .testTag("top_bar_orbot_toggle"),
        ) {
          Row(
            modifier = Modifier.padding(horizontal = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(5.dp),
          ) {
            Icon(
              imageVector = Icons.Filled.Security,
              contentDescription =
                stringResource(
                  if (orbotEnabled) R.string.orbot_on_cd else R.string.orbot_off_cd
                ),
              tint = orbotFg,
              modifier = Modifier.size(16.dp),
            )
            Text(
              text = if (orbotEnabled) "${stringResource(R.string.orbot_label)} ON"
              else stringResource(R.string.orbot_label),
              style = MaterialTheme.typography.labelMedium,
              fontWeight = FontWeight.SemiBold,
              color = orbotFg,
            )
          }
        }

        // 2. Clean 8.dp spacing so Orbot pill and Browser icon never overlap
        Spacer(modifier = Modifier.width(8.dp))

        // 3. On-demand Browser IconButton (48.dp touch target)
        IconButton(
          onClick = onOpenBrowser,
          modifier = Modifier.size(48.dp).testTag("top_bar_browser_button"),
        ) {
          Icon(
            imageVector = Icons.Filled.Public,
            contentDescription = stringResource(R.string.action_open_browser),
            tint = MaterialTheme.colorScheme.primary,
          )
        }
      }
    }
  }
}

@Composable
private fun CompactBottomNavBar(
  selected: RootDestination,
  onSelect: (RootDestination) -> Unit,
) {
  val spacing = LocalOneForAllSpacing.current

  Surface(
    color = MaterialTheme.colorScheme.surfaceContainer,
    tonalElevation = 2.dp,
    modifier =
      Modifier.fillMaxWidth()
        .windowInsetsPadding(WindowInsets.navigationBars)
        .testTag("compact_bottom_nav_bar"),
  ) {
    Row(
      modifier = Modifier.fillMaxWidth().height(spacing.bottomBarHeight),
      verticalAlignment = Alignment.CenterVertically,
      horizontalArrangement = Arrangement.SpaceEvenly,
    ) {
      RootDestination.entries.forEach { dest ->
        val isSelected = selected == dest
        val tint =
          if (isSelected) MaterialTheme.colorScheme.primary
          else MaterialTheme.colorScheme.onSurfaceVariant

        Box(
          modifier =
            Modifier.weight(1f)
              .fillMaxHeight()
              .clickable { onSelect(dest) }
              .testTag("bottom_nav_${dest.name.lowercase()}"),
          contentAlignment = Alignment.Center,
        ) {
          Column(
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.Center,
          ) {
            Surface(
              shape = CircleShape,
              color =
                if (isSelected) MaterialTheme.colorScheme.primaryContainer
                else MaterialTheme.colorScheme.surfaceContainer,
            ) {
              Icon(
                imageVector = if (isSelected) dest.selectedIcon else dest.unselectedIcon,
                contentDescription = stringResource(dest.titleRes),
                tint =
                  if (isSelected) MaterialTheme.colorScheme.onPrimaryContainer else tint,
                modifier = Modifier.padding(horizontal = 14.dp, vertical = 3.dp).size(20.dp),
              )
            }
            Spacer(modifier = Modifier.height(2.dp))
            Text(
              text = stringResource(dest.titleRes),
              style = MaterialTheme.typography.labelSmall,
              fontWeight = if (isSelected) FontWeight.SemiBold else FontWeight.Normal,
              color = tint,
              maxLines = 1,
            )
          }
        }
      }
    }
  }
}
