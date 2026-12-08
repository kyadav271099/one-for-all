package com.oneforall.oneforall.ui.settings

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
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
import androidx.compose.material.icons.filled.BatteryChargingFull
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
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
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
  snapshot: EngineSnapshotDto,
  onSelectCategory: (SettingsCategory) -> Unit,
  onSaveSettings: (AppSettingsDto) -> Unit = {},
  modifier: Modifier = Modifier,
) {
  val spacing = LocalOneForAllSpacing.current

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
      item(key = "screen_off_downloads_card") {
        ScreenOffDownloadsCard(
          settings = snapshot.settings,
          onSaveSettings = onSaveSettings,
        )
      }

      SettingsCategory.entries.forEach { category ->
        item(key = category.name) {
          val badgeText =
            when (category) {
              SettingsCategory.DOWNLOAD_ENGINE ->
                when {
                  snapshot.settings.postChecksumEnabled ->
                    "${snapshot.settings.defaultConnections} conn • ${
                      snapshot.settings.postChecksumAlgo.uppercase()
                    }"
                  snapshot.settings.adaptiveIntegrityEnabled ->
                    "${snapshot.settings.defaultConnections} conn • Adaptive"
                  else -> "${snapshot.settings.defaultConnections} conn"
                }
              SettingsCategory.NETWORK_USER_AGENT ->
                if (snapshot.torSocks5hEnabled) "Orbot ON"
                else if (snapshot.quicEnabled) "HTTP/3" else "Direct"
              SettingsCategory.TORRENT_PROTOCOLS -> {
                val subCount = snapshot.settings.torrentTrackerSubscriptions.size.coerceAtLeast(9)
                "$subCount feeds"
              }
              SettingsCategory.BROWSER_ADBLOCK ->
                if (snapshot.settings.adblockGlobalEnabled) "Active" else "Off"
            }

          SettingsCategoryCard(
            category = category,
            badgeText = badgeText,
            onClick = { onSelectCategory(category) },
          )
        }
      }
    }
  }
}

/**
 * Material 3 card controlling Rust's `continue_downloads_screen_off` toggle plus live
 * Android `PowerManager.isIgnoringBatteryOptimizations` status badge and one-tap exemption launch.
 */
@Composable
fun ScreenOffDownloadsCard(
  settings: AppSettingsDto,
  onSaveSettings: (AppSettingsDto) -> Unit,
  modifier: Modifier = Modifier,
) {
  val context = LocalContext.current
  val lifecycleOwner = LocalLifecycleOwner.current
  val spacing = LocalOneForAllSpacing.current

  var isBatteryExempt by remember {
    mutableStateOf(BatteryOptimizationHelper.isIgnoringBatteryOptimizations(context))
  }

  DisposableEffect(lifecycleOwner, context) {
    val observer = LifecycleEventObserver { _, event ->
      if (event == Lifecycle.Event.ON_RESUME) {
        isBatteryExempt = BatteryOptimizationHelper.isIgnoringBatteryOptimizations(context)
      }
    }
    lifecycleOwner.lifecycle.addObserver(observer)
    onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
  }

  Card(
    shape = MaterialTheme.shapes.medium,
    colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
    modifier = modifier.fillMaxWidth().testTag("setting_screen_off_card"),
  ) {
    Column(
      modifier = Modifier.fillMaxWidth().padding(spacing.cardPadding),
      verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
      Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
      ) {
        Surface(
          shape = MaterialTheme.shapes.small,
          color = MaterialTheme.colorScheme.secondaryContainer,
          modifier = Modifier.size(44.dp),
        ) {
          Box(contentAlignment = Alignment.Center) {
            Icon(
              imageVector = Icons.Filled.BatteryChargingFull,
              contentDescription = null,
              tint = MaterialTheme.colorScheme.onSecondaryContainer,
              modifier = Modifier.size(22.dp),
            )
          }
        }
        Spacer(modifier = Modifier.width(12.dp))
        Column(modifier = Modifier.weight(1f)) {
          Text(
            text = stringResource(R.string.setting_screen_off_title),
            style = MaterialTheme.typography.titleMedium,
            fontWeight = FontWeight.SemiBold,
            maxLines = 2,
            overflow = TextOverflow.Ellipsis,
          )
          Spacer(modifier = Modifier.height(2.dp))
          Text(
            text = stringResource(R.string.setting_screen_off_desc),
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
          )
        }
        Spacer(modifier = Modifier.width(8.dp))
        Switch(
          checked = settings.continueDownloadsScreenOff,
          onCheckedChange = { enabled ->
            onSaveSettings(settings.copy(continueDownloadsScreenOff = enabled))
          },
          modifier = Modifier.testTag("setting_screen_off_switch"),
        )
      }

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
  BackHandler(onBack = onBack)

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
