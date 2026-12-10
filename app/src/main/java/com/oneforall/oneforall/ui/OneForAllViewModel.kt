package com.oneforall.oneforall.ui

import android.app.Application
import android.util.Log
import androidx.compose.runtime.Immutable
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import com.oneforall.oneforall.OneForAllApp
import com.oneforall.oneforall.nativebridge.AndroidMediaMuxerBridge
import com.oneforall.oneforall.nativebridge.AppSettingsDto
import com.oneforall.oneforall.nativebridge.DownloadTaskDto
import com.oneforall.oneforall.nativebridge.EngineSnapshotDto
import com.oneforall.oneforall.nativebridge.EnqueueDownloadRequestDto
import com.oneforall.oneforall.nativebridge.MediaFetchResultDto
import com.oneforall.oneforall.nativebridge.MediaStreamFormatDto
import com.oneforall.oneforall.nativebridge.NativeRustBridge
import com.oneforall.oneforall.nativebridge.SniffedMediaInputDto
import com.oneforall.oneforall.nativebridge.UrlProbeResultDto
import com.oneforall.oneforall.service.DownloadForegroundService
import com.oneforall.oneforall.ui.browser.BrowserTabManager
import java.io.File
import java.util.Locale
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * Immutable root UI state snapshot exposed to Compose and `ReportDrawnWhen`.
 */
@Immutable
data class UiState(
  val isInitialized: Boolean = false,
  val snapshot: EngineSnapshotDto = EngineSnapshotDto(),
  val isRefreshingTrackers: Boolean = false,
  val isRefreshingFilters: Boolean = false,
  val toastMessage: String? = null,
)

/**
 * UI state for the auto-fetch-on-paste download Bottom Sheet backed by Rust's
 * `nativeProbeDownloadUrl`.
 */
@Immutable
data class UrlProbeUiState(
  val url: String = "",
  val isLoading: Boolean = false,
  val result: UrlProbeResultDto? = null,
)

/**
 * Thin Compose state holder polling immutable coarse-grained snapshots from Rust (`liboneforall_rust.so`)
 * via zero-allocation `nativeGetStateVersion()` gating strictly on [Dispatchers.IO].
 *
 * Strictly zero download, networking, adblock, extraction, tracker, or storage logic lives here.
 */
class OneForAllViewModel(application: Application) : AndroidViewModel(application) {
  private val _uiState = MutableStateFlow(UiState())
  val uiState: StateFlow<UiState> = _uiState.asStateFlow()

  private val _snapshot = MutableStateFlow(EngineSnapshotDto())
  val snapshot: StateFlow<EngineSnapshotDto> = _snapshot.asStateFlow()

  private val _isRefreshingTrackers = MutableStateFlow(false)
  val isRefreshingTrackers: StateFlow<Boolean> = _isRefreshingTrackers.asStateFlow()

  private val _isRefreshingFilters = MutableStateFlow(false)
  val isRefreshingFilters: StateFlow<Boolean> = _isRefreshingFilters.asStateFlow()

  private val _toastMessage = MutableStateFlow<String?>(null)
  val toastMessage: StateFlow<String?> = _toastMessage.asStateFlow()

  private val _urlProbeState = MutableStateFlow(UrlProbeUiState())
  val urlProbeState: StateFlow<UrlProbeUiState> = _urlProbeState.asStateFlow()

  private var urlProbeJob: Job? = null

  private val engineStarted = AtomicBoolean(false)

  @Volatile private var lastRenderedVersion: Long = Long.MIN_VALUE

  // Strictly lazy: remains null on cold start until the user taps the top-right Browser icon.
  private var browserTabManager: BrowserTabManager? = null

  /**
   * Called strictly after the first Compose frame draws (from `Dispatchers.IO`) so cold-start
   * frame 0 runs with zero native `.so` loading, SQLite, or snapshot-polling contention.
   */
  fun startEngineAfterFirstFrame() {
    if (!engineStarted.compareAndSet(false, true)) return
    (getApplication<Application>() as? OneForAllApp)?.ensureNativeCoreInitialized()
    startSnapshotLoop()
  }

  fun getOrCreateBrowserTabManager(): BrowserTabManager {
    return browserTabManager ?: BrowserTabManager().also { browserTabManager = it }
  }

  /**
   * Non-blocking lifecycle hook called when [MainActivity] pauses.
   * Performs zero synchronous JNI, zero `pauseTimers()`, and zero `CookieManager.flush()` on the
   * main thread.
   */
  fun onActivityPaused() {
    val manager = browserTabManager ?: return
    if (manager.state.value.initialized) {
      manager.pauseForBackground()
    }
  }

  /**
   * Non-blocking lifecycle hook called when [MainActivity] moves to background.
   * Deduplicates against `onActivityPaused()` and runs debounced `CookieManager.flush()` strictly
   * on `Dispatchers.IO` (only if the browser was opened).
   */
  fun onActivityBackgrounded() {
    val manager = browserTabManager ?: return
    if (manager.state.value.initialized) {
      manager.pauseForBackground()
      manager.flushCookiesAsync()
    }
  }

  override fun onCleared() {
    browserTabManager?.destroyAll()
    browserTabManager = null
    super.onCleared()
  }

  private fun publishSnapshot(next: EngineSnapshotDto, markInitialized: Boolean = true) {
    _snapshot.value = next
    _uiState.update { prev ->
      prev.copy(
        isInitialized = prev.isInitialized || markInitialized || next.initialized,
        snapshot = next,
      )
    }
  }

  private fun publishToast(message: String?) {
    _toastMessage.value = message
    _uiState.update { it.copy(toastMessage = message) }
  }

  private fun hasActiveDownloads(snapshot: EngineSnapshotDto): Boolean =
    snapshot.activeDownloads > 0 ||
      snapshot.tasks.any { it.isActive || AndroidMediaMuxerBridge.isTaskPendingMux(it) }

  private fun fetchAndPublishSnapshot(
    syncService: Boolean = false,
    checkMux: Boolean = false,
  ): EngineSnapshotDto {
    val version = NativeRustBridge.safeGetStateVersion()
    val next = NativeRustBridge.safeGetSnapshot()
    if (version > 0L) {
      lastRenderedVersion = version
    }
    publishSnapshot(next, markInitialized = true)
    if (syncService) {
      syncForegroundService(hasActiveDownloads(next))
    }
    if (checkMux) {
      triggerPendingMuxTasksIfAny(next.tasks)
    }
    return next
  }

  private fun startSnapshotLoop() {
    viewModelScope.launch(Dispatchers.IO) {
      // Wait off the main thread for OneForAllApp lazy .so load + nativeInit()
      val nativeReady =
        (getApplication<Application>() as? OneForAllApp)?.awaitNativeCoreReady() ?: false
      if (!nativeReady) {
        // Still mark UI initialized so ReportDrawnWhen records first frame cleanly
        publishSnapshot(_snapshot.value, markInitialized = true)
      }

      while (isActive) {
        val currentVersion = NativeRustBridge.safeGetStateVersion()
        val snap =
          if (
            currentVersion > 0L &&
              currentVersion == lastRenderedVersion &&
              _uiState.value.isInitialized
          ) {
            _snapshot.value
          } else if (currentVersion > 0L || !_uiState.value.isInitialized) {
            val next = NativeRustBridge.safeGetSnapshot()
            if (currentVersion > 0L) {
              lastRenderedVersion = currentVersion
            }
            publishSnapshot(next, markInitialized = true)
            syncForegroundService(hasActiveDownloads(next))
            triggerPendingMuxTasksIfAny(next.tasks)
            next
          } else {
            _snapshot.value
          }

        val hasActiveWork = hasActiveDownloads(snap) || AndroidMediaMuxerBridge.hasActiveMuxJobs()
        delay(if (hasActiveWork) ACTIVE_POLL_INTERVAL_MS else IDLE_POLL_INTERVAL_MS)
      }
    }
  }

  private fun triggerPendingMuxTasksIfAny(tasks: List<DownloadTaskDto>) {
    AndroidMediaMuxerBridge.launchPendingMuxJobs(
      context = getApplication<Application>(),
      scope = viewModelScope,
      tasks = tasks,
    ) { task, outcome ->
      if (outcome.ok) {
        val finalDisplayName = File(outcome.outputPath).name.ifBlank { task.name }
        publishToast("Merged video & audio: $finalDisplayName")
      } else {
        val errMsg = outcome.errorMessage ?: "Failed to merge adaptive video and audio"
        Log.e(TAG, "Mux failed for task ${task.id}: $errMsg")
        publishToast(errMsg)
      }
      fetchAndPublishSnapshot()
    }
  }

  private fun syncForegroundService(hasActive: Boolean) {
    if (hasActive) {
      DownloadForegroundService.startOrSync(getApplication<Application>())
    }
  }

  fun refreshNow() {
    viewModelScope.launch(Dispatchers.IO) {
      fetchAndPublishSnapshot(syncService = true, checkMux = true)
    }
  }

  fun showToast(message: String) {
    publishToast(message)
  }

  fun clearToastMessage() {
    publishToast(null)
  }

  fun probeDownloadUrl(
    url: String,
    headers: Map<String, String> = emptyMap(),
  ) {
    val trimmed = url.trim()
    urlProbeJob?.cancel()
    if (trimmed.isEmpty()) {
      _urlProbeState.value = UrlProbeUiState()
      return
    }
    val lower = trimmed.lowercase(Locale.US)
    val isSupportedScheme =
      lower.startsWith("http://") ||
        lower.startsWith("https://") ||
        lower.startsWith("magnet:") ||
        lower.startsWith("ed2k://")
    if (!isSupportedScheme) {
      _urlProbeState.value = UrlProbeUiState(url = trimmed, isLoading = false, result = null)
      return
    }

    _urlProbeState.value = UrlProbeUiState(url = trimmed, isLoading = true, result = null)
    urlProbeJob =
      viewModelScope.launch(Dispatchers.IO) {
        delay(URL_PROBE_DEBOUNCE_MS)
        startEngineAfterFirstFrame()
        (getApplication<Application>() as? OneForAllApp)?.awaitNativeCoreReady()
        val probed = NativeRustBridge.safeProbeDownloadUrl(trimmed, headers)
        if (_urlProbeState.value.url == trimmed) {
          _urlProbeState.value =
            UrlProbeUiState(
              url = trimmed,
              isLoading = false,
              result = probed,
            )
        }
      }
  }

  fun clearUrlProbe() {
    urlProbeJob?.cancel()
    urlProbeJob = null
    _urlProbeState.value = UrlProbeUiState()
  }

  fun renameTask(taskId: String, newBaseName: String, lockedExtension: String) {
    val combined = Formatters.combineFilenameWithLockedExtension(newBaseName, lockedExtension)
    if (combined.isBlank()) return
    viewModelScope.launch(Dispatchers.IO) {
      val rc = NativeRustBridge.safeRenameTask(taskId, combined)
      if (rc == 0) {
        publishToast("Renamed to $combined")
      } else {
        publishToast("Unable to rename file (code $rc)")
      }
      fetchAndPublishSnapshot()
    }
  }

  fun enqueueDownload(
    url: String,
    fileName: String? = null,
    maxConnections: Int? = null,
    expectedChecksum: String? = null,
    customHeaders: Map<String, String> = emptyMap(),
    originalExt: String? = null,
    mimeType: String? = null,
    knownTotalBytes: Long? = null,
    knownSupportsRange: Boolean? = null,
    etag: String? = null,
    lastModified: String? = null,
  ) {
    val trimmed = url.trim()
    if (trimmed.isEmpty()) return
    val lower = trimmed.lowercase(Locale.US)
    val protocol =
      when {
        lower.startsWith("ed2k://") -> "ed2k"
        lower.startsWith("magnet:?") || lower.endsWith(".torrent") -> "torrent"
        lower.contains(".m3u8") -> "hls"
        else -> "http"
      }
    val cleanName = fileName?.trim()?.takeIf { it.isNotEmpty() }
    val cleanChecksum = expectedChecksum?.trim()?.takeIf { it.isNotEmpty() }
    val resolvedOriginalExt =
      originalExt?.trim()?.trimStart('.')?.takeIf { it.isNotEmpty() }
        ?: cleanName?.let { Formatters.splitFilenameAndExtension(it).second.trimStart('.').takeIf(String::isNotEmpty) }
    val request =
      EnqueueDownloadRequestDto(
        url = trimmed,
        fileName = cleanName,
        originalExt = resolvedOriginalExt,
        protocol = protocol,
        mimeType = mimeType?.trim()?.takeIf { it.isNotEmpty() },
        maxConnections = maxConnections,
        customHeaders = customHeaders,
        expectedChecksum = cleanChecksum,
        expectedChecksumAlgo = if (cleanChecksum != null) "auto" else "none",
        knownTotalBytes = knownTotalBytes?.takeIf { it > 0L },
        knownSupportsRange = knownSupportsRange,
        etag = etag?.trim()?.takeIf { it.isNotEmpty() },
        lastModified = lastModified?.trim()?.takeIf { it.isNotEmpty() },
      )
    dispatchEnqueue(request, displayName = cleanName ?: trimmed.take(48))
  }

  /**
   * Enqueues a media stream selected from [MediaFetcherBottomSheet] or [AddDownloadBottomSheet],
   * forwarding the exact `format.protocol` (`"hls"`, `"youtube"`, or `"http"`), `pairedAudioUrl`,
   * `mimeType`, `suggestedFilename`, `originalExt`, and `requiredHeaders` produced by Rust verbatim.
   */
  fun enqueueMediaDownload(
    format: MediaStreamFormatDto,
    suggestedFilename: String,
    maxConnections: Int? = null,
    videoId: String? = null,
    originalExt: String? = null,
  ) {
    val trimmedUrl = format.url.trim()
    if (trimmedUrl.isEmpty()) return

    val resolvedProtocol =
      format.protocol.trim().ifEmpty {
        if (format.isHls) "hls" else "http"
      }
    val pairedAudio =
      format.pairedAudioUrl?.trim()?.takeIf { it.isNotEmpty() }
        ?: format.audioUrl?.trim()?.takeIf { it.isNotEmpty() }
    val cleanFileName = suggestedFilename.trim().takeIf { it.isNotEmpty() }
    val cleanVideoId = videoId?.trim()?.takeIf { it.isNotEmpty() }
    val resolvedOriginalExt =
      originalExt?.trim()?.trimStart('.')?.takeIf { it.isNotEmpty() }
        ?: cleanFileName?.let { Formatters.splitFilenameAndExtension(it).second.trimStart('.').takeIf(String::isNotEmpty) }
        ?: format.container.trim().lowercase(Locale.US).takeIf { it.isNotEmpty() && it != "m3u8" && it != "m3u" }
        ?: if (format.hasVideo) "mp4" else "m4a"

    val sanitizedRequiredHeaders = sanitizeMediaHeadersForUrl(trimmedUrl, format.requiredHeaders)

    val request =
      EnqueueDownloadRequestDto(
        url = trimmedUrl,
        audioUrl = pairedAudio,
        pairedAudioUrl = pairedAudio,
        fileName = cleanFileName,
        originalExt = resolvedOriginalExt,
        protocol = resolvedProtocol,
        mimeType = format.mimeType.trim().takeIf { it.isNotEmpty() },
        videoId = cleanVideoId,
        maxConnections = maxConnections,
        requiredHeaders = sanitizedRequiredHeaders,
        knownTotalBytes = format.contentLengthBytes.takeIf { it > 0L },
        knownSupportsRange = if (format.isHls || resolvedProtocol.equals("hls", ignoreCase = true)) null else true,
      )
    dispatchEnqueue(request, displayName = cleanFileName ?: trimmedUrl.take(48))
  }

  /**
   * Preserves Rust-emitted `User-Agent` and protocol headers verbatim, while ensuring mobile
   * YouTube GVS stream URLs (`c=IOS`, `c=ANDROID_VR`, `c=ANDROID`) never carry conflicting WebView
   * `Referer`, `Origin`, or `Cookie` headers.
   */
  private fun sanitizeMediaHeadersForUrl(
    streamUrl: String,
    headers: Map<String, String>,
  ): Map<String, String> {
    if (headers.isEmpty()) return emptyMap()
    val lowerUrl = streamUrl.lowercase(Locale.US)
    val isMobileGvsClient =
      lowerUrl.contains("googlevideo.com") &&
        (lowerUrl.contains("c=ios") ||
          lowerUrl.contains("c=android_vr") ||
          lowerUrl.contains("c=android"))
    if (!isMobileGvsClient) return headers
    return headers.filterKeys { key ->
      !key.equals("Referer", ignoreCase = true) &&
        !key.equals("Origin", ignoreCase = true) &&
        !key.equals("Cookie", ignoreCase = true)
    }
  }

  private fun dispatchEnqueue(request: EnqueueDownloadRequestDto, displayName: String) {
    viewModelScope.launch(Dispatchers.IO) {
      startEngineAfterFirstFrame()
      (getApplication<Application>() as? OneForAllApp)?.awaitNativeCoreReady()
      val response = NativeRustBridge.safeEnqueueDownload(request)
      if (response.ok) {
        // Always start/sync DownloadForegroundService immediately on ok == true so Android 17
        // grants foreground dataSync priority + WakeLock + WifiLock before any app switch.
        DownloadForegroundService.startOrSync(getApplication<Application>())
        publishToast("Download started: $displayName")
      } else {
        val errMsg = response.error?.takeIf { it.isNotBlank() } ?: "Unable to start download"
        Log.e(
          TAG,
          "nativeEnqueueDownload rejected (protocol=${request.protocol}, url=${request.url}): $errMsg",
        )
        publishToast(errMsg)
      }
      fetchAndPublishSnapshot(syncService = response.ok, checkMux = true)
    }
  }

  fun pauseOrResume(taskId: String) {
    AndroidMediaMuxerBridge.clearTerminalState(taskId)
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safePauseResume(taskId)
      fetchAndPublishSnapshot(syncService = true, checkMux = true)
    }
  }

  fun pauseOrResumeTasks(taskIds: Collection<String>) {
    if (taskIds.isEmpty()) return
    taskIds.forEach { AndroidMediaMuxerBridge.clearTerminalState(it) }
    viewModelScope.launch(Dispatchers.IO) {
      taskIds.forEach { id -> NativeRustBridge.safePauseResume(id) }
      fetchAndPublishSnapshot(syncService = true, checkMux = true)
    }
  }

  fun deleteTasks(taskIds: Collection<String>, deleteFiles: Boolean) {
    if (taskIds.isEmpty()) return
    taskIds.forEach { AndroidMediaMuxerBridge.clearTerminalState(it) }
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeDeleteTasks(taskIds.toList(), deleteFiles)
      fetchAndPublishSnapshot(syncService = true)
    }
  }

  fun updateTaskUrl(taskId: String, newUrl: String, cookie: String?, referer: String?) {
    val cleanUrl = newUrl.trim()
    if (cleanUrl.isEmpty()) return
    AndroidMediaMuxerBridge.clearTerminalState(taskId)
    val headers = buildMap {
      cookie?.trim()?.takeIf { it.isNotEmpty() }?.let { put("Cookie", it) }
      referer?.trim()?.takeIf { it.isNotEmpty() }?.let { put("Referer", it) }
    }
    viewModelScope.launch(Dispatchers.IO) {
      val rc = NativeRustBridge.safeUpdateTaskUrl(taskId, cleanUrl, headers)
      if (rc == 0) {
        DownloadForegroundService.startOrSync(getApplication<Application>())
      } else {
        publishToast("Failed to update URL (code $rc)")
      }
      fetchAndPublishSnapshot(syncService = rc == 0, checkMux = true)
    }
  }

  fun setExpectedChecksum(taskId: String, algo: String, expectedHex: String) {
    val cleanHex = expectedHex.trim()
    if (cleanHex.isEmpty()) return
    viewModelScope.launch(Dispatchers.IO) {
      val accepted = NativeRustBridge.safeSetExpectedChecksum(taskId, algo, cleanHex)
      if (accepted) {
        DownloadForegroundService.startOrSync(getApplication<Application>())
      }
      publishToast(
        if (accepted) {
          "Expected checksum saved — verifying in native engine"
        } else {
          "Invalid checksum format or task unavailable"
        }
      )
      fetchAndPublishSnapshot(syncService = accepted)
    }
  }

  fun triggerChecksumVerifyAndRepair(taskId: String) {
    viewModelScope.launch(Dispatchers.IO) {
      val started = NativeRustBridge.safeTriggerChecksumVerifyAndRepair(taskId)
      if (started) {
        DownloadForegroundService.startOrSync(getApplication<Application>())
      }
      publishToast(
        if (started) {
          "Post-download checksum verification & auto-repair started"
        } else {
          "Unable to start verification (task active or file missing)"
        }
      )
      fetchAndPublishSnapshot(syncService = started)
    }
  }

  fun setOrbotEnabled(enabled: Boolean) {
    // Optimistically reflect in UI snapshot while Rust persists & rebuilds socks5h client
    val current = _snapshot.value
    publishSnapshot(
      current.copy(
        torSocks5hEnabled = enabled,
        settings = current.settings.copy(orbotEnabled = enabled),
      ),
      markInitialized = false,
    )
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeSetOrbotEnabled(enabled)
      fetchAndPublishSnapshot()
    }
  }

  fun setContinueDownloadsScreenOff(enabled: Boolean) {
    saveSettings(_snapshot.value.settings.copy(continueDownloadsScreenOff = enabled))
  }

  fun saveSettings(updated: AppSettingsDto) {
    publishSnapshot(
      _snapshot.value.copy(
        quicEnabled = updated.quicEnabled,
        torSocks5hEnabled = updated.orbotEnabled,
        settings = updated,
      ),
      markInitialized = false,
    )
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeSaveSettings(updated)
      fetchAndPublishSnapshot(syncService = true)
    }
  }

  fun setSiteAdblock(domain: String, enabled: Boolean) {
    val clean = domain.trim().lowercase(Locale.US)
    if (clean.isEmpty()) return
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeSetSiteAdblock(clean, enabled)
      fetchAndPublishSnapshot()
    }
  }

  fun refreshAdblockFilters() {
    if (_isRefreshingFilters.value) return
    viewModelScope.launch(Dispatchers.IO) {
      _isRefreshingFilters.value = true
      _uiState.update { it.copy(isRefreshingFilters = true) }
      val count = NativeRustBridge.safeRefreshAdblockFilters()
      fetchAndPublishSnapshot()
      _isRefreshingFilters.value = false
      _uiState.update { it.copy(isRefreshingFilters = false) }
      if (count >= 0) {
        publishToast("AdBlock filters updated ($count rules)")
      }
    }
  }

  fun refreshTrackers() {
    if (_isRefreshingTrackers.value) return
    viewModelScope.launch(Dispatchers.IO) {
      _isRefreshingTrackers.value = true
      _uiState.update { it.copy(isRefreshingTrackers = true) }
      val summary = NativeRustBridge.safeRefreshTrackers()
      fetchAndPublishSnapshot()
      _isRefreshingTrackers.value = false
      _uiState.update { it.copy(isRefreshingTrackers = false) }
      if (summary != null) {
        publishToast("Updated ${summary.totalUniqueTrackers} unique trackers")
      }
    }
  }

  fun addTrackerSub(url: String) {
    val clean = url.trim()
    if (clean.isEmpty()) return
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeAddTrackerSub(clean)
      fetchAndPublishSnapshot()
    }
  }

  fun removeTrackerSub(urlOrId: String) {
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeRemoveTrackerSub(urlOrId)
      fetchAndPublishSnapshot()
    }
  }

  fun toggleTrackerSub(urlOrId: String, enabled: Boolean) {
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeToggleTrackerSub(urlOrId, enabled)
      fetchAndPublishSnapshot()
    }
  }

  fun saveCustomTrackers(rawText: String) {
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeSaveCustomTrackers(rawText)
      fetchAndPublishSnapshot()
      publishToast("Custom trackers saved")
    }
  }

  suspend fun fetchTaskDetails(taskId: String): DownloadTaskDto? =
    withContext(Dispatchers.IO) {
      NativeRustBridge.safeGetTaskDetails(taskId)
        ?: _snapshot.value.tasks.firstOrNull { it.id == taskId }
    }

  suspend fun fetchMediaFormats(
    pageUrl: String,
    sniffedEntries: List<SniffedMediaInputDto>,
  ): MediaFetchResultDto? =
    withContext(Dispatchers.IO) {
      val ytVideoId = BrowserTabManager.extractYouTubeVideoId(pageUrl)
      val enrichedEntries =
        if (ytVideoId != null) {
          val manager = browserTabManager
          val activeTabId = manager?.state?.value?.activeTabId
          val sessionHint = manager?.buildYouTubeSessionHint(tabId = activeTabId, pageUrl = pageUrl)
          when {
            sniffedEntries.isEmpty() && sessionHint != null -> listOf(sessionHint)
            sniffedEntries.isEmpty() ->
              listOf(
                SniffedMediaInputDto(
                  url = pageUrl,
                  referer = pageUrl,
                  origin = "https://www.youtube.com",
                  videoId = ytVideoId,
                )
              )
            sessionHint != null ->
              sniffedEntries.map { entry ->
                entry.copy(
                  pot = sessionHint.pot ?: entry.pot,
                  visitorData = sessionHint.visitorData ?: entry.visitorData,
                  videoId = entry.videoId ?: ytVideoId,
                  sts = sessionHint.sts ?: entry.sts,
                  clientVersion = sessionHint.clientVersion ?: entry.clientVersion,
                  hlsManifestUrl = sessionHint.hlsManifestUrl ?: entry.hlsManifestUrl,
                  playerJsUrl = sessionHint.playerJsUrl ?: entry.playerJsUrl,
                  cookie = sessionHint.cookie ?: entry.cookie,
                )
              }
            else -> sniffedEntries
          }
        } else {
          sniffedEntries
        }
      NativeRustBridge.safeFetchMediaFormats(pageUrl, enrichedEntries)
    }

  fun cancelActiveMediaFetch(tabId: String) {
    if (tabId.isBlank()) return
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeCancelActiveMediaFetch(tabId)
    }
  }

  fun addFavorite(title: String, url: String) {
    val cleanUrl = url.trim()
    if (cleanUrl.isEmpty()) return
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeAddFavorite(title.trim().ifEmpty { cleanUrl }, cleanUrl)
      fetchAndPublishSnapshot()
    }
  }

  fun removeFavorite(url: String) {
    val cleanUrl = url.trim()
    if (cleanUrl.isEmpty()) return
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeRemoveFavorite(cleanUrl)
      fetchAndPublishSnapshot()
    }
  }

  fun updateFavorite(oldUrl: String, newTitle: String, newUrl: String) {
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeRemoveFavorite(oldUrl.trim())
      NativeRustBridge.safeAddFavorite(newTitle.trim().ifEmpty { newUrl.trim() }, newUrl.trim())
      fetchAndPublishSnapshot()
    }
  }

  companion object {
    private const val TAG = "OneForAllViewModel"
    private const val ACTIVE_POLL_INTERVAL_MS = 350L
    private const val IDLE_POLL_INTERVAL_MS = 2000L
    private const val URL_PROBE_DEBOUNCE_MS = 300L
  }
}
