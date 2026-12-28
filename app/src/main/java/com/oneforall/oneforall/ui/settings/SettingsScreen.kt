package com.oneforall.oneforall.ui.settings

import androidx.activity.compose.BackHandler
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
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.KeyboardArrowRight
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.Download
import androidx.compose.material.icons.filled.Hub
import androidx.compose.material.icons.filled.Language
import androidx.compose.material.icons.filled.Shield
import androidx.compose.material.icons.filled.WarningAmber
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.oneforall.oneforall.R
import com.oneforall.oneforall.nativebridge.AppSettingsDto
import com.oneforall.oneforall.nativebridge.EngineSnapshotDto
import com.oneforall.oneforall.service.BatteryOptimizationHelper
import com.oneforall.oneforall.ui.Formatters
import com.oneforall.oneforall.ui.SettingsUiState
import com.oneforall.oneforall.ui.theme.LocalOneForAllSpacing

enum class SettingsCategory(val titleRes: Int, val descRes: Int, val icon: ImageVector) {
  DOWNLOAD_ENGINE(
    R.string.settings_category_engine,
    R.string.settings_category_engine_desc,
    Icons.Filled.Download,
  ),
  NETWORK_USER_AGENT(
    R.string.settings_category_network,
    R.string.settings_category_network_desc,
    Icons.Filled.Language,
  ),
  TORRENT_PROTOCOLS(
    R.string.settings_category_torrent,
    R.string.settings_category_torrent_desc,
    Icons.Filled.Hub,
  ),
  BROWSER_ADBLOCK(
    R.string.settings_category_adblock,
    R.string.settings_category_adblock_desc,
    Icons.Filled.Shield,
  ),
}

/**
 * Categorized Settings Hub — never dumps all settings onto one screen.
 * Surfaces the Screen-Off Download Continuation card directly alongside the 4 focused categories.
 * Zero presets: always reads and persists the user's exact last saved settings via Rust SQLite.
 */
@Composable
fun SettingsHubScreen(
  settingsState: SettingsUiState,
  onRefreshMetrics: () -> Unit,
  onSelectCategory: (SettingsCategory) -> Unit,
  @Suppress("UNUSED_PARAMETER") onSaveSettings: (AppSettingsDto) -> Unit = {},
  modifier: Modifier = Modifier,
) {
  val spacing = LocalOneForAllSpacing.current
  val lifecycleOwner = LocalLifecycleOwner.current

  DisposableEffect(lifecycleOwner, onRefreshMetrics) {
    val observer = LifecycleEventObserver { _, event ->
      if (event == Lifecycle.Event.ON_RESUME) {
        onRefreshMetrics()
      }
    }
    lifecycleOwner.lifecycle.addObserver(observer)
    onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
  }

  Box(modifier = modifier.fillMaxSize(), contentAlignment = Alignment.TopCenter) {
    LazyColumn(
      modifier = Modifier.fillMaxSize().widthIn(max = 720.dp),
      contentPadding =
        PaddingValues(
          horizontal = spacing.screenHorizontal,
          vertical = spacing.itemGap,
        ),
      verticalArrangement = Arrangement.spacedBy(spacing.itemGap),
    ) {
      item(key = "battery_opt_status_card", contentType = "status") {
        BatteryOptimizationStatusCard(isBatteryExempt = settingsState.isBatteryExempt)
      }

      item(key = "engine_metrics_summary_card", contentType = "metrics") {
        EngineMetricsSummaryCard(
          cacheDirBytes = settingsState.cacheDirBytes,
          muxStagingBytes = settingsState.muxStagingBytes,
          playerJsBytes = settingsState.playerJsBytes,
          ejsBundlesBytes = settingsState.ejsBundlesBytes,
          sqliteTaskCount = settingsState.sqliteTaskCount,
          adblockRulesLoaded = settingsState.adblockRulesLoaded,
          orbotEnabled = settingsState.torSocks5hEnabled,
          orbotReachable = settingsState.orbotReachable,
          ytDlpVersion = settingsState.ytDlpVersion,
          isMetricsLoaded = settingsState.isMetricsLoaded,
        )
      }

      SettingsCategory.entries.forEach { category ->
        item(key = category.name, contentType = "category") {
          val badgeText =
            when (category) {
              SettingsCategory.DOWNLOAD_ENGINE ->
                when {
                  settingsState.settings.postChecksumEnabled ->
                    "${settingsState.settings.defaultConnections} conn • ${
                      settingsState.settings.postChecksumAlgo.uppercase()
                    }"
                  settingsState.settings.adaptiveIntegrityEnabled ->
                    "${settingsState.settings.defaultConnections} conn • Adaptive"
                  else -> "${settingsState.settings.defaultConnections} conn"
                }
              SettingsCategory.NETWORK_USER_AGENT ->
                if (settingsState.torSocks5hEnabled) "Orbot ON"
                else if (settingsState.quicEnabled) "HTTP/3" else "Direct"
              SettingsCategory.TORRENT_PROTOCOLS -> {
                val subCount =
                  settingsState.settings.torrentTrackerSubscriptions.size.coerceAtLeast(9)
                "$subCount feeds"
              }
              SettingsCategory.BROWSER_ADBLOCK ->
                if (settingsState.settings.adblockGlobalEnabled) "Active" else "Off"
            }
          val onCategoryClick =
            remember(category, onSelectCategory) { { onSelectCategory(category) } }

          SettingsCategoryCard(
            category = category,
            badgeText = badgeText,
            onClick = onCategoryClick,
          )
        }
      }
    }
  }
}

/**
 * Compact status card displaying pre-warmed Android `PowerManager.isIgnoringBatteryOptimizations`
 * state (checked off the Main thread) and a one-tap exemption button when restricted.
 */
@Composable
fun BatteryOptimizationStatusCard(
  isBatteryExempt: Boolean,
  modifier: Modifier = Modifier,
) {
  val context = LocalContext.current
  val spacing = LocalOneForAllSpacing.current

  Card(
    shape = MaterialTheme.shapes.medium,
    colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
    modifier = modifier.fillMaxWidth().testTag("setting_battery_opt_card"),
  ) {
    Column(
      modifier = Modifier.fillMaxWidth().padding(spacing.cardPadding),
      verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
      // Live Android battery optimization status badge
      Surface(
        shape = MaterialTheme.shapes.small,
        color =
          if (isBatteryExempt) {
            MaterialTheme.colorScheme.tertiaryContainer
          } else {
            MaterialTheme.colorScheme.errorContainer
          },
        modifier = Modifier.fillMaxWidth().testTag("setting_battery_opt_status_badge"),
      ) {
        Row(
          modifier = Modifier.fillMaxWidth().padding(horizontal = 10.dp, vertical = 8.dp),
          verticalAlignment = Alignment.CenterVertically,
          horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
          Icon(
            imageVector =
              if (isBatteryExempt) Icons.Filled.CheckCircle else Icons.Filled.WarningAmber,
            contentDescription = null,
            tint =
              if (isBatteryExempt) {
                MaterialTheme.colorScheme.onTertiaryContainer
              } else {
                MaterialTheme.colorScheme.onErrorContainer
              },
            modifier = Modifier.size(18.dp),
          )
          Text(
            text =
              stringResource(
                if (isBatteryExempt) {
                  R.string.battery_opt_unrestricted
                } else {
                  R.string.battery_opt_restricted
                },
              ),
            style = MaterialTheme.typography.labelMedium,
            color =
              if (isBatteryExempt) {
                MaterialTheme.colorScheme.onTertiaryContainer
              } else {
                MaterialTheme.colorScheme.onErrorContainer
              },
            modifier = Modifier.weight(1f),
          )
        }
      }

      if (!isBatteryExempt) {
        FilledTonalButton(
          onClick = {
            BatteryOptimizationHelper.launchRequestIgnoreBatteryOptimizations(context)
          },
          modifier =
            Modifier.fillMaxWidth()
              .testTag("setting_allow_unrestricted_bg_button"),
        ) {
          Text(text = stringResource(R.string.action_allow_unrestricted_bg))
        }
      }
    }
  }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun EngineMetricsSummaryCard(
  cacheDirBytes: Long,
  muxStagingBytes: Long,
  playerJsBytes: Long,
  ejsBundlesBytes: Long,
  sqliteTaskCount: Long,
  adblockRulesLoaded: Int,
  orbotEnabled: Boolean,
  orbotReachable: Boolean,
  ytDlpVersion: String,
  isMetricsLoaded: Boolean,
  modifier: Modifier = Modifier,
) {
  val spacing = LocalOneForAllSpacing.current
  val cacheLabel =
    if (isMetricsLoaded) Formatters.formatBytes(cacheDirBytes) else "…"
  val stagingLabel =
    if (isMetricsLoaded) Formatters.formatBytes(muxStagingBytes) else "…"
  val jsLabel =
    if (isMetricsLoaded) Formatters.formatBytes(playerJsBytes + ejsBundlesBytes) else "…"
  val orbotLabel =
    when {
      !orbotEnabled -> "Orbot OFF"
      !isMetricsLoaded -> "Orbot ON"
      orbotReachable -> "Orbot Ready"
      else -> "Orbot Unreachable"
    }

  Card(
    shape = MaterialTheme.shapes.medium,
    colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
    modifier = modifier.fillMaxWidth().testTag("settings_engine_metrics_card"),
  ) {
    Column(
      modifier = Modifier.fillMaxWidth().padding(spacing.cardPadding),
      verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
      FlowRow(
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        verticalArrangement = Arrangement.spacedBy(6.dp),
      ) {
        SettingsMetricPill(label = "Cache", value = cacheLabel)
        SettingsMetricPill(label = "Staging", value = stagingLabel)
        SettingsMetricPill(label = "JS/EJS", value = jsLabel)
        SettingsMetricPill(label = "Tasks", value = if (isMetricsLoaded) sqliteTaskCount.toString() else "…")
        SettingsMetricPill(label = "AdBlock", value = "$adblockRulesLoaded")
        SettingsMetricPill(label = "Tor", value = orbotLabel)
        if (ytDlpVersion.isNotEmpty()) {
          SettingsMetricPill(label = "yt-dlp", value = ytDlpVersion)
        }
      }
    }
  }
}

@Composable
private fun SettingsMetricPill(
  label: String,
  value: String,
) {
  Surface(
    shape = MaterialTheme.shapes.small,
    color = MaterialTheme.colorScheme.surfaceContainer,
  ) {
    Row(
      modifier = Modifier.padding(horizontal = 8.dp, vertical = 4.dp),
      horizontalArrangement = Arrangement.spacedBy(4.dp),
      verticalAlignment = Alignment.CenterVertically,
    ) {
      Text(
        text = label,
        style = MaterialTheme.typography.labelSmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
      )
      Text(
        text = value,
        style = MaterialTheme.typography.labelSmall,
        fontWeight = FontWeight.SemiBold,
        color = MaterialTheme.colorScheme.onSurface,
      )
    }
  }
}

@Composable
private fun SettingsCategoryCard(
  category: SettingsCategory,
  badgeText: String,
  onClick: () -> Unit,
) {
  val spacing = LocalOneForAllSpacing.current

  Card(
    shape = MaterialTheme.shapes.medium,
    colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
    modifier =
      Modifier.fillMaxWidth()
        .testTag("settings_category_${category.name.lowercase()}")
        .clickable(onClick = onClick),
  ) {
    Row(
      modifier = Modifier.fillMaxWidth().padding(spacing.cardPadding),
      verticalAlignment = Alignment.CenterVertically,
    ) {
      Surface(
        shape = MaterialTheme.shapes.small,
        color = MaterialTheme.colorScheme.primaryContainer,
        modifier = Modifier.size(44.dp),
      ) {
        Box(contentAlignment = Alignment.Center) {
          Icon(
            imageVector = category.icon,
            contentDescription = null,
            tint = MaterialTheme.colorScheme.onPrimaryContainer,
            modifier = Modifier.size(22.dp),
          )
        }
      }
      Spacer(modifier = Modifier.width(12.dp))
      Column(modifier = Modifier.weight(1f)) {
        Row(
          verticalAlignment = Alignment.CenterVertically,
          horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
          Text(
            text = stringResource(category.titleRes),
            style = MaterialTheme.typography.titleMedium,
            fontWeight = FontWeight.SemiBold,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
          )
          Surface(
            shape = MaterialTheme.shapes.extraSmall,
            color = MaterialTheme.colorScheme.surfaceContainerHigh,
          ) {
            Text(
              text = badgeText,
              style = MaterialTheme.typography.labelSmall,
              color = MaterialTheme.colorScheme.primary,
              modifier = Modifier.padding(horizontal = 6.dp, vertical = 2.dp),
            )
          }
        }
        Spacer(modifier = Modifier.height(2.dp))
        Text(
          text = stringResource(category.descRes),
          style = MaterialTheme.typography.bodySmall,
          color = MaterialTheme.colorScheme.onSurfaceVariant,
          maxLines = 2,
          overflow = TextOverflow.Ellipsis,
        )
      }
      Icon(
        imageVector = Icons.AutoMirrored.Filled.KeyboardArrowRight,
        contentDescription = null,
        tint = MaterialTheme.colorScheme.onSurfaceVariant,
      )
    }
  }
}

@Composable
fun SettingsSubScreenHost(
  category: SettingsCategory,
  snapshot: EngineSnapshotDto,
  hasAllFilesAccess: Boolean = true,
  onRefreshMetrics: () -> Unit = {},
  isRefreshingTrackers: Boolean,
  isRefreshingFilters: Boolean,
  onBack: () -> Unit,
  onSaveSettings: (AppSettingsDto) -> Unit,
  onRefreshTrackers: () -> Unit,
  onAddTrackerSub: (String) -> Unit,
  onRemoveTrackerSub: (String) -> Unit,
  onToggleTrackerSub: (String, Boolean) -> Unit,
  onSaveCustomTrackers: (String) -> Unit,
  onSetSiteAdblock: (String, Boolean) -> Unit,
  onRefreshAdblockFilters: () -> Unit,
  modifier: Modifier = Modifier,
) {
  val spacing = LocalOneForAllSpacing.current
  val lifecycleOwner = LocalLifecycleOwner.current
  BackHandler(onBack = onBack)

  DisposableEffect(lifecycleOwner, onRefreshMetrics) {
    val observer = LifecycleEventObserver { _, event ->
      if (event == Lifecycle.Event.ON_RESUME) {
        onRefreshMetrics()
      }
    }
    lifecycleOwner.lifecycle.addObserver(observer)
    onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
  }

  Column(modifier = modifier.fillMaxSize()) {
    Surface(
      color = MaterialTheme.colorScheme.surface,
      tonalElevation = 1.dp,
      modifier = Modifier.fillMaxWidth().windowInsetsPadding(WindowInsets.statusBars),
    ) {
      Row(
        modifier = Modifier.fillMaxWidth().height(spacing.topBarHeight).padding(horizontal = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
      ) {
        IconButton(
          onClick = onBack,
          modifier = Modifier.testTag("settings_sub_back_button"),
        ) {
          Icon(
            imageVector = Icons.AutoMirrored.Filled.ArrowBack,
            contentDescription = stringResource(R.string.action_back),
          )
        }
        Text(
          text = stringResource(category.titleRes),
          style = MaterialTheme.typography.titleMedium,
          fontWeight = FontWeight.SemiBold,
          maxLines = 1,
          overflow = TextOverflow.Ellipsis,
        )
      }
    }

    when (category) {
      SettingsCategory.DOWNLOAD_ENGINE ->
        DownloadEngineSettingsSubScreen(
          settings = snapshot.settings,
          hasAllFilesAccess = hasAllFilesAccess,
          onSaveSettings = onSaveSettings,
        )
      SettingsCategory.NETWORK_USER_AGENT ->
        NetworkUserAgentSettingsSubScreen(
          settings = snapshot.settings,
          onSaveSettings = onSaveSettings,
        )
      SettingsCategory.TORRENT_PROTOCOLS ->
        TorrentProtocolsSettingsSubScreen(
          settings = snapshot.settings,
          isRefreshingTrackers = isRefreshingTrackers,
          onSaveSettings = onSaveSettings,
          onRefreshTrackers = onRefreshTrackers,
          onAddTrackerSub = onAddTrackerSub,
          onRemoveTrackerSub = onRemoveTrackerSub,
          onToggleTrackerSub = onToggleTrackerSub,
          onSaveCustomTrackers = onSaveCustomTrackers,
        )
      SettingsCategory.BROWSER_ADBLOCK ->
        BrowserAdblockSettingsSubScreen(
          snapshot = snapshot,
          isRefreshingFilters = isRefreshingFilters,
          onSaveSettings = onSaveSettings,
          onSetSiteAdblock = onSetSiteAdblock,
          onRefreshAdblockFilters = onRefreshAdblockFilters,
        )
    }
  }
}
