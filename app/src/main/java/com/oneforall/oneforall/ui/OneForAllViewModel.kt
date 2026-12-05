package com.oneforall.oneforall.ui

import android.app.Application
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import com.oneforall.oneforall.OneForAllApp
import com.oneforall.oneforall.nativebridge.AppSettingsDto
import com.oneforall.oneforall.nativebridge.DownloadTaskDto
import com.oneforall.oneforall.nativebridge.EngineSnapshotDto
import com.oneforall.oneforall.nativebridge.EnqueueDownloadRequestDto
import com.oneforall.oneforall.nativebridge.MediaFetchResultDto
import com.oneforall.oneforall.nativebridge.NativeRustBridge
import com.oneforall.oneforall.service.DownloadForegroundService
import com.oneforall.oneforall.ui.browser.BrowserTabManager
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * Thin Compose state holder polling immutable coarse-grained snapshots from Rust (`liboneforall_rust.so`)
 * and dispatching user intents across JNI on [Dispatchers.IO].
 *
 * Strictly zero download, networking, adblock, extraction, tracker, or storage logic lives here.
 */
class OneForAllViewModel(application: Application) : AndroidViewModel(application) {
  private val _snapshot = MutableStateFlow(EngineSnapshotDto())
  val snapshot: StateFlow<EngineSnapshotDto> = _snapshot.asStateFlow()

  private val _isRefreshingTrackers = MutableStateFlow(false)
  val isRefreshingTrackers: StateFlow<Boolean> = _isRefreshingTrackers.asStateFlow()

  private val _isRefreshingFilters = MutableStateFlow(false)
  val isRefreshingFilters: StateFlow<Boolean> = _isRefreshingFilters.asStateFlow()

  private val _toastMessage = MutableStateFlow<String?>(null)
  val toastMessage: StateFlow<String?> = _toastMessage.asStateFlow()

  private var foregroundServiceRunning = false

  // Strictly lazy: remains null on cold start until the user taps the top-right Browser icon.
  private var browserTabManager: BrowserTabManager? = null

  init {
    (application as? OneForAllApp)?.ensureNativeCoreInitialized()
    startSnapshotLoop()
  }

  fun getOrCreateBrowserTabManager(): BrowserTabManager {
    return browserTabManager ?: BrowserTabManager().also { browserTabManager = it }
  }

  override fun onCleared() {
    browserTabManager?.destroyAll()
    browserTabManager = null
    super.onCleared()
  }

  private fun startSnapshotLoop() {
    viewModelScope.launch(Dispatchers.IO) {
      while (isActive) {
        val next = NativeRustBridge.safeGetSnapshot()
        _snapshot.value = next
        syncForegroundService(next.activeDownloads > 0)
        delay(if (next.activeDownloads > 0) 500L else 2000L)
      }
    }
  }

  private fun syncForegroundService(hasActiveDownloads: Boolean) {
    val app = getApplication<Application>()
    if (hasActiveDownloads && !foregroundServiceRunning) {
      foregroundServiceRunning = true
      DownloadForegroundService.startOrSync(app)
    } else if (!hasActiveDownloads && foregroundServiceRunning) {
      foregroundServiceRunning = false
    }
  }

  fun refreshNow() {
    viewModelScope.launch(Dispatchers.IO) {
      val next = NativeRustBridge.safeGetSnapshot()
      _snapshot.value = next
      syncForegroundService(next.activeDownloads > 0)
    }
  }

  fun showToast(message: String) {
    _toastMessage.value = message
  }

  fun clearToastMessage() {
    _toastMessage.value = null
  }

  fun enqueueDownload(
    url: String,
    fileName: String? = null,
    maxConnections: Int? = null,
    expectedChecksum: String? = null,
    customHeaders: Map<String, String> = emptyMap(),
  ) {
    val trimmed = url.trim()
    if (trimmed.isEmpty()) return
    val lower = trimmed.lowercase()
    val protocol =
      when {
        lower.startsWith("ed2k://") -> "ed2k"
        lower.startsWith("magnet:?") || lower.endsWith(".torrent") -> "torrent"
        lower.contains("youtube.com/") || lower.contains("youtu.be/") -> "youtube"
        else -> "http"
      }
    val cleanChecksum = expectedChecksum?.trim()?.takeIf { it.isNotEmpty() }
    val request =
      EnqueueDownloadRequestDto(
        url = trimmed,
        fileName = fileName?.trim()?.takeIf { it.isNotEmpty() },
        protocol = protocol,
        maxConnections = maxConnections,
        customHeaders = customHeaders,
        expectedChecksum = cleanChecksum,
        expectedChecksumAlgo = if (cleanChecksum != null) "auto" else "none",
      )
    dispatchEnqueue(request)
  }

  fun enqueueMediaDownload(
    url: String,
    audioUrl: String? = null,
    fileName: String? = null,
    maxConnections: Int? = null,
  ) {
    val trimmed = url.trim()
    if (trimmed.isEmpty()) return
    val request =
      EnqueueDownloadRequestDto(
        url = trimmed,
        audioUrl = audioUrl?.trim()?.takeIf { it.isNotEmpty() },
        fileName = fileName?.trim()?.takeIf { it.isNotEmpty() },
        protocol = "youtube",
        maxConnections = maxConnections,
      )
    dispatchEnqueue(request)
  }

  private fun dispatchEnqueue(request: EnqueueDownloadRequestDto) {
    viewModelScope.launch(Dispatchers.IO) {
      val rc = NativeRustBridge.safeEnqueueDownload(request)
      if (rc == 0) {
        DownloadForegroundService.startOrSync(getApplication())
        foregroundServiceRunning = true
      } else {
        _toastMessage.value =
          if (!NativeRustBridge.isLoaded) {
            "Native Rust core not yet compiled into APK"
          } else {
            "Unable to start download (code $rc)"
          }
      }
      _snapshot.value = NativeRustBridge.safeGetSnapshot()
    }
  }

  fun pauseOrResume(taskId: String) {
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safePauseResume(taskId)
      val next = NativeRustBridge.safeGetSnapshot()
      _snapshot.value = next
      syncForegroundService(next.activeDownloads > 0)
    }
  }

  fun pauseOrResumeTasks(taskIds: Collection<String>) {
    if (taskIds.isEmpty()) return
    viewModelScope.launch(Dispatchers.IO) {
      taskIds.forEach { id -> NativeRustBridge.safePauseResume(id) }
      val next = NativeRustBridge.safeGetSnapshot()
      _snapshot.value = next
      syncForegroundService(next.activeDownloads > 0)
    }
  }

  fun deleteTasks(taskIds: Collection<String>, deleteFiles: Boolean) {
    if (taskIds.isEmpty()) return
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeDeleteTasks(taskIds.toList(), deleteFiles)
      val next = NativeRustBridge.safeGetSnapshot()
      _snapshot.value = next
      syncForegroundService(next.activeDownloads > 0)
    }
  }

  fun updateTaskUrl(taskId: String, newUrl: String, cookie: String?, referer: String?) {
    val cleanUrl = newUrl.trim()
    if (cleanUrl.isEmpty()) return
    val headers = buildMap {
      cookie?.trim()?.takeIf { it.isNotEmpty() }?.let { put("Cookie", it) }
      referer?.trim()?.takeIf { it.isNotEmpty() }?.let { put("Referer", it) }
    }
    viewModelScope.launch(Dispatchers.IO) {
      val rc = NativeRustBridge.safeUpdateTaskUrl(taskId, cleanUrl, headers)
      if (rc == 0) {
        DownloadForegroundService.startOrSync(getApplication())
        foregroundServiceRunning = true
      } else {
        _toastMessage.value = "Failed to update URL (code $rc)"
      }
      _snapshot.value = NativeRustBridge.safeGetSnapshot()
    }
  }

  fun setExpectedChecksum(taskId: String, algo: String, expectedHex: String) {
    val cleanHex = expectedHex.trim()
    if (cleanHex.isEmpty()) return
    viewModelScope.launch(Dispatchers.IO) {
      val accepted = NativeRustBridge.safeSetExpectedChecksum(taskId, algo, cleanHex)
      _toastMessage.value =
        if (accepted) {
          "Expected checksum saved — verifying in native engine"
        } else {
          "Invalid checksum format or task unavailable"
        }
      _snapshot.value = NativeRustBridge.safeGetSnapshot()
    }
  }

  fun triggerChecksumVerifyAndRepair(taskId: String) {
    viewModelScope.launch(Dispatchers.IO) {
      val started = NativeRustBridge.safeTriggerChecksumVerifyAndRepair(taskId)
      _toastMessage.value =
        if (started) {
          "Post-download checksum verification & auto-repair started"
        } else {
          "Unable to start verification (task active or file missing)"
        }
      _snapshot.value = NativeRustBridge.safeGetSnapshot()
    }
  }

  fun setOrbotEnabled(enabled: Boolean) {
    // Optimistically reflect in UI snapshot while Rust persists & rebuilds socks5h client
    val current = _snapshot.value
    _snapshot.value =
      current.copy(
        torSocks5hEnabled = enabled,
        settings = current.settings.copy(orbotEnabled = enabled),
      )
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeSetOrbotEnabled(enabled)
      _snapshot.value = NativeRustBridge.safeGetSnapshot()
    }
  }

  fun saveSettings(updated: AppSettingsDto) {
    _snapshot.value =
      _snapshot.value.copy(
        quicEnabled = updated.quicEnabled,
        torSocks5hEnabled = updated.orbotEnabled,
        settings = updated,
      )
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeSaveSettings(updated)
      _snapshot.value = NativeRustBridge.safeGetSnapshot()
    }
  }

  fun setSiteAdblock(domain: String, enabled: Boolean) {
    val clean = domain.trim().lowercase()
    if (clean.isEmpty()) return
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeSetSiteAdblock(clean, enabled)
      _snapshot.value = NativeRustBridge.safeGetSnapshot()
    }
  }

  fun refreshAdblockFilters() {
    if (_isRefreshingFilters.value) return
    viewModelScope.launch(Dispatchers.IO) {
      _isRefreshingFilters.value = true
      val count = NativeRustBridge.safeRefreshAdblockFilters()
      _snapshot.value = NativeRustBridge.safeGetSnapshot()
      _isRefreshingFilters.value = false
      if (count >= 0) {
        _toastMessage.value = "AdBlock filters updated ($count rules)"
      }
    }
  }

  fun refreshTrackers() {
    if (_isRefreshingTrackers.value) return
    viewModelScope.launch(Dispatchers.IO) {
      _isRefreshingTrackers.value = true
      val summary = NativeRustBridge.safeRefreshTrackers()
      _snapshot.value = NativeRustBridge.safeGetSnapshot()
      _isRefreshingTrackers.value = false
      if (summary != null) {
        _toastMessage.value = "Updated ${summary.totalUniqueTrackers} unique trackers"
      }
    }
  }

  fun addTrackerSub(url: String) {
    val clean = url.trim()
    if (clean.isEmpty()) return
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeAddTrackerSub(clean)
      _snapshot.value = NativeRustBridge.safeGetSnapshot()
    }
  }

  fun removeTrackerSub(urlOrId: String) {
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeRemoveTrackerSub(urlOrId)
      _snapshot.value = NativeRustBridge.safeGetSnapshot()
    }
  }

  fun toggleTrackerSub(urlOrId: String, enabled: Boolean) {
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeToggleTrackerSub(urlOrId, enabled)
      _snapshot.value = NativeRustBridge.safeGetSnapshot()
    }
  }

  fun saveCustomTrackers(rawText: String) {
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeSaveCustomTrackers(rawText)
      _snapshot.value = NativeRustBridge.safeGetSnapshot()
      _toastMessage.value = "Custom trackers saved"
    }
  }

  suspend fun fetchTaskDetails(taskId: String): DownloadTaskDto? =
    withContext(Dispatchers.IO) {
      NativeRustBridge.safeGetTaskDetails(taskId)
        ?: _snapshot.value.tasks.firstOrNull { it.id == taskId }
    }

  suspend fun fetchMediaFormats(
    pageUrl: String,
    sniffedUrls: List<String>,
  ): MediaFetchResultDto? =
    withContext(Dispatchers.IO) {
      NativeRustBridge.safeFetchMediaFormats(pageUrl, sniffedUrls)
    }

  fun addFavorite(title: String, url: String) {
    val cleanUrl = url.trim()
    if (cleanUrl.isEmpty()) return
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeAddFavorite(title.trim().ifEmpty { cleanUrl }, cleanUrl)
      _snapshot.value = NativeRustBridge.safeGetSnapshot()
    }
  }

  fun removeFavorite(url: String) {
    val cleanUrl = url.trim()
    if (cleanUrl.isEmpty()) return
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeRemoveFavorite(cleanUrl)
      _snapshot.value = NativeRustBridge.safeGetSnapshot()
    }
  }

  fun updateFavorite(oldUrl: String, newTitle: String, newUrl: String) {
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeRemoveFavorite(oldUrl.trim())
      NativeRustBridge.safeAddFavorite(newTitle.trim().ifEmpty { newUrl.trim() }, newUrl.trim())
      _snapshot.value = NativeRustBridge.safeGetSnapshot()
    }
  }
}
