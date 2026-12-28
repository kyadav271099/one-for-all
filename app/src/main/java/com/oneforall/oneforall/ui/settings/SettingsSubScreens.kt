package com.oneforall.oneforall.ui.settings

import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Add
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.Edit
import androidx.compose.material.icons.filled.FolderOpen
import androidx.compose.material.icons.filled.Lock
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Remove
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExposedDropdownMenuAnchorType
import androidx.compose.material3.ExposedDropdownMenuBox
import androidx.compose.material3.ExposedDropdownMenuDefaults
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderState
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.oneforall.oneforall.R
import com.oneforall.oneforall.nativebridge.AppSettingsDto
import com.oneforall.oneforall.nativebridge.BUILTIN_USER_AGENT_OPTIONS
import com.oneforall.oneforall.nativebridge.CustomUserAgentDto
import com.oneforall.oneforall.nativebridge.EngineSnapshotDto
import com.oneforall.oneforall.nativebridge.TrackerSubscriptionDto
import com.oneforall.oneforall.ui.theme.LocalOneForAllSpacing
import kotlin.math.roundToInt

private val DEFAULT_NGOSANG_SUBSCRIPTIONS =
  listOf(
    TrackerSubscriptionDto(
      id = "ngosang_all",
      name = "Trackerslist All",
      url = "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all.txt",
      enabled = true,
    ),
    TrackerSubscriptionDto(
      id = "ngosang_best",
      name = "Trackerslist Best",
      url = "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_best.txt",
      enabled = true,
    ),
    TrackerSubscriptionDto(
      id = "ngosang_all_udp",
      name = "Trackerslist All UDP",
      url = "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all_udp.txt",
      enabled = true,
    ),
    TrackerSubscriptionDto(
      id = "ngosang_all_http",
      name = "Trackerslist All HTTP",
      url = "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all_http.txt",
      enabled = true,
    ),
    TrackerSubscriptionDto(
      id = "ngosang_all_https",
      name = "Trackerslist All HTTPS",
      url = "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all_https.txt",
      enabled = true,
    ),
    TrackerSubscriptionDto(
      id = "ngosang_all_ip",
      name = "Trackerslist All IP",
      url = "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all_ip.txt",
      enabled = true,
    ),
    TrackerSubscriptionDto(
      id = "ngosang_best_ip",
      name = "Trackerslist Best IP",
      url = "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_best_ip.txt",
      enabled = true,
    ),
    TrackerSubscriptionDto(
      id = "ngosang_all_ws",
      name = "Trackerslist All WebSocket",
      url = "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all_ws.txt",
      enabled = true,
    ),
    TrackerSubscriptionDto(
      id = "cf_trackerslist_all",
      name = "Trackerslist CDN Mirror (All)",
      url = "https://cf.trackerslist.com/all.txt",
      enabled = true,
    ),
  )

// ============================================================================
// 1. Download Engine Sub-Screen
// ============================================================================

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun DownloadEngineSettingsSubScreen(
  settings: AppSettingsDto,
  hasAllFilesAccess: Boolean = true,
  onSaveSettings: (AppSettingsDto) -> Unit,
) {
  val context = LocalContext.current
  val spacing = LocalOneForAllSpacing.current

  var dirInput by remember(settings.defaultDownloadDir) { mutableStateOf(settings.defaultDownloadDir) }
  val connectionsSliderState =
    remember(settings.defaultConnections) {
      SliderState(
        settings.defaultConnections.coerceIn(1, 32).toFloat(),
        30,
        1f..32f,
      )
    }
  val maxConcurrentSliderState =
    remember(settings.maxConcurrentDownloads) {
      SliderState(
        settings.maxConcurrentDownloads.coerceIn(1, 16).toFloat(),
        14,
        1f..16f,
      )
    }

  val folderPickerLauncher =
    rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
      if (uri != null) {
        runCatching {
          context.contentResolver.takePersistableUriPermission(
            uri,
            Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION,
          )
        }
        val resolved = resolveTreeUriToPath(uri) ?: uri.toString()
        dirInput = resolved
        onSaveSettings(settings.copy(defaultDownloadDir = resolved))
      }
    }

  Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.TopCenter) {
    LazyColumn(
      modifier = Modifier.fillMaxSize().widthIn(max = 720.dp),
      contentPadding = PaddingValues(spacing.screenHorizontal),
      verticalArrangement = Arrangement.spacedBy(spacing.itemGap),
    ) {
      // Save directory + SAF picker
      item(key = "engine_save_dir", contentType = "action") {
        SettingsCard {
          Text(
            text = stringResource(R.string.setting_save_directory),
            style = MaterialTheme.typography.titleSmall,
            fontWeight = FontWeight.SemiBold,
          )
          Spacer(modifier = Modifier.height(8.dp))
          OutlinedTextField(
            value = dirInput,
            onValueChange = { dirInput = it },
            singleLine = true,
            modifier = Modifier.fillMaxWidth().testTag("setting_save_dir_input"),
          )
          Spacer(modifier = Modifier.height(8.dp))
          Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            FilledTonalButton(
              onClick = { folderPickerLauncher.launch(null) },
              modifier = Modifier.testTag("setting_pick_folder_button"),
            ) {
              Icon(Icons.Filled.FolderOpen, contentDescription = null, modifier = Modifier.size(18.dp))
              Spacer(modifier = Modifier.width(6.dp))
              Text(stringResource(R.string.setting_choose_folder))
            }
            Button(
              onClick = { onSaveSettings(settings.copy(defaultDownloadDir = dirInput.trim())) },
              enabled = dirInput.isNotBlank() && dirInput.trim() != settings.defaultDownloadDir,
              modifier = Modifier.testTag("setting_save_dir_button"),
            ) {
              Text(stringResource(R.string.action_save))
            }
          }
        }
      }

      // All-files access status + direct settings intent (Android 11+)
      if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
        item(key = "engine_storage_permission", contentType = "action") {
          SettingsCard {
            Row(
              modifier = Modifier.fillMaxWidth(),
              verticalAlignment = Alignment.CenterVertically,
            ) {
              Column(modifier = Modifier.weight(1f)) {
                Text(
                  text = stringResource(R.string.setting_storage_permission),
                  style = MaterialTheme.typography.titleSmall,
                  fontWeight = FontWeight.SemiBold,
                )
                Text(
                  text =
                    stringResource(
                      if (hasAllFilesAccess) R.string.setting_storage_permission_granted
                      else R.string.setting_storage_permission_needed
                    ),
                  style = MaterialTheme.typography.bodySmall,
                  color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
              }
              if (!hasAllFilesAccess) {
                OutlinedButton(
                  onClick = {
                    val intent =
                      Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION).apply {
                        data = Uri.parse("package:${context.packageName}")
                      }
                    runCatching { context.startActivity(intent) }
                  },
                  modifier = Modifier.testTag("setting_grant_storage_button"),
                ) {
                  Text("Grant")
                }
              } else {
                Icon(
                  imageVector = Icons.Filled.CheckCircle,
                  contentDescription = null,
                  tint = MaterialTheme.colorScheme.tertiary,
                )
              }
            }
          }
        }
      }

      // Connections per file (1..32, default 16) + Max concurrent downloads
      item(key = "engine_connection_sliders", contentType = "slider") {
        SettingsCard {
          Text(
            text =
              stringResource(
                R.string.setting_connections_per_file,
                connectionsSliderState.value.roundToInt(),
              ),
            style = MaterialTheme.typography.titleSmall,
            fontWeight = FontWeight.SemiBold,
          )
          Slider(
            state = connectionsSliderState,
            onValueChange = { connectionsSliderState.value = it },
            onValueChangeFinished = {
              onSaveSettings(
                settings.copy(defaultConnections = connectionsSliderState.value.roundToInt())
              )
            },
            modifier = Modifier.testTag("setting_connections_slider"),
          )
          Spacer(modifier = Modifier.height(8.dp))
          Text(
            text =
              stringResource(
                R.string.setting_max_concurrent,
                maxConcurrentSliderState.value.roundToInt(),
              ),
            style = MaterialTheme.typography.titleSmall,
            fontWeight = FontWeight.SemiBold,
          )
          Slider(
            state = maxConcurrentSliderState,
            onValueChange = { maxConcurrentSliderState.value = it },
            onValueChangeFinished = {
              onSaveSettings(
                settings.copy(maxConcurrentDownloads = maxConcurrentSliderState.value.roundToInt())
              )
            },
            modifier = Modifier.testTag("setting_concurrent_slider"),
          )
        }
      }

      // Post-Download Checksum & Auto-Repair controls (zero presets; persists exact user settings to Rust SQLite)
      item(key = "engine_post_checksum", contentType = "toggle") {
        val algorithms =
          listOf(
            "auto" to "Auto (In-Flight CRC32C / Server Header / BLAKE3)",
            "blake3" to "BLAKE3 (Fastest)",
            "crc32c" to "CRC32C (Zero Re-Read)",
            "sha256" to "SHA-256",
            "sha512" to "SHA-512",
            "sha1" to "SHA-1",
            "md5" to "MD5",
            "crc32" to "CRC32",
          )
        val clampedAttempts = settings.postChecksumMaxRepairAttempts.coerceIn(1, 5)
        SettingsCard {
          Text(
            text = stringResource(R.string.setting_post_checksum_section),
            style = MaterialTheme.typography.titleSmall,
            fontWeight = FontWeight.SemiBold,
          )
          Spacer(modifier = Modifier.height(8.dp))

          // 1. Toggle: Post-Download Checksum Verification (default ON)
          SettingsToggleRow(
            title = stringResource(R.string.setting_post_checksum_enabled_title),
            subtitle = stringResource(R.string.setting_post_checksum_enabled_desc),
            checked = settings.postChecksumEnabled,
            onCheckedChange = { enabled ->
              onSaveSettings(settings.copy(postChecksumEnabled = enabled))
            },
            testTag = "setting_post_checksum_enabled_switch",
          )

          HorizontalDivider(
            color = MaterialTheme.colorScheme.outlineVariant,
            modifier = Modifier.padding(vertical = 8.dp),
          )

          // 2. Selector: Preferred Checksum Algorithm
          ChecksumAlgorithmDropdownSelector(
            label = stringResource(R.string.setting_checksum_algo),
            selectedKey = settings.postChecksumAlgo.lowercase(),
            options = algorithms,
            enabled = settings.postChecksumEnabled,
            onSelect = { key ->
              onSaveSettings(
                settings.copy(
                  postChecksumAlgo = key,
                  autoChecksumAlgo = key,
                )
              )
            },
          )

          HorizontalDivider(
            color = MaterialTheme.colorScheme.outlineVariant,
            modifier = Modifier.padding(vertical = 8.dp),
          )

          // 3. Toggle: Auto-Repair on Checksum Mismatch (default ON)
          SettingsToggleRow(
            title = stringResource(R.string.setting_post_checksum_auto_repair_title),
            subtitle = stringResource(R.string.setting_post_checksum_auto_repair_desc),
            checked = settings.postChecksumAutoRepair,
            onCheckedChange = { enabled ->
              onSaveSettings(settings.copy(postChecksumAutoRepair = enabled))
            },
            testTag = "setting_post_checksum_auto_repair_switch",
          )

          HorizontalDivider(
            color = MaterialTheme.colorScheme.outlineVariant,
            modifier = Modifier.padding(vertical = 8.dp),
          )

          // 4. Stepper (1..5, default 2): Max Auto-Repair Attempts
          Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween,
          ) {
            Column(modifier = Modifier.weight(1f).padding(end = 8.dp)) {
              Text(
                text = stringResource(R.string.setting_max_repair_attempts_title),
                style = MaterialTheme.typography.bodyMedium,
                fontWeight = FontWeight.Medium,
              )
              Text(
                text = stringResource(R.string.setting_max_repair_attempts_desc),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
              )
            }
            Row(
              verticalAlignment = Alignment.CenterVertically,
              horizontalArrangement = Arrangement.spacedBy(4.dp),
            ) {
              IconButton(
                onClick = {
                  val next = (clampedAttempts - 1).coerceIn(1, 5)
                  onSaveSettings(settings.copy(postChecksumMaxRepairAttempts = next))
                },
                enabled = settings.postChecksumEnabled && settings.postChecksumAutoRepair && clampedAttempts > 1,
                modifier = Modifier.testTag("setting_max_repair_attempts_minus"),
              ) {
                Icon(
                  imageVector = Icons.Filled.Remove,
                  contentDescription = stringResource(R.string.action_decrease_attempts),
                )
              }
              Surface(
                shape = MaterialTheme.shapes.small,
                color = MaterialTheme.colorScheme.secondaryContainer,
                modifier = Modifier.testTag("setting_max_repair_attempts_value"),
              ) {
                Text(
                  text = clampedAttempts.toString(),
                  style = MaterialTheme.typography.titleSmall,
                  fontWeight = FontWeight.SemiBold,
                  color = MaterialTheme.colorScheme.onSecondaryContainer,
                  modifier = Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
                )
              }
              IconButton(
                onClick = {
                  val next = (clampedAttempts + 1).coerceIn(1, 5)
                  onSaveSettings(settings.copy(postChecksumMaxRepairAttempts = next))
                },
                enabled = settings.postChecksumEnabled && settings.postChecksumAutoRepair && clampedAttempts < 5,
                modifier = Modifier.testTag("setting_max_repair_attempts_plus"),
              ) {
                Icon(
                  imageVector = Icons.Filled.Add,
                  contentDescription = stringResource(R.string.action_increase_attempts),
                )
              }
            }
          }

          HorizontalDivider(
            color = MaterialTheme.colorScheme.outlineVariant,
            modifier = Modifier.padding(vertical = 8.dp),
          )

          // 5. Toggle: Always Compute Fast BLAKE3 Fingerprint (default ON)
          SettingsToggleRow(
            title = stringResource(R.string.setting_always_blake3_title),
            subtitle = stringResource(R.string.setting_always_blake3_desc),
            checked = settings.postChecksumAlwaysComputeBlake3,
            onCheckedChange = { enabled ->
              onSaveSettings(settings.copy(postChecksumAlwaysComputeBlake3 = enabled))
            },
            testTag = "setting_always_compute_blake3_switch",
          )
        }
      }

      // Adaptive Integrity & Auto-Repair controls (persisted directly to Rust; zero presets)
      item(key = "engine_adaptive_integrity", contentType = "toggle") {
        SettingsCard {
          Text(
            text = stringResource(R.string.setting_adaptive_integrity_section),
            style = MaterialTheme.typography.titleSmall,
            fontWeight = FontWeight.SemiBold,
          )
          Spacer(modifier = Modifier.height(8.dp))
          SettingsToggleRow(
            title = stringResource(R.string.setting_piece_repair_title),
            subtitle = stringResource(R.string.setting_piece_repair_desc),
            checked = settings.adaptiveIntegrityEnabled,
            onCheckedChange = {
              onSaveSettings(
                settings.copy(
                  adaptiveIntegrityEnabled = it,
                  pieceSizeBytes = 0L,
                )
              )
            },
            testTag = "setting_adaptive_integrity_switch",
          )
          HorizontalDivider(
            color = MaterialTheme.colorScheme.outlineVariant,
            modifier = Modifier.padding(vertical = 8.dp),
          )
          SettingsToggleRow(
            title = stringResource(R.string.setting_etag_guard_title),
            subtitle = stringResource(R.string.setting_etag_guard_desc),
            checked = settings.etagIfRangeGuard,
            onCheckedChange = { onSaveSettings(settings.copy(etagIfRangeGuard = it)) },
            testTag = "setting_etag_guard_switch",
          )
          HorizontalDivider(
            color = MaterialTheme.colorScheme.outlineVariant,
            modifier = Modifier.padding(vertical = 8.dp),
          )
          SettingsToggleRow(
            title = stringResource(R.string.setting_cross_mirror_title),
            subtitle = stringResource(R.string.setting_cross_mirror_desc),
            checked = settings.crossMirrorFailoverRepair,
            onCheckedChange = { onSaveSettings(settings.copy(crossMirrorFailoverRepair = it)) },
            testTag = "setting_cross_mirror_switch",
          )
        }
      }

      // Permanently ON In-Place Pre-Allocation indicator
      item(key = "engine_preallocation_badge", contentType = "header") {
        SettingsCard {
          Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween,
          ) {
            Column(modifier = Modifier.weight(1f).padding(end = 8.dp)) {
              Text(
                text = stringResource(R.string.setting_preallocation_title),
                style = MaterialTheme.typography.titleSmall,
                fontWeight = FontWeight.SemiBold,
              )
              Text(
                text = stringResource(R.string.setting_preallocation_desc),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
              )
            }
            Surface(
              shape = MaterialTheme.shapes.extraSmall,
              color = MaterialTheme.colorScheme.tertiaryContainer,
              modifier = Modifier.testTag("setting_preallocation_badge"),
            ) {
              Row(
                modifier = Modifier.padding(horizontal = 8.dp, vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(4.dp),
              ) {
                Icon(
                  imageVector = Icons.Filled.Lock,
                  contentDescription = null,
                  tint = MaterialTheme.colorScheme.onTertiaryContainer,
                  modifier = Modifier.size(13.dp),
                )
                Text(
                  text = stringResource(R.string.setting_preallocation_badge),
                  style = MaterialTheme.typography.labelSmall,
                  color = MaterialTheme.colorScheme.onTertiaryContainer,
                )
              }
            }
          }
        }
      }
    }
  }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun ChecksumAlgorithmDropdownSelector(
  label: String,
  selectedKey: String,
  options: List<Pair<String, String>>,
  enabled: Boolean,
  onSelect: (String) -> Unit,
) {
  var expanded by remember { mutableStateOf(false) }
  val selectedLabel = options.firstOrNull { it.first == selectedKey }?.second ?: selectedKey

  ExposedDropdownMenuBox(
    expanded = expanded && enabled,
    onExpandedChange = {
      if (enabled) {
        expanded = !expanded
      }
    },
  ) {
    OutlinedTextField(
      value = selectedLabel,
      onValueChange = {},
      readOnly = true,
      enabled = enabled,
      singleLine = true,
      label = { Text(label) },
      trailingIcon = { ExposedDropdownMenuDefaults.TrailingIcon(expanded = expanded && enabled) },
      modifier =
        Modifier.menuAnchor(ExposedDropdownMenuAnchorType.PrimaryNotEditable)
          .fillMaxWidth()
          .testTag("setting_checksum_algo_dropdown"),
    )
    DropdownMenu(
      expanded = expanded && enabled,
      onDismissRequest = { expanded = false },
      modifier = Modifier.exposedDropdownSize(),
    ) {
      options.forEach { (key, title) ->
        DropdownMenuItem(
          text = { Text(title) },
          onClick = {
            expanded = false
            onSelect(key)
          },
          modifier = Modifier.testTag("setting_checksum_option_$key"),
        )
      }
    }
  }
}

// ============================================================================
// 2. Network & User-Agent Sub-Screen
// ============================================================================

@Composable
fun NetworkUserAgentSettingsSubScreen(
  settings: AppSettingsDto,
  onSaveSettings: (AppSettingsDto) -> Unit,
) {
  val spacing = LocalOneForAllSpacing.current

  var orbotHost by remember(settings.orbotSocksHost) { mutableStateOf(settings.orbotSocksHost) }
  var orbotSocksPort by remember(settings.orbotSocksPort) {
    mutableStateOf(settings.orbotSocksPort.toString())
  }
  var orbotHttpPort by remember(settings.orbotHttpPort) {
    mutableStateOf(settings.orbotHttpPort.toString())
  }
  var editingCustomUa by remember { mutableStateOf<CustomUserAgentDto?>(null) }
  var showCustomUaDialog by remember { mutableStateOf(false) }

  val allUaChoices =
    remember(settings.customUserAgents) {
      BUILTIN_USER_AGENT_OPTIONS.map { it.id to it.label } +
        settings.customUserAgents.map { it.id to "${it.name} (Custom)" }
    }

  Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.TopCenter) {
    LazyColumn(
      modifier = Modifier.fillMaxSize().widthIn(max = 720.dp),
      contentPadding = PaddingValues(spacing.screenHorizontal),
      verticalArrangement = Arrangement.spacedBy(spacing.itemGap),
    ) {
      // HTTP/3 QUIC Toggle
      item(key = "network_quic_toggle", contentType = "toggle") {
        SettingsCard {
          SettingsToggleRow(
            title = stringResource(R.string.setting_quic_title),
            subtitle = stringResource(R.string.setting_quic_desc),
            checked = settings.quicEnabled,
            onCheckedChange = { onSaveSettings(settings.copy(quicEnabled = it)) },
            testTag = "setting_quic_switch",
          )
        }
      }

      // Tor / Orbot SOCKS5h + HTTP Proxy Ports
      item(key = "network_orbot_config", contentType = "toggle") {
        SettingsCard {
          Text(
            text = stringResource(R.string.setting_orbot_section),
            style = MaterialTheme.typography.titleSmall,
            fontWeight = FontWeight.SemiBold,
          )
          Spacer(modifier = Modifier.height(6.dp))
          SettingsToggleRow(
            title = stringResource(R.string.setting_orbot_toggle),
            subtitle = "socks5h://${settings.orbotSocksHost}:${settings.orbotSocksPort}",
            checked = settings.orbotEnabled,
            onCheckedChange = { onSaveSettings(settings.copy(orbotEnabled = it)) },
            testTag = "setting_orbot_switch",
          )
          Spacer(modifier = Modifier.height(8.dp))
          OutlinedTextField(
            value = orbotHost,
            onValueChange = { orbotHost = it },
            label = { Text(stringResource(R.string.setting_orbot_host)) },
            singleLine = true,
            modifier = Modifier.fillMaxWidth().testTag("setting_orbot_host_input"),
          )
          Spacer(modifier = Modifier.height(8.dp))
          Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            OutlinedTextField(
              value = orbotSocksPort,
              onValueChange = { orbotSocksPort = it.filter(Char::isDigit) },
              label = { Text(stringResource(R.string.setting_orbot_socks_port)) },
              singleLine = true,
              keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
              modifier = Modifier.weight(1f).testTag("setting_orbot_socks_port_input"),
            )
            OutlinedTextField(
              value = orbotHttpPort,
              onValueChange = { orbotHttpPort = it.filter(Char::isDigit) },
              label = { Text(stringResource(R.string.setting_orbot_http_port)) },
              singleLine = true,
              keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
              modifier = Modifier.weight(1f).testTag("setting_orbot_http_port_input"),
            )
          }
          Spacer(modifier = Modifier.height(8.dp))
          Button(
            onClick = {
              val socks = orbotSocksPort.toIntOrNull()?.coerceIn(1, 65535) ?: 9050
              val http = orbotHttpPort.toIntOrNull()?.coerceIn(1, 65535) ?: 8118
              onSaveSettings(
                settings.copy(
                  orbotSocksHost = orbotHost.trim().ifEmpty { "127.0.0.1" },
                  orbotSocksPort = socks,
                  orbotHttpPort = http,
                )
              )
            },
            modifier = Modifier.testTag("setting_orbot_save_button"),
          ) {
            Text(stringResource(R.string.action_save))
          }
        }
      }

      // Separate HTTP User-Agent & HTTPS User-Agent Selectors
      item(key = "network_ua_selectors", contentType = "action") {
        SettingsCard {
          UserAgentDropdownSelector(
            label = stringResource(R.string.setting_http_ua),
            selectedId = settings.activeHttpUa,
            options = allUaChoices,
            onSelect = { onSaveSettings(settings.copy(activeHttpUa = it)) },
            testTag = "setting_http_ua_dropdown",
          )
          Spacer(modifier = Modifier.height(10.dp))
          UserAgentDropdownSelector(
            label = stringResource(R.string.setting_https_ua),
            selectedId = settings.activeHttpsUa,
            options = allUaChoices,
            onSelect = { onSaveSettings(settings.copy(activeHttpsUa = it)) },
            testTag = "setting_https_ua_dropdown",
          )
        }
      }

      // Custom User-Agents Management
      item(key = "network_custom_uas", contentType = "action") {
        SettingsCard {
          Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
          ) {
            Text(
              text = stringResource(R.string.setting_custom_ua_section),
              style = MaterialTheme.typography.titleSmall,
              fontWeight = FontWeight.SemiBold,
            )
            FilledTonalButton(
              onClick = {
                editingCustomUa = null
                showCustomUaDialog = true
              },
              modifier = Modifier.testTag("setting_add_custom_ua_button"),
            ) {
              Icon(Icons.Filled.Add, contentDescription = null, modifier = Modifier.size(18.dp))
              Spacer(modifier = Modifier.width(4.dp))
              Text(stringResource(R.string.action_add_custom_ua))
            }
          }

          if (settings.customUserAgents.isNotEmpty()) {
            Spacer(modifier = Modifier.height(8.dp))
            settings.customUserAgents.forEach { custom ->
              Row(
                modifier = Modifier.fillMaxWidth().padding(vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
              ) {
                Column(modifier = Modifier.weight(1f)) {
                  Text(
                    text = custom.name,
                    style = MaterialTheme.typography.bodyMedium,
                    fontWeight = FontWeight.Medium,
                  )
                  Text(
                    text = custom.value,
                    style = MaterialTheme.typography.labelSmall,
                    fontFamily = FontFamily.Monospace,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                  )
                }
                IconButton(
                  onClick = {
                    editingCustomUa = custom
                    showCustomUaDialog = true
                  }
                ) {
                  Icon(Icons.Filled.Edit, contentDescription = "Edit User-Agent")
                }
                IconButton(
                  onClick = {
                    val remaining = settings.customUserAgents.filterNot { it.id == custom.id }
                    onSaveSettings(
                      settings.copy(
                        customUserAgents = remaining,
                        activeHttpUa =
                          if (settings.activeHttpUa == custom.id) "chrome_android"
                          else settings.activeHttpUa,
                        activeHttpsUa =
                          if (settings.activeHttpsUa == custom.id) "chrome_android"
                          else settings.activeHttpsUa,
                      )
                    )
                  }
                ) {
                  Icon(
                    Icons.Filled.Delete,
                    contentDescription = stringResource(R.string.action_delete),
                    tint = MaterialTheme.colorScheme.error,
                  )
                }
              }
            }
          }
        }
      }
    }
  }

  if (showCustomUaDialog) {
    CustomUserAgentDialog(
      initial = editingCustomUa,
      onDismiss = { showCustomUaDialog = false },
      onSave = { name, value ->
        val currentList = settings.customUserAgents.toMutableList()
        val existing = editingCustomUa
        if (existing != null) {
          val idx = currentList.indexOfFirst { it.id == existing.id }
          if (idx >= 0) {
            currentList[idx] = existing.copy(name = name, value = value)
          }
        } else {
          currentList.add(
            CustomUserAgentDto(
              id = "custom_ua_${System.currentTimeMillis()}",
              name = name,
              value = value,
            )
          )
        }
        onSaveSettings(settings.copy(customUserAgents = currentList))
        showCustomUaDialog = false
      },
    )
  }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun UserAgentDropdownSelector(
  label: String,
  selectedId: String,
  options: List<Pair<String, String>>,
  onSelect: (String) -> Unit,
  testTag: String,
) {
  var expanded by remember { mutableStateOf(false) }
  val selectedLabel = options.firstOrNull { it.first == selectedId }?.second ?: selectedId

  ExposedDropdownMenuBox(
    expanded = expanded,
    onExpandedChange = { expanded = !expanded },
  ) {
    OutlinedTextField(
      value = selectedLabel,
      onValueChange = {},
      readOnly = true,
      label = { Text(label) },
      trailingIcon = { ExposedDropdownMenuDefaults.TrailingIcon(expanded = expanded) },
      modifier =
        Modifier.menuAnchor(ExposedDropdownMenuAnchorType.PrimaryNotEditable)
          .fillMaxWidth()
          .testTag(testTag),
    )
    DropdownMenu(
      expanded = expanded,
      onDismissRequest = { expanded = false },
      modifier = Modifier.exposedDropdownSize(),
    ) {
      options.forEach { (id, title) ->
        DropdownMenuItem(
          text = { Text(title) },
          onClick = {
            expanded = false
            onSelect(id)
          },
        )
      }
    }
  }
}

@Composable
private fun CustomUserAgentDialog(
  initial: CustomUserAgentDto?,
  onDismiss: () -> Unit,
  onSave: (String, String) -> Unit,
) {
  var name by remember { mutableStateOf(initial?.name.orEmpty()) }
  var value by remember { mutableStateOf(initial?.value.orEmpty()) }

  AlertDialog(
    onDismissRequest = onDismiss,
    title = { Text(stringResource(R.string.dialog_custom_ua_title)) },
    text = {
      Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        OutlinedTextField(
          value = name,
          onValueChange = { name = it },
          label = { Text(stringResource(R.string.field_ua_name)) },
          singleLine = true,
          modifier = Modifier.fillMaxWidth().testTag("custom_ua_name_input"),
        )
        OutlinedTextField(
          value = value,
          onValueChange = { value = it },
          label = { Text(stringResource(R.string.field_ua_value)) },
          maxLines = 4,
          modifier = Modifier.fillMaxWidth().testTag("custom_ua_value_input"),
        )
      }
    },
    confirmButton = {
      Button(
        onClick = { onSave(name.trim(), value.trim()) },
        enabled = name.isNotBlank() && value.isNotBlank(),
        modifier = Modifier.testTag("custom_ua_save_button"),
      ) {
        Text(stringResource(R.string.action_save))
      }
    },
    dismissButton = {
      TextButton(onClick = onDismiss) { Text(stringResource(R.string.action_cancel)) }
    },
  )
}

// ============================================================================
// 3. Torrent & Protocols Sub-Screen (Gopeed-style Subscribe Tracker)
// ============================================================================

@Composable
fun TorrentProtocolsSettingsSubScreen(
  settings: AppSettingsDto,
  isRefreshingTrackers: Boolean,
  onSaveSettings: (AppSettingsDto) -> Unit,
  onRefreshTrackers: () -> Unit,
  onAddTrackerSub: (String) -> Unit,
  onRemoveTrackerSub: (String) -> Unit,
  onToggleTrackerSub: (String, Boolean) -> Unit,
  onSaveCustomTrackers: (String) -> Unit,
) {
  val spacing = LocalOneForAllSpacing.current
  val subscriptions =
    remember(settings.torrentTrackerSubscriptions) {
      settings.torrentTrackerSubscriptions.ifEmpty { DEFAULT_NGOSANG_SUBSCRIPTIONS }
    }
  var customTrackersText by remember(settings.customTrackers) {
    mutableStateOf(settings.customTrackers.joinToString("\n"))
  }
  var showAddSubDialog by remember { mutableStateOf(false) }

  Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.TopCenter) {
    LazyColumn(
      modifier = Modifier.fillMaxSize().widthIn(max = 720.dp),
      contentPadding = PaddingValues(spacing.screenHorizontal),
      verticalArrangement = Arrangement.spacedBy(spacing.itemGap),
    ) {
      // Subscribe Tracker Header + Refresh Now + Add Custom Subscription URL
      item(key = "torrent_tracker_header", contentType = "header") {
        SettingsCard {
          Text(
            text = stringResource(R.string.setting_subscribe_tracker_title),
            style = MaterialTheme.typography.titleSmall,
            fontWeight = FontWeight.SemiBold,
          )
          Text(
            text = stringResource(R.string.setting_subscribe_tracker_desc, subscriptions.size),
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
          )
          Spacer(modifier = Modifier.height(10.dp))
          Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Button(
              onClick = onRefreshTrackers,
              enabled = !isRefreshingTrackers,
              modifier = Modifier.testTag("tracker_refresh_now_button"),
            ) {
              if (isRefreshingTrackers) {
                CircularProgressIndicator(
                  strokeWidth = 2.dp,
                  modifier = Modifier.size(16.dp),
                )
              } else {
                Icon(Icons.Filled.Refresh, contentDescription = null, modifier = Modifier.size(18.dp))
              }
              Spacer(modifier = Modifier.width(6.dp))
              Text(stringResource(R.string.action_refresh_now))
            }
            FilledTonalButton(
              onClick = { showAddSubDialog = true },
              modifier = Modifier.testTag("tracker_add_sub_button"),
            ) {
              Icon(Icons.Filled.Add, contentDescription = null, modifier = Modifier.size(18.dp))
              Spacer(modifier = Modifier.width(4.dp))
              Text(stringResource(R.string.action_add_subscription))
            }
          }
        }
      }

      // All 9+ subscribed tracker URLs with individual toggles & delete
      items(
        items = subscriptions,
        key = { it.url },
        contentType = { "tracker_subscription_row" },
      ) { sub ->
        Card(
          shape = MaterialTheme.shapes.small,
          colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
          modifier = Modifier.fillMaxWidth().testTag("tracker_sub_row_${sub.id}"),
        ) {
          Row(
            modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
          ) {
            Column(modifier = Modifier.weight(1f).padding(end = 8.dp)) {
              Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
              ) {
                Text(
                  text = sub.name,
                  style = MaterialTheme.typography.bodyMedium,
                  fontWeight = FontWeight.Medium,
                  maxLines = 1,
                  overflow = TextOverflow.Ellipsis,
                )
                if (sub.trackerCount > 0) {
                  Surface(
                    shape = MaterialTheme.shapes.extraSmall,
                    color = MaterialTheme.colorScheme.secondaryContainer,
                  ) {
                    Text(
                      text = stringResource(R.string.tracker_count_badge, sub.trackerCount),
                      style = MaterialTheme.typography.labelSmall,
                      color = MaterialTheme.colorScheme.onSecondaryContainer,
                      modifier = Modifier.padding(horizontal = 5.dp, vertical = 1.dp),
                    )
                  }
                }
              }
              Text(
                text = sub.url,
                style = MaterialTheme.typography.labelSmall,
                fontFamily = FontFamily.Monospace,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
              )
            }
            Switch(
              checked = sub.enabled,
              onCheckedChange = { onToggleTrackerSub(sub.url, it) },
              modifier = Modifier.testTag("tracker_sub_switch_${sub.id}"),
            )
            IconButton(
              onClick = { onRemoveTrackerSub(sub.url) },
              modifier = Modifier.testTag("tracker_sub_delete_${sub.id}"),
            ) {
              Icon(
                imageVector = Icons.Filled.Delete,
                contentDescription = stringResource(R.string.action_delete),
                tint = MaterialTheme.colorScheme.error,
              )
            }
          }
        }
      }

      // Custom Trackers multi-line editor
      item(key = "torrent_custom_trackers", contentType = "action") {
        SettingsCard {
          Text(
            text = stringResource(R.string.setting_custom_trackers_title),
            style = MaterialTheme.typography.titleSmall,
            fontWeight = FontWeight.SemiBold,
          )
          Spacer(modifier = Modifier.height(6.dp))
          OutlinedTextField(
            value = customTrackersText,
            onValueChange = { customTrackersText = it },
            placeholder = { Text(stringResource(R.string.setting_custom_trackers_hint)) },
            minLines = 3,
            maxLines = 6,
            modifier = Modifier.fillMaxWidth().testTag("custom_trackers_editor"),
          )
          Spacer(modifier = Modifier.height(8.dp))
          Button(
            onClick = { onSaveCustomTrackers(customTrackersText) },
            modifier = Modifier.testTag("save_custom_trackers_button"),
          ) {
            Text(stringResource(R.string.action_save_trackers))
          }
        }
      }

      // Protocol Engines toggles: aria2, yt-dlp + ffmpeg, ed2k
      item(key = "torrent_protocol_toggles", contentType = "toggle") {
        SettingsCard {
          Text(
            text = stringResource(R.string.setting_protocols_section),
            style = MaterialTheme.typography.titleSmall,
            fontWeight = FontWeight.SemiBold,
          )
          Spacer(modifier = Modifier.height(6.dp))
          SettingsToggleRow(
            title = stringResource(R.string.setting_aria2_title),
            subtitle = "Supervised C++20 daemon with auto-injected trackers",
            checked = settings.aria2Enabled,
            onCheckedChange = { onSaveSettings(settings.copy(aria2Enabled = it)) },
            testTag = "setting_aria2_switch",
          )
          HorizontalDivider(
            color = MaterialTheme.colorScheme.outlineVariant,
            modifier = Modifier.padding(vertical = 6.dp),
          )
          SettingsToggleRow(
            title = stringResource(R.string.setting_ytdlp_title),
            subtitle = "Fallback multi-site extraction and adaptive stream muxing",
            checked = settings.ytDlpEnabled,
            onCheckedChange = { onSaveSettings(settings.copy(ytDlpEnabled = it)) },
            testTag = "setting_ytdlp_switch",
          )
          HorizontalDivider(
            color = MaterialTheme.colorScheme.outlineVariant,
            modifier = Modifier.padding(vertical = 6.dp),
          )
          SettingsToggleRow(
            title = stringResource(R.string.setting_ed2k_title),
            subtitle = "Native eD2k URI parser with 9.28 MiB MD4 chunk verification",
            checked = settings.ed2kEnabled,
            onCheckedChange = { onSaveSettings(settings.copy(ed2kEnabled = it)) },
            testTag = "setting_ed2k_switch",
          )
        }
      }
    }
  }

  if (showAddSubDialog) {
    var subUrl by remember { mutableStateOf("") }
    AlertDialog(
      onDismissRequest = { showAddSubDialog = false },
      title = { Text(stringResource(R.string.dialog_add_tracker_sub_title)) },
      text = {
        OutlinedTextField(
          value = subUrl,
          onValueChange = { subUrl = it },
          label = { Text(stringResource(R.string.field_tracker_sub_url)) },
          singleLine = true,
          modifier = Modifier.fillMaxWidth().testTag("tracker_sub_url_input"),
        )
      },
      confirmButton = {
        Button(
          onClick = {
            onAddTrackerSub(subUrl)
            showAddSubDialog = false
          },
          enabled = subUrl.startsWith("http://") || subUrl.startsWith("https://"),
          modifier = Modifier.testTag("tracker_sub_confirm_button"),
        ) {
          Text(stringResource(R.string.action_confirm))
        }
      },
      dismissButton = {
        TextButton(onClick = { showAddSubDialog = false }) {
          Text(stringResource(R.string.action_cancel))
        }
      },
    )
  }
}

// ============================================================================
// 4. Browser & AdBlock Sub-Screen
// ============================================================================

@Composable
fun BrowserAdblockSettingsSubScreen(
  snapshot: EngineSnapshotDto,
  isRefreshingFilters: Boolean,
  onSaveSettings: (AppSettingsDto) -> Unit,
  onSetSiteAdblock: (String, Boolean) -> Unit,
  onRefreshAdblockFilters: () -> Unit,
) {
  val spacing = LocalOneForAllSpacing.current
  val settings = snapshot.settings
  var showAddDomainDialog by remember { mutableStateOf(false) }

  Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.TopCenter) {
    LazyColumn(
      modifier = Modifier.fillMaxSize().widthIn(max = 720.dp),
      contentPadding = PaddingValues(spacing.screenHorizontal),
      verticalArrangement = Arrangement.spacedBy(spacing.itemGap),
    ) {
      item(key = "adblock_global_card", contentType = "toggle") {
        SettingsCard {
          SettingsToggleRow(
            title = stringResource(R.string.setting_adblock_global),
            subtitle =
              stringResource(
                R.string.setting_adblock_global_desc,
                snapshot.adblockRulesLoaded,
              ),
            checked = settings.adblockGlobalEnabled,
            onCheckedChange = { onSaveSettings(settings.copy(adblockGlobalEnabled = it)) },
            testTag = "setting_adblock_global_switch",
          )
          Spacer(modifier = Modifier.height(10.dp))
          Button(
            onClick = onRefreshAdblockFilters,
            enabled = !isRefreshingFilters,
            modifier = Modifier.testTag("setting_refresh_filters_button"),
          ) {
            if (isRefreshingFilters) {
              CircularProgressIndicator(strokeWidth = 2.dp, modifier = Modifier.size(16.dp))
            } else {
              Icon(Icons.Filled.Refresh, contentDescription = null, modifier = Modifier.size(18.dp))
            }
            Spacer(modifier = Modifier.width(6.dp))
            Text(stringResource(R.string.action_refresh_filters))
          }
        }
      }

      item(key = "adblock_disabled_sites_card", contentType = "action") {
        SettingsCard {
          Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
          ) {
            Text(
              text = stringResource(R.string.setting_disabled_sites_title),
              style = MaterialTheme.typography.titleSmall,
              fontWeight = FontWeight.SemiBold,
              modifier = Modifier.weight(1f),
            )
            FilledTonalButton(
              onClick = { showAddDomainDialog = true },
              modifier = Modifier.testTag("adblock_add_disabled_site_button"),
            ) {
              Icon(Icons.Filled.Add, contentDescription = null, modifier = Modifier.size(18.dp))
              Spacer(modifier = Modifier.width(4.dp))
              Text(stringResource(R.string.action_add_disabled_site))
            }
          }

          Spacer(modifier = Modifier.height(8.dp))
          if (settings.adblockDisabledDomains.isEmpty()) {
            Text(
              text = stringResource(R.string.setting_disabled_sites_empty),
              style = MaterialTheme.typography.bodySmall,
              color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
          } else {
            settings.adblockDisabledDomains.forEach { domain ->
              Row(
                modifier = Modifier.fillMaxWidth().padding(vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
              ) {
                Text(
                  text = domain,
                  style = MaterialTheme.typography.bodyMedium,
                  fontFamily = FontFamily.Monospace,
                  modifier = Modifier.weight(1f),
                )
                IconButton(
                  onClick = { onSetSiteAdblock(domain, true) },
                  modifier = Modifier.testTag("adblock_reenable_$domain"),
                ) {
                  Icon(
                    imageVector = Icons.Filled.Delete,
                    contentDescription = stringResource(R.string.action_re_enable_adblock),
                    tint = MaterialTheme.colorScheme.error,
                  )
                }
              }
            }
          }
        }
      }
    }
  }

  if (showAddDomainDialog) {
    var domainInput by remember { mutableStateOf("") }
    AlertDialog(
      onDismissRequest = { showAddDomainDialog = false },
      title = { Text(stringResource(R.string.dialog_add_domain_title)) },
      text = {
        OutlinedTextField(
          value = domainInput,
          onValueChange = { domainInput = it },
          label = { Text(stringResource(R.string.field_domain_label)) },
          singleLine = true,
          modifier = Modifier.fillMaxWidth().testTag("adblock_domain_input"),
        )
      },
      confirmButton = {
        Button(
          onClick = {
            onSetSiteAdblock(domainInput, false)
            showAddDomainDialog = false
          },
          enabled = domainInput.isNotBlank(),
          modifier = Modifier.testTag("adblock_domain_confirm_button"),
        ) {
          Text(stringResource(R.string.action_confirm))
        }
      },
      dismissButton = {
        TextButton(onClick = { showAddDomainDialog = false }) {
          Text(stringResource(R.string.action_cancel))
        }
      },
    )
  }
}

// ============================================================================
// Shared Compact Settings Primitives
// ============================================================================

@Composable
private fun SettingsCard(content: @Composable () -> Unit) {
  val spacing = LocalOneForAllSpacing.current
  Card(
    shape = MaterialTheme.shapes.medium,
    colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
    modifier = Modifier.fillMaxWidth(),
  ) {
    Column(modifier = Modifier.fillMaxWidth().padding(spacing.cardPadding)) {
      content()
    }
  }
}

@Composable
private fun SettingsToggleRow(
  title: String,
  subtitle: String,
  checked: Boolean,
  onCheckedChange: (Boolean) -> Unit,
  testTag: String,
) {
  Row(
    modifier = Modifier.fillMaxWidth(),
    verticalAlignment = Alignment.CenterVertically,
  ) {
    Column(modifier = Modifier.weight(1f).padding(end = 10.dp)) {
      Text(
        text = title,
        style = MaterialTheme.typography.bodyMedium,
        fontWeight = FontWeight.Medium,
      )
      Text(
        text = subtitle,
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
      )
    }
    Switch(
      checked = checked,
      onCheckedChange = onCheckedChange,
      modifier = Modifier.testTag(testTag),
    )
  }
}

private fun resolveTreeUriToPath(uri: Uri): String? {
  val docId = uri.lastPathSegment ?: return null
  if (docId.startsWith("primary:")) {
    val rel = docId.removePrefix("primary:").trimStart('/')
    return "/storage/emulated/0/$rel"
  }
  return null
}
