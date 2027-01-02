package com.oneforall.oneforall.ui

import android.app.Application
import android.content.ClipboardManager
import android.content.Context
import android.content.SharedPreferences
import android.os.Build
import android.os.Environment
import android.util.Log
import androidx.compose.runtime.Immutable
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import org.json.JSONArray
import org.json.JSONObject
import com.oneforall.oneforall.OneForAllApp
import com.oneforall.oneforall.bridge.YtDlpEngineBridge
import com.oneforall.oneforall.nativebridge.AppSettingsDto
import com.oneforall.oneforall.nativebridge.DownloadTaskDto
import com.oneforall.oneforall.nativebridge.EngineSnapshotDto
import com.oneforall.oneforall.nativebridge.EnqueueDownloadRequestDto
import com.oneforall.oneforall.nativebridge.MediaFetchResultDto
import com.oneforall.oneforall.nativebridge.MediaStreamFormatDto
import com.oneforall.oneforall.nativebridge.NativeRustBridge
import com.oneforall.oneforall.nativebridge.NativeSnapshotReader
import com.oneforall.oneforall.nativebridge.SniffedMediaInputDto
import com.oneforall.oneforall.nativebridge.UrlProbeResultDto
import com.oneforall.oneforall.service.BatteryOptimizationHelper
import com.oneforall.oneforall.service.DownloadForegroundService
import com.oneforall.oneforall.ui.browser.BrowserAssetItemUi
import com.oneforall.oneforall.ui.browser.BrowserTabManager
import com.oneforall.oneforall.ui.browser.classifyBrowserAssetCategory
import java.io.File
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.conflate
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.flowOn
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.stateIn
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
 * `nativeProbeDownloadUrl` (both pasted YouTube links and direct/Tor links).
 */
@Immutable
data class UrlProbeUiState(
  val url: String = "",
  val isLoading: Boolean = false,
  val result: UrlProbeResultDto? = null,
)

/**
 * Automatic YouTube quality detection state for the active Browser tab, backed by Rust's
 * 10-minute TTL `probed_metadata_cache` and `YtDlpEngineBridge` (`yt-dlp` + QuickJS).
 */
@Immutable
data class BrowserYouTubeUiState(
  val videoId: String? = null,
  val url: String? = null,
  val isDetecting: Boolean = false,
  val mediaResult: MediaFetchResultDto? = null,
  val errorMessage: String? = null,
) {
  val detectedQualityCount: Int
    get() {
      val r = mediaResult ?: return 0
      return r.adaptiveVideoStreams.size + r.progressiveStreams.size + r.adaptiveAudioStreams.size
    }
}

/**
 * Per-tab Download FAB badge metadata (file format pill e.g. `.mkv`, `.mp4`, `.jpg`, `.zip`
 * paired with file size pill e.g. `153.1 MB`, `1.42 GB`), populated exclusively from Rust's
 * `nativeFetchMediaFormats`, `nativeProbeDownloadUrl`, and `nativeClassifyFileBadge`.
 */
@Immutable
data class BrowserFabBadgeUiState(
  val tabId: String? = null,
  val pageUrl: String = "",
  val detectedFileSizeText: String? = null,
  val detectedFileExtension: String? = null,
  val detectedTotalBytes: Long = 0L,
  val directProbeResult: UrlProbeResultDto? = null,
  val directDownloadHeaders: Map<String, String> = emptyMap(),
  val isProbingDirectFile: Boolean = false,
  val thumbnailUrl: String? = null,
)

/**
 * Floating top banner event shown inside [com.oneforall.oneforall.ui.browser.BrowserScreen]
 * whenever any video, audio, or direct file download starts from the built-in browser.
 */
@Immutable
data class BrowserDownloadBannerState(
  val id: Long,
  val fileName: String,
  val detailText: String,
  val isAudioOnly: Boolean = false,
)

@Immutable
data class BrowserSettingsSlice(
  val settings: AppSettingsDto = AppSettingsDto(),
  val torSocks5hEnabled: Boolean = false,
  val quicEnabled: Boolean = false,
  val adblockRulesLoaded: Int = 0,
)

/**
 * `@Immutable` pre-warmed Settings UI state rendered instantaneously on Frame 1 when opening
 * Settings. All directory size calculations, SQLite task counts, Orbot reachability checks,
 * Binder permission checks, and cached `yt-dlp` version reads execute off the Main thread.
 */
@Immutable
data class SettingsUiState(
  val settings: AppSettingsDto = AppSettingsDto(),
  val quicEnabled: Boolean = false,
  val torSocks5hEnabled: Boolean = false,
  val orbotReachable: Boolean = false,
  val adblockRulesLoaded: Int = 0,
  val muxStagingBytes: Long = 0L,
  val playerJsBytes: Long = 0L,
  val ejsBundlesBytes: Long = 0L,
  val cacheDirBytes: Long = 0L,
  val sqliteTaskCount: Long = 0L,
  val ytDlpVersion: String = "",
  val isBatteryExempt: Boolean = true,
  val hasAllFilesAccess: Boolean = true,
  val isMetricsLoaded: Boolean = false,
)

@Immutable
data class CategorizedDownloadsUi(
  val downloading: List<DownloadTaskDto> = emptyList(),
  val completed: List<DownloadTaskDto> = emptyList(),
  val failed: List<DownloadTaskDto> = emptyList(),
  val hasActive: Boolean = false,
)

@Immutable
data class DownloadItemUi(
  val id: String,
  val name: String,
  val url: String,
  val finalPath: String,
  val protocol: String,
  val status: String,
  val statusBadge: String,
  val isMuxing: Boolean,
  val totalBytes: Long,
  val downloadedBytes: Long,
  val speedBps: Long,
  val etaSeconds: Long?,
  val progressFraction: Float,
  val speedText: String,
  val etaText: String,
  val sizeText: String,
  val activeConnections: Int,
  val targetConnections: Int,
  val createdAtEpoch: Long,
  val completedAtEpoch: Long?,
  val errorMessage: String?,
)

@Immutable
data class DownloadsSlice(
  val version: Long = 0L,
  val initialized: Boolean = false,
  val activeCount: Int = 0,
  val muxingCount: Int = 0,
  val totalSpeedBps: Long = 0L,
  val totalSpeedText: String = "—",
  val quicEnabled: Boolean = true,
  val torSocks5hEnabled: Boolean = false,
  val adblockRulesLoaded: Int = 0,
  val networkGeneration: Long = 0L,
  val tasks: List<DownloadItemUi> = emptyList(),
)

@Immutable
data class BrowserChromeSlice(
  val activeTabId: String? = null,
  val activeUrl: String = "",
  val activeTitle: String = "",
  val isHomePage: Boolean = true,
  val isLoading: Boolean = false,
  val progress: Int = 0,
  val canGoBack: Boolean = false,
  val canGoForward: Boolean = false,
  val tabCount: Int = 1,
  val blockedCount: Int = 0,
  val torEnabled: Boolean = false,
)

@Immutable
data class MediaSheetSlice(
  val isVisible: Boolean = false,
  val isTabSwitcherVisible: Boolean = false,
  val isYouTubePage: Boolean = false,
  val isFetchingGenericMedia: Boolean = false,
  val hasPendingWebViewDownload: Boolean = false,
)

private data class TabBadgeInput(
  val tabId: String,
  val url: String,
  val isHomePage: Boolean,
  val youtubeVideoId: String?,
  val detectedDownloadUrl: String?,
  val detectedDownloadFileName: String?,
  val detectedDownloadMimeType: String?,
  val detectedDownloadContentLength: Long,
  val detectedDownloadHeaders: Map<String, String>,
  val sniffedMediaCount: Int,
  val sniffedRevision: Int,
)

private data class PendingBannerInfo(
  val fileName: String,
  val detailText: String,
  val isAudioOnly: Boolean,
)

/**
 * `@Immutable` per-connection slot parsed via manual `org.json` (zero reflection, 100% R8 safe)
 * from Rust's live `nativeGetTaskDetailsJson` payload every 250ms.
 */
@Immutable
data class LiveConnectionSlotUi(
  val connectionIndex: Int,
  val startByte: Long,
  val currentByte: Long,
  val endByte: Long,
  val downloadedBytes: Long,
  val cumulativeDownloadedBytes: Long,
  val speedBps: Long,
  val status: String,
  val retryCount: Int,
  val lastError: String?,
) {
  val totalBytes: Long
    get() = if (endByte >= startByte) (endByte - startByte + 1L) else 0L

  val progressFraction: Float
    get() {
      val span = totalBytes
      if (span <= 0L) return if (status == "completed") 1f else 0f
      val byOffset =
        if (currentByte >= startByte) (currentByte - startByte).coerceAtLeast(downloadedBytes)
        else downloadedBytes
      return (byOffset.toDouble() / span.toDouble()).toFloat().coerceIn(0f, 1f)
    }
}

/**
 * `@Immutable` live task telemetry snapshot pushed every 250ms to Task Details & Statistics.
 */
@Immutable
data class LiveTaskStatsUi(
  val taskId: String,
  val name: String,
  val status: String,
  val totalBytes: Long,
  val downloadedBytes: Long,
  val speedBps: Long,
  val avgSpeedBps: Long,
  val etaSeconds: Long?,
  val durationSecs: Long,
  val activeConnections: Int,
  val targetConnections: Int,
  val maxConnections: Int,
  val speedHistoryBps: List<Long>,
  val connections: List<LiveConnectionSlotUi>,
) {
  val progressFraction: Float
    get() =
      if (totalBytes > 0L) {
        (downloadedBytes.toDouble() / totalBytes.toDouble()).toFloat().coerceIn(0f, 1f)
      } else {
        0f
      }

  val isActive: Boolean
    get() = status == "downloading" || status == "verifying" || status == "muxing" || status == "muxing_ready"
}

/**
 * Lightweight browser-sniffed asset cached in RAM for instant Frame-0 display inside the FAB sheet.
 */
@Immutable
data class LocalSniffedAssetUi(
  val url: String,
  val label: String,
  val mimeType: String?,
  val headers: Map<String, String>,
)

/**
 * Thin Compose state holder polling immutable coarse-grained snapshots from Rust (`liboneforall_rust.so`)
 * via zero-allocation `nativeGetStateVersion()` gating strictly on [Dispatchers.IO].
 *
 * Strictly zero download, networking, adblock, JSON parsing, format ranking, caching, speed math,
 * tracker, or storage logic lives here.
 */
class OneForAllViewModel(application: Application) : AndroidViewModel(application) {
  private val _uiState = MutableStateFlow(UiState())
  val uiState: StateFlow<UiState> = _uiState.asStateFlow()

  private val _snapshot = MutableStateFlow(EngineSnapshotDto())
  val snapshot: StateFlow<EngineSnapshotDto> = _snapshot.asStateFlow()

  private val _browserSettingsSlice = MutableStateFlow(BrowserSettingsSlice())
  val browserSettingsSlice: StateFlow<BrowserSettingsSlice> = _browserSettingsSlice.asStateFlow()

  private val _settingsSnapshot = MutableStateFlow(EngineSnapshotDto())
  val settingsSnapshot: StateFlow<EngineSnapshotDto> = _settingsSnapshot.asStateFlow()

  private val _settingsUiState = MutableStateFlow(SettingsUiState())
  val settingsUiState: StateFlow<SettingsUiState> = _settingsUiState.asStateFlow()
  private val settingsMetricsRefreshing = AtomicBoolean(false)

  // Isolated 120 Hz StateFlow slices — updates in one slice NEVER invalidate unrelated screens.
  private val _downloadsUiState = MutableStateFlow(DownloadsSlice())
  val downloadsUiState: StateFlow<DownloadsSlice> = _downloadsUiState.asStateFlow()
  private val lastDownloadsProjectionVersion = AtomicLong(0L)
  private val downloadsProjectionInFlight = AtomicBoolean(false)

  private val _browserChromeState = MutableStateFlow(BrowserChromeSlice())
  val browserChromeState: StateFlow<BrowserChromeSlice> = _browserChromeState.asStateFlow()

  private val _browserFabBadgeCount = MutableStateFlow(0)
  val browserFabBadgeCount: StateFlow<Int> = _browserFabBadgeCount.asStateFlow()

  private val _mediaSheetState = MutableStateFlow(MediaSheetSlice())
  val mediaSheetState: StateFlow<MediaSheetSlice> = _mediaSheetState.asStateFlow()

  @OptIn(ExperimentalCoroutinesApi::class)
  private val defaultBoundedDispatcher = Dispatchers.Default.limitedParallelism(2)

  // Pre-partitioned off Main on bounded Dispatchers.Default so scrolling DownloadsScreen never filters tasks on Main.
  val categorizedDownloads: StateFlow<CategorizedDownloadsUi> =
    _snapshot
      .map { snap ->
        val downloading = ArrayList<DownloadTaskDto>()
        val completed = ArrayList<DownloadTaskDto>()
        val failed = ArrayList<DownloadTaskDto>()
        var hasActive = false
        for (t in snap.tasks) {
          if (t.internalHidden) continue
          when {
            t.isActive || t.isPaused -> {
              downloading.add(t)
              if (t.isActive || t.isMuxing) hasActive = true
            }
            t.isCompleted -> completed.add(t)
            t.isFailed -> failed.add(t)
          }
        }
        CategorizedDownloadsUi(
          downloading = downloading,
          completed = completed,
          failed = failed,
          hasActive = hasActive,
        )
      }
      .distinctUntilChanged()
      .flowOn(defaultBoundedDispatcher)
      .stateIn(viewModelScope, SharingStarted.Eagerly, CategorizedDownloadsUi())

  @Volatile private var lastAppliedOrbotProxyKey: String = ""

  private val _isRefreshingTrackers = MutableStateFlow(false)
  val isRefreshingTrackers: StateFlow<Boolean> = _isRefreshingTrackers.asStateFlow()

  private val _isRefreshingFilters = MutableStateFlow(false)
  val isRefreshingFilters: StateFlow<Boolean> = _isRefreshingFilters.asStateFlow()

  private val _toastMessage = MutableStateFlow<String?>(null)
  val toastMessage: StateFlow<String?> = _toastMessage.asStateFlow()

  private val _urlProbeState = MutableStateFlow(UrlProbeUiState())
  val urlProbeState: StateFlow<UrlProbeUiState> = _urlProbeState.asStateFlow()

  private val _browserYouTubeState = MutableStateFlow(BrowserYouTubeUiState())
  val browserYouTubeState: StateFlow<BrowserYouTubeUiState> = _browserYouTubeState.asStateFlow()

  private val _browserFabBadgeState = MutableStateFlow(BrowserFabBadgeUiState())
  val browserFabBadgeState: StateFlow<BrowserFabBadgeUiState> = _browserFabBadgeState.asStateFlow()

  private val _universalBrowserAssets =
    MutableStateFlow<Map<String, List<BrowserAssetItemUi>>>(emptyMap())
  val universalBrowserAssets: StateFlow<Map<String, List<BrowserAssetItemUi>>> =
    _universalBrowserAssets.asStateFlow()
  private val lastBrowserAssetsVersionByTab = ConcurrentHashMap<String, Long>()

  private val bannerSeq = AtomicLong(0L)
  private val _browserDownloadBanner = MutableStateFlow<BrowserDownloadBannerState?>(null)
  val browserDownloadBanner: StateFlow<BrowserDownloadBannerState?> =
    _browserDownloadBanner.asStateFlow()

  // Defaults to true so the battery optimization banner NEVER flashes on cold start before prefs load.
  private val _batteryOptBannerDismissed = MutableStateFlow(true)
  val batteryOptBannerDismissed: StateFlow<Boolean> = _batteryOptBannerDismissed.asStateFlow()

  // Pre-cached clipboard URL updated off the main thread so FAB tap reads RAM in <0.1ms.
  private val _cachedClipboardUrl = MutableStateFlow<String?>(null)
  val cachedClipboardUrl: StateFlow<String?> = _cachedClipboardUrl.asStateFlow()
  @Volatile private var lastClipboardRawSignature: String = ""
  private var clipboardManagerRef: ClipboardManager? = null
  private val primaryClipChangedListener =
    ClipboardManager.OnPrimaryClipChangedListener { refreshClipboardCacheAsync() }

  // Live 250ms per-task telemetry polled directly from Rust's in-memory snapshot for Statistics & Details.
  private val _observedTaskStats = MutableStateFlow<LiveTaskStatsUi?>(null)
  val observedTaskStats: StateFlow<LiveTaskStatsUi?> = _observedTaskStats.asStateFlow()
  @Volatile private var observedStatsTaskId: String? = null
  private var observedStatsJob: Job? = null

  private val uiPrefs: SharedPreferences by lazy(LazyThreadSafetyMode.PUBLICATION) {
    getApplication<Application>().getSharedPreferences(UI_PREFS_NAME, Context.MODE_PRIVATE)
  }

  private val fabBadgeByTab = ConcurrentHashMap<String, BrowserFabBadgeUiState>()
  private val browserPreviewByVideoId = ConcurrentHashMap<String, MediaFetchResultDto>()
  private var lastDirectProbeKey: String = ""

  private var urlProbeJob: Job? = null
  private var ytFetchJob: Job? = null
  private var ytObserverJob: Job? = null
  private var ytPlayerCaptureJob: Job? = null
  private var tabBadgeObserverJob: Job? = null
  private var directFileProbeJob: Job? = null
  private var clipboardRefreshJob: Job? = null

  private val engineStarted = AtomicBoolean(false)

  private val snapshotReader = NativeSnapshotReader()
  @Volatile private var lastRenderedVersion: Long = Long.MIN_VALUE

  // Strictly lazy: remains null on cold start until the user taps the top-right Browser icon.
  private var browserTabManager: BrowserTabManager? = null

  init {
    loadBatteryBannerDismissedAsync()
    registerClipboardListener()
  }

  private fun loadBatteryBannerDismissedAsync() {
    viewModelScope.launch(Dispatchers.IO) {
      val dismissed =
        runCatching { uiPrefs.getBoolean(KEY_BATTERY_OPT_BANNER_DISMISSED, false) }
          .getOrDefault(false)
      _batteryOptBannerDismissed.value = dismissed
    }
  }

  fun dismissBatteryOptBanner() {
    _batteryOptBannerDismissed.value = true
    viewModelScope.launch(Dispatchers.IO) {
      runCatching {
        uiPrefs.edit().putBoolean(KEY_BATTERY_OPT_BANNER_DISMISSED, true).apply()
      }
    }
  }

  private fun registerClipboardListener() {
    runCatching {
      val cm =
        getApplication<Application>().getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
      clipboardManagerRef = cm
      cm?.addPrimaryClipChangedListener(primaryClipChangedListener)
    }
  }

  fun refreshClipboardCacheAsync() {
    if (clipboardRefreshJob?.isActive == true) return
    clipboardRefreshJob =
      viewModelScope.launch(Dispatchers.Default) {
        val candidate =
          runCatching {
            val ctx = getApplication<Application>()
            val cm =
              clipboardManagerRef
                ?: (ctx.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager)
                  ?.also { clipboardManagerRef = it }
                ?: return@runCatching null
            val desc = cm.primaryClipDescription
            val ts =
              if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) desc?.timestamp ?: 0L else 0L
            val clip = cm.primaryClip ?: return@runCatching null
            if (clip.itemCount <= 0) return@runCatching null
            val raw = clip.getItemAt(0)?.coerceToText(ctx)?.toString()?.trim().orEmpty()
            val sig = "$ts:$raw"
            if (sig == lastClipboardRawSignature) return@runCatching _cachedClipboardUrl.value
            lastClipboardRawSignature = sig
            extractValidDownloadUrl(raw)
          }.getOrNull()
        _cachedClipboardUrl.value = candidate
      }
  }

  suspend fun readClipboardTextAsync(): String? =
    withContext(Dispatchers.Default) {
      runCatching {
        val ctx = getApplication<Application>()
        val cm =
          clipboardManagerRef
            ?: (ctx.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager)
              ?.also { clipboardManagerRef = it }
            ?: return@runCatching null
        val clip = cm.primaryClip ?: return@runCatching null
        if (clip.itemCount <= 0) return@runCatching null
        clip.getItemAt(0)?.coerceToText(ctx)?.toString()?.trim()?.takeIf { it.isNotEmpty() }
      }.getOrNull()
    }

  /**
   * Returns already-sniffed browser media assets purely from RAM without ever initializing WebView.
   */
  fun getInstantSniffedAssets(): List<LocalSniffedAssetUi> {
    val manager = browserTabManager?.takeIf { it.state.value.initialized } ?: return emptyList()
    val tab = manager.state.value.activeTab ?: return emptyList()
    val out = ArrayList<LocalSniffedAssetUi>()
    val seen = HashSet<String>()
    val directUrl = tab.detectedDownloadUrl?.trim().orEmpty()
    if (directUrl.isNotEmpty() && seen.add(directUrl)) {
      val name =
        tab.detectedDownloadFileName?.takeIf { it.isNotBlank() }
          ?: directUrl.substringBefore('?').substringBefore('#').substringAfterLast('/').ifBlank { directUrl }
      out.add(
        LocalSniffedAssetUi(
          url = directUrl,
          label = name,
          mimeType = tab.detectedDownloadMimeType,
          headers = tab.detectedDownloadHeaders,
        )
      )
    }
    if (tab.sniffedMediaCount > 0) {
      manager.getSniffedEntries(tab.id).asReversed().take(6).forEach { entry ->
        val u = entry.url.trim()
        if (u.isNotEmpty() && seen.add(u)) {
          val label =
            u.substringBefore('?').substringBefore('#').substringAfterLast('/').ifBlank { u }
          val headers =
            BrowserTabManager.sanitizeMediaRequestHeaders(
              buildMap {
                entry.referer?.takeIf { it.isNotBlank() }?.let { put("Referer", it) }
                entry.origin?.takeIf { it.isNotBlank() }?.let { put("Origin", it) }
                entry.cookie?.takeIf { it.isNotBlank() }?.let { put("Cookie", it) }
                entry.userAgent?.takeIf { it.isNotBlank() }?.let { put("User-Agent", it) }
              }
            )
          out.add(
            LocalSniffedAssetUi(
              url = u,
              label = label,
              mimeType = entry.mimeType,
              headers = headers,
            )
          )
        }
      }
    }
    return out
  }

  /**
   * Starts or stops the dedicated 250ms live telemetry poller for [taskId] (Statistics & Details).
   */
  fun setObservedStatsTask(taskId: String?) {
    val cleanId = taskId?.trim()?.takeIf { it.isNotEmpty() }
    if (cleanId == observedStatsTaskId && observedStatsJob?.isActive == (cleanId != null)) {
      return
    }
    observedStatsTaskId = cleanId
    observedStatsJob?.cancel()
    observedStatsJob = null
    if (cleanId == null) {
      _observedTaskStats.value = null
      return
    }
    // Seed immediately from current snapshot so Frame 0 never renders blank.
    _snapshot.value.tasks.firstOrNull { it.id == cleanId }?.let { task ->
      _observedTaskStats.value = buildFallbackLiveStats(task)
    }
    observedStatsJob =
      viewModelScope.launch(Dispatchers.IO) {
        while (isActive && observedStatsTaskId == cleanId) {
          val live =
            if (NativeRustBridge.isLoaded) {
              runCatching {
                NativeRustBridge.nativeGetTaskDetailsJson(cleanId)?.let { bytes ->
                  parseLiveTaskStatsJson(bytes.decodeToString())
                }
              }.getOrNull()
            } else {
              null
            }
          if (live != null) {
            if (_observedTaskStats.value != live) {
              _observedTaskStats.value = live
            }
          } else {
            _snapshot.value.tasks.firstOrNull { it.id == cleanId }?.let { fallbackTask ->
              val fallback = buildFallbackLiveStats(fallbackTask)
              if (_observedTaskStats.value != fallback) {
                _observedTaskStats.value = fallback
              }
            }
          }
          val pollDelay =
            if (_observedTaskStats.value?.isActive == true) {
              LIVE_STATS_POLL_INTERVAL_MS
            } else {
              LIVE_STATS_IDLE_POLL_INTERVAL_MS
            }
          delay(pollDelay)
        }
      }
  }

  /**
   * Called strictly after the first Compose frame draws (from `Dispatchers.IO`) so cold-start
   * frame 0 runs with zero native `.so` loading, SQLite, `YoutubeDL.init`, or snapshot-polling
   * contention.
   */
  fun startEngineAfterFirstFrame() {
    if (!engineStarted.compareAndSet(false, true)) return
    (getApplication<Application>() as? OneForAllApp)?.ensureNativeCoreInitialized()
    startSnapshotLoop()
  }

  fun getOrCreateBrowserTabManager(): BrowserTabManager {
    val existing = browserTabManager
    if (existing != null) return existing
    val created = BrowserTabManager()
    browserTabManager = created
    (getApplication<Application>() as? OneForAllApp)?.attachTabManagerForTrim(created)
    startYouTubeBrowserObserver(created)
    startBrowserTabBadgeObserver(created)
    return created
  }

  private fun startYouTubeBrowserObserver(manager: BrowserTabManager) {
    ytObserverJob?.cancel()
    ytObserverJob =
      viewModelScope.launch(Dispatchers.Default) {
        manager.currentYouTubeUrl
          .map { ytUrl -> ytUrl?.let(BrowserTabManager::extractYouTubeVideoId)?.trim()?.takeIf(String::isNotEmpty) }
          .distinctUntilChanged()
          .collect { vid ->
            val canonicalUrl = vid?.let { "https://www.youtube.com/watch?v=$it" }
            onBrowserYouTubeUrlChanged(
              youtubeUrl = canonicalUrl,
              videoId = vid,
              forceRefresh = false,
            )
          }
      }

    ytPlayerCaptureJob?.cancel()
    ytPlayerCaptureJob =
      viewModelScope.launch(Dispatchers.IO) {
        manager.youtubePlayerCaptures.collect { cap ->
          startEngineAfterFirstFrame()
          val preview =
            cap.ingestedPreview
              ?: run {
                (getApplication<Application>() as? OneForAllApp)?.awaitNativeCoreReady()
                NativeRustBridge.safeIngestBrowserYouTubePlayerJson(
                  videoId = cap.videoId,
                  webpageUrl = cap.webpageUrl,
                  playerResponseJson = cap.playerResponseJson,
                )
              }
              ?: return@collect
          val streamCount =
            preview.adaptiveVideoStreams.size +
              preview.progressiveStreams.size +
              preview.adaptiveAudioStreams.size
          if (streamCount == 0 || preview.error != null) return@collect

          browserPreviewByVideoId[cap.videoId] = preview

          var emittedForBadge: MediaFetchResultDto = preview
          _browserYouTubeState.update { cur ->
            val matchesActive =
              cur.videoId == cap.videoId ||
                (cur.videoId == null && manager.currentYouTubeVideoId.value == cap.videoId)
            if (!matchesActive) {
              cur
            } else if (
              cur.mediaResult?.extractor != "yt-dlp" &&
                cur.mediaResult?.extractor != "youtube-innertube"
            ) {
              val merged = mergeMissingAv1Dto(preview, cur.mediaResult)
              emittedForBadge = merged
              cur.copy(
                videoId = cap.videoId,
                url = cur.url ?: cap.webpageUrl,
                isDetecting = false,
                mediaResult = merged,
                errorMessage = null,
              )
            } else {
              val existing = cur.mediaResult
              val merged = mergeMissingAv1Dto(existing, preview)
              if (merged !== existing) {
                emittedForBadge = merged
                cur.copy(
                  videoId = cap.videoId,
                  url = cur.url ?: cap.webpageUrl,
                  isDetecting = false,
                  mediaResult = merged,
                  errorMessage = null,
                )
              } else {
                emittedForBadge = existing
                cur
              }
            }
          }
          val activeTab = browserTabManager?.state?.value?.activeTab
          if (activeTab != null && activeTab.youtubeVideoId == cap.videoId) {
            updateFabBadgeFromMediaResult(activeTab.id, activeTab.url, emittedForBadge)
          }
        }
      }
  }

  private fun isAv1Dto(fmt: MediaStreamFormatDto): Boolean {
    val codec = fmt.codec?.lowercase().orEmpty()
    if (codec.startsWith("av01") || codec.startsWith("av1")) return true
    val label = fmt.qualityLabel.lowercase()
    return label.contains("av1 ") || label.endsWith("av1")
  }

  private fun hasAv1Dto(res: MediaFetchResultDto?): Boolean {
    if (res == null) return false
    return res.adaptiveVideoStreams.any(::isAv1Dto) || res.progressiveStreams.any(::isAv1Dto)
  }

  private fun mergeMissingAv1Dto(
    primary: MediaFetchResultDto,
    fallback: MediaFetchResultDto?,
  ): MediaFetchResultDto {
    if (fallback == null || !hasAv1Dto(fallback)) return primary
    if (!primary.videoId.isNullOrEmpty() && !fallback.videoId.isNullOrEmpty() && primary.videoId != fallback.videoId) {
      return primary
    }
    if (hasAv1Dto(primary)) {
      return primary
    }
    val existingAdaptiveKeys =
      primary.adaptiveVideoStreams
        .filter(::isAv1Dto)
        .map { (it.height ?: 0) to ((it.fps ?: 0) >= 48) }
        .toHashSet()
    val existingProgKeys =
      primary.progressiveStreams
        .filter(::isAv1Dto)
        .map { (it.height ?: 0) to ((it.fps ?: 0) >= 48) }
        .toHashSet()
    val extraAdaptive =
      fallback.adaptiveVideoStreams.filter { fmt ->
        isAv1Dto(fmt) &&
          (fmt.height ?: 0) > 0 &&
          existingAdaptiveKeys.add((fmt.height ?: 0) to ((fmt.fps ?: 0) >= 48))
      }
    val extraProg =
      fallback.progressiveStreams.filter { fmt ->
        isAv1Dto(fmt) &&
          (fmt.height ?: 0) > 0 &&
          existingProgKeys.add((fmt.height ?: 0) to ((fmt.fps ?: 0) >= 48))
      }
    if (extraAdaptive.isEmpty() && extraProg.isEmpty()) return primary
    return primary.copy(
      adaptiveVideoStreams = primary.adaptiveVideoStreams + extraAdaptive,
      progressiveStreams = primary.progressiveStreams + extraProg,
    )
  }

  private fun startBrowserTabBadgeObserver(manager: BrowserTabManager) {
    tabBadgeObserverJob?.cancel()
    tabBadgeObserverJob =
      viewModelScope.launch(Dispatchers.IO) {
        manager.state
          .map { tabsState ->
            val activeTab = tabsState.activeTab ?: return@map null
            TabBadgeInput(
              tabId = activeTab.id,
              url = activeTab.url,
              isHomePage = activeTab.isHomePage,
              youtubeVideoId = activeTab.youtubeVideoId,
              detectedDownloadUrl = activeTab.detectedDownloadUrl,
              detectedDownloadFileName = activeTab.detectedDownloadFileName,
              detectedDownloadMimeType = activeTab.detectedDownloadMimeType,
              detectedDownloadContentLength = activeTab.detectedDownloadContentLength,
              detectedDownloadHeaders = activeTab.detectedDownloadHeaders,
              sniffedMediaCount = activeTab.sniffedMediaCount,
              sniffedRevision = activeTab.sniffedRevision,
            )
          }
          .distinctUntilChanged()
          .conflate()
          .collect { activeTab ->
            if (activeTab == null || activeTab.isHomePage || activeTab.url.isBlank()) {
              directFileProbeJob?.cancel()
              lastDirectProbeKey = ""
              if (activeTab != null) {
                fabBadgeByTab.remove(activeTab.tabId)
              }
              _browserFabBadgeState.value = BrowserFabBadgeUiState(tabId = activeTab?.tabId)
              return@collect
            }

          val tabId = activeTab.tabId
          val pageUrl = activeTab.url
          if (
            !pageUrl.startsWith("http://", ignoreCase = true) &&
              !pageUrl.startsWith("https://", ignoreCase = true)
          ) {
            directFileProbeJob?.cancel()
            lastDirectProbeKey = ""
            fabBadgeByTab.remove(tabId)
            _browserFabBadgeState.value = BrowserFabBadgeUiState(tabId = tabId)
            return@collect
          }
          val cachedForTab = fabBadgeByTab[tabId]
          val sameLogicalCached =
            cachedForTab != null && BrowserTabManager.isSameLogicalPage(cachedForTab.pageUrl, pageUrl)

          // Switching back to a tab that already has a valid badge for its current logical page
          if (sameLogicalCached && _browserFabBadgeState.value.tabId != tabId) {
            _browserFabBadgeState.value = cachedForTab
          } else if (!sameLogicalCached) {
            // Immediately clear stale file size/format pills upon navigating to a new page
            val cleared = BrowserFabBadgeUiState(tabId = tabId, pageUrl = pageUrl)
            fabBadgeByTab[tabId] = cleared
            _browserFabBadgeState.value = cleared
          }

          // YouTube pages are populated exclusively by onBrowserYouTubeUrlChanged -> Rust yt-dlp
          if (activeTab.youtubeVideoId != null) {
            directFileProbeJob?.cancel()
            lastDirectProbeKey = ""
            val ytState = _browserYouTubeState.value
            if (ytState.videoId == activeTab.youtubeVideoId && ytState.mediaResult != null) {
              updateFabBadgeFromMediaResult(tabId, pageUrl, ytState.mediaResult)
            }
            return@collect
          }

          val latestSniffed =
            if (activeTab.detectedDownloadUrl.isNullOrBlank() && activeTab.sniffedMediaCount > 0) {
              manager.getSniffedEntries(tabId).lastOrNull()
            } else {
              null
            }
          val candidateUrl =
            activeTab.detectedDownloadUrl?.takeIf { it.isNotBlank() }
              ?: latestSniffed?.url?.takeIf { it.isNotBlank() }
              ?: pageUrl
          if (
            !candidateUrl.startsWith("http://", ignoreCase = true) &&
              !candidateUrl.startsWith("https://", ignoreCase = true)
          ) {
            return@collect
          }
          val candidateFileName = activeTab.detectedDownloadFileName.orEmpty()
          val candidateMime =
            activeTab.detectedDownloadMimeType?.takeIf { it.isNotBlank() }
              ?: latestSniffed?.mimeType.orEmpty()
          val candidateLen = activeTab.detectedDownloadContentLength
          val probeKey =
            "$tabId|$pageUrl|$candidateUrl|$candidateFileName|$candidateMime|$candidateLen|${activeTab.sniffedRevision}"
          if (probeKey == lastDirectProbeKey) return@collect
          lastDirectProbeKey = probeKey

          val candidateHeaders =
            if (activeTab.detectedDownloadHeaders.isNotEmpty()) {
              activeTab.detectedDownloadHeaders
            } else {
              val (tabReferer, tabUa) = manager.getActiveTabContext()
              val baseReferer = latestSniffed?.referer?.takeIf { it.isNotBlank() }
                ?: tabReferer.takeIf { it.isNotBlank() }
                ?: pageUrl.takeIf { it.isNotBlank() }
              val baseUa = latestSniffed?.userAgent?.takeIf { it.isNotBlank() }
                ?: tabUa.takeIf { it.isNotBlank() }
              val baseCookie = latestSniffed?.cookie?.takeIf { it.isNotBlank() }
                ?: manager.getCookiesForUrl(candidateUrl).takeIf { it.isNotBlank() }
              BrowserTabManager.sanitizeMediaRequestHeaders(
                buildMap {
                  baseReferer?.let { put("Referer", it) }
                  (latestSniffed?.origin?.takeIf { it.isNotBlank() }
                    ?: BrowserTabManager.extractOrigin(baseReferer))?.let { put("Origin", it) }
                  baseCookie?.let { put("Cookie", it) }
                  baseUa?.let { put("User-Agent", it) }
                }
              )
            }
          val hasExplicitDownloadHit =
            !activeTab.detectedDownloadUrl.isNullOrBlank() || latestSniffed != null

          directFileProbeJob?.cancel()
          directFileProbeJob =
            viewModelScope.launch(Dispatchers.IO) {
              startEngineAfterFirstFrame()
              (getApplication<Application>() as? OneForAllApp)?.awaitNativeCoreReady()

              val classified =
                NativeRustBridge.safeClassifyFileBadge(
                  filename = candidateFileName,
                  url = candidateUrl,
                  mimeType = candidateMime,
                )
              if (!classified.isDownloadable && !hasExplicitDownloadHit) {
                return@launch
              }

              val initialExt =
                Formatters.normalizeDotExtension(classified.extension)
                  ?: Formatters.normalizeDotExtension(
                    Formatters.splitFilenameAndExtension(candidateFileName).second
                  )
              val initialSize =
                if (candidateLen > 0L) Formatters.formatMegabytesOrGigabytes(candidateLen) else null
              val existingThumb =
                fabBadgeByTab[tabId]?.takeIf {
                  BrowserTabManager.isSameLogicalPage(it.pageUrl, pageUrl)
                }?.thumbnailUrl
              publishTabFabBadge(
                BrowserFabBadgeUiState(
                  tabId = tabId,
                  pageUrl = pageUrl,
                  detectedFileSizeText = initialSize,
                  detectedFileExtension = initialExt,
                  detectedTotalBytes = candidateLen,
                  directDownloadHeaders = candidateHeaders,
                  isProbingDirectFile = true,
                  thumbnailUrl = existingThumb,
                )
              )

              val probed = NativeRustBridge.safeProbeDownloadUrl(candidateUrl, candidateHeaders)
              val liveTab = manager.state.value.activeTab
              if (liveTab == null || liveTab.id != tabId || !BrowserTabManager.isSameLogicalPage(liveTab.url, pageUrl)) {
                return@launch
              }

              val resolvedExt =
                Formatters.normalizeDotExtension(probed.extension)
                  ?: Formatters.normalizeDotExtension(
                    Formatters.splitFilenameAndExtension(probed.filename).second
                  )
                  ?: initialExt
              val resolvedBytes =
                when {
                  probed.ok && probed.totalBytes > 0L -> probed.totalBytes
                  candidateLen > 0L -> candidateLen
                  else -> 0L
                }
              val resolvedSize =
                if (resolvedBytes > 0L) Formatters.formatMegabytesOrGigabytes(resolvedBytes) else null

              val latestThumb =
                fabBadgeByTab[tabId]?.takeIf {
                  BrowserTabManager.isSameLogicalPage(it.pageUrl, pageUrl)
                }?.thumbnailUrl ?: existingThumb
              publishTabFabBadge(
                BrowserFabBadgeUiState(
                  tabId = tabId,
                  pageUrl = pageUrl,
                  detectedFileSizeText = resolvedSize,
                  detectedFileExtension = resolvedExt,
                  detectedTotalBytes = resolvedBytes,
                  directProbeResult = probed.takeIf { it.ok },
                  directDownloadHeaders = candidateHeaders,
                  isProbingDirectFile = false,
                  thumbnailUrl = latestThumb,
                )
              )
            }
        }
      }
  }

  private fun publishTabFabBadge(badge: BrowserFabBadgeUiState) {
    val tabId = badge.tabId
    if (tabId != null) {
      fabBadgeByTab[tabId] = badge
    }
    val activeTabId = browserTabManager?.state?.value?.activeTab?.id
    if (tabId == null || activeTabId == null || activeTabId == tabId) {
      _browserFabBadgeState.value = badge
    }
  }

  fun updateFabBadgeFromMediaResult(
    tabId: String?,
    pageUrl: String,
    result: MediaFetchResultDto?,
  ) {
    val resolvedTabId = tabId ?: browserTabManager?.state?.value?.activeTab?.id
    if (result == null) {
      publishTabFabBadge(BrowserFabBadgeUiState(tabId = resolvedTabId, pageUrl = pageUrl))
      return
    }
    val videoFormats = result.adaptiveVideoStreams + result.progressiveStreams
    val topFormat =
      videoFormats
        .filter { (it.height ?: 0) == 1080 }
        .maxWithOrNull(
          compareBy<MediaStreamFormatDto> { it.fps ?: 0 }
            .thenBy { it.bitrateBps }
        )
        ?: videoFormats.maxWithOrNull(
          compareBy<MediaStreamFormatDto> { it.height ?: 0 }
            .thenBy { it.fps ?: 0 }
            .thenBy { it.bitrateBps }
        )
        ?: result.adaptiveAudioStreams.maxByOrNull { it.bitrateBps }

    val resolvedExt =
      Formatters.normalizeDotExtension(result.extension)
        ?: topFormat?.let(Formatters::resolveFormatDotExtension)
    val resolvedBytes =
      when {
        result.totalBytes > 0L -> result.totalBytes
        topFormat != null -> resolveFormatTotalBytes(topFormat)
        else -> 0L
      }
    val sizeText =
      when {
        resolvedBytes > 0L -> Formatters.formatMegabytesOrGigabytes(resolvedBytes)
        topFormat != null && topFormat.sizeMb > 0.0 ->
          String.format(Locale.US, "%.2f MB", topFormat.sizeMb)
        else -> null
      }

    val existingThumb =
      resolvedTabId?.let { id ->
        fabBadgeByTab[id]?.takeIf {
          BrowserTabManager.isSameLogicalPage(it.pageUrl, pageUrl)
        }?.thumbnailUrl
      }
    val ytThumb =
      BrowserTabManager.extractYouTubeVideoId(pageUrl)?.takeIf { it.isNotBlank() }?.let { vid ->
        "https://i.ytimg.com/vi/$vid/mqdefault.jpg"
      }
    publishTabFabBadge(
      BrowserFabBadgeUiState(
        tabId = resolvedTabId,
        pageUrl = pageUrl,
        detectedFileSizeText = sizeText,
        detectedFileExtension = resolvedExt,
        detectedTotalBytes = resolvedBytes,
        thumbnailUrl = ytThumb ?: existingThumb,
      )
    )
  }

  /**
   * Updates the active tab's Download FAB format card and size card immediately when the user
   * selects a different quality row inside [MediaFetcherBottomSheet].
   */
  fun onBrowserMediaFormatSelected(
    tabId: String?,
    pageUrl: String,
    format: MediaStreamFormatDto,
  ) {
    val resolvedTabId = tabId ?: browserTabManager?.state?.value?.activeTab?.id
    val resolvedExt = Formatters.resolveFormatDotExtension(format)
    val resolvedBytes = resolveFormatTotalBytes(format)
    val sizeText =
      when {
        resolvedBytes > 0L -> Formatters.formatMegabytesOrGigabytes(resolvedBytes)
        format.sizeMb > 0.0 -> String.format(Locale.US, "%.2f MB", format.sizeMb)
        else -> null
      }
    val existingThumb =
      resolvedTabId?.let { id ->
        fabBadgeByTab[id]?.takeIf {
          BrowserTabManager.isSameLogicalPage(it.pageUrl, pageUrl)
        }?.thumbnailUrl
      }
    val ytThumb =
      BrowserTabManager.extractYouTubeVideoId(pageUrl)?.takeIf { it.isNotBlank() }?.let { vid ->
        "https://i.ytimg.com/vi/$vid/mqdefault.jpg"
      }
    publishTabFabBadge(
      BrowserFabBadgeUiState(
        tabId = resolvedTabId,
        pageUrl = pageUrl,
        detectedFileSizeText = sizeText,
        detectedFileExtension = resolvedExt,
        detectedTotalBytes = resolvedBytes,
        thumbnailUrl = ytThumb ?: existingThumb,
      )
    )
  }

  private fun resolveFormatTotalBytes(format: MediaStreamFormatDto): Long =
    when {
      format.totalBytes > 0L -> format.totalBytes
      format.contentLengthBytes > 0L && format.pairedAudioBytes > 0L ->
        format.contentLengthBytes + format.pairedAudioBytes
      format.contentLengthBytes > 0L -> format.contentLengthBytes
      else -> 0L
    }

  /**
   * Automatically triggers Rust -> `YtDlpEngineBridge` (`yt-dlp --dump-single-json --js-runtimes quickjs`)
   * whenever the Browser navigates to a new YouTube video, cancelling any stale fetch immediately.
   * Rust caches the parsed formats for 10 minutes so tapping Download opens the sheet instantaneously
   * with ZERO re-fetch.
   */
  fun onBrowserYouTubeUrlChanged(
    youtubeUrl: String?,
    videoId: String?,
    forceRefresh: Boolean = false,
  ) {
    val cleanUrl = youtubeUrl?.trim().orEmpty()
    val cleanVid = videoId?.trim().orEmpty()
    if (cleanUrl.isEmpty() || cleanVid.isEmpty()) {
      ytFetchJob?.cancel()
      ytFetchJob = null
      viewModelScope.launch(Dispatchers.IO) { YtDlpEngineBridge.cancelActiveFetch() }
      _browserYouTubeState.value = BrowserYouTubeUiState()
      return
    }

    val cur = _browserYouTubeState.value
    val hasFinalResolved =
      cur.videoId == cleanVid &&
        (cur.mediaResult?.extractor == "yt-dlp" || cur.mediaResult?.extractor == "youtube-innertube") &&
        cur.detectedQualityCount > 0
    if (!forceRefresh && hasFinalResolved) {
      return
    }
    if (!forceRefresh && cur.videoId == cleanVid && ytFetchJob?.isActive == true) {
      return
    }

    val preservedPreview =
      if (!forceRefresh) {
        cur.takeIf { it.videoId == cleanVid && it.detectedQualityCount > 0 }?.mediaResult
          ?: browserPreviewByVideoId[cleanVid]
      } else {
        browserPreviewByVideoId.remove(cleanVid)
        null
      }
    ytFetchJob?.cancel()
    _browserYouTubeState.value =
      BrowserYouTubeUiState(
        videoId = cleanVid,
        url = cleanUrl,
        isDetecting = preservedPreview == null,
        mediaResult = preservedPreview,
        errorMessage = null,
      )
    if (preservedPreview != null) {
      val activeTab = browserTabManager?.state?.value?.activeTab
      if (activeTab != null && activeTab.youtubeVideoId == cleanVid) {
        updateFabBadgeFromMediaResult(activeTab.id, activeTab.url, preservedPreview)
      }
    }

    ytFetchJob =
      viewModelScope.launch(Dispatchers.IO) {
        try {
          if (forceRefresh) {
            YtDlpEngineBridge.cancelActiveFetch()
          } else {
            YtDlpEngineBridge.cancelActiveFetchIfDifferent(cleanVid)
          }
          startEngineAfterFirstFrame()
          (getApplication<Application>() as? OneForAllApp)?.awaitNativeCoreReady()

          // Calls Rust `nativeFetchMediaFormats` -> 10-min cache hit OR `YtDlpEngineBridge.fetchInfoJson`
          // -> Rust `parse_ytdlp_info_json` + cache
          val result =
            NativeRustBridge.safeFetchMediaFormats(
              pageUrl = cleanUrl,
              sniffedEntries = listOf(SniffedMediaInputDto(url = cleanUrl, videoId = cleanVid)),
            )

          _browserYouTubeState.update { latest ->
            if (latest.videoId == cleanVid) {
              val streamCount =
                (result?.adaptiveVideoStreams?.size ?: 0) +
                  (result?.progressiveStreams?.size ?: 0) +
                  (result?.adaptiveAudioStreams?.size ?: 0)
              val existingPreview =
                latest.mediaResult?.takeIf { it.videoId == cleanVid || it.extractor == "youtube-instant" }
                  ?: browserPreviewByVideoId[cleanVid]
              val rawResolved = if (streamCount > 0) result else existingPreview ?: result
              val resolvedMedia =
                if (rawResolved != null) {
                  val withLatest = mergeMissingAv1Dto(rawResolved, latest.mediaResult)
                  mergeMissingAv1Dto(withLatest, browserPreviewByVideoId[cleanVid])
                } else {
                  null
                }
              val resolvedCount =
                (resolvedMedia?.adaptiveVideoStreams?.size ?: 0) +
                  (resolvedMedia?.progressiveStreams?.size ?: 0) +
                  (resolvedMedia?.adaptiveAudioStreams?.size ?: 0)
              val resolvedError =
                if (streamCount == 0 && resolvedCount == 0) {
                  result?.error?.trim()?.takeIf { it.isNotEmpty() }
                    ?: "Could not fetch YouTube qualities. Tap Retry to try again."
                } else {
                  null
                }
              val activeTab = browserTabManager?.state?.value?.activeTab
              if (activeTab != null && activeTab.youtubeVideoId == cleanVid && resolvedCount > 0) {
                updateFabBadgeFromMediaResult(activeTab.id, activeTab.url, resolvedMedia)
              }
              BrowserYouTubeUiState(
                videoId = cleanVid,
                url = cleanUrl,
                isDetecting = false,
                mediaResult = resolvedMedia,
                errorMessage = resolvedError,
              )
            } else {
              latest
            }
          }
        } catch (ce: CancellationException) {
          throw ce
        } catch (t: Throwable) {
          Log.w(TAG, "YouTube metadata fetch exception for $cleanVid: ${t.message}")
          val liveState = _browserYouTubeState.value
          if (liveState.videoId == cleanVid) {
            val existingPreview =
              liveState.mediaResult?.takeIf { it.extractor == "youtube-instant" }
            _browserYouTubeState.value =
              BrowserYouTubeUiState(
                videoId = cleanVid,
                url = cleanUrl,
                isDetecting = false,
                mediaResult = existingPreview,
                errorMessage =
                  if (existingPreview == null) {
                    t.message?.take(180)?.takeIf { it.isNotBlank() }
                      ?: "YouTube extraction interrupted. Tap Retry."
                  } else {
                    null
                  },
              )
          }
        }
      }
  }

  /**
   * Non-blocking lifecycle hook called when [MainActivity] pauses.
   * Performs zero synchronous JNI, zero `pauseTimers()`, and zero `CookieManager.flush()` on the
   * main thread.
   */
  fun onActivityPaused() {
    val manager = browserTabManager ?: return
    if (manager.state.value.initialized) {
      manager.pauseAll()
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
    runCatching {
      clipboardManagerRef?.removePrimaryClipChangedListener(primaryClipChangedListener)
    }
    clipboardManagerRef = null
    clipboardRefreshJob?.cancel()
    observedStatsJob?.cancel()
    ytObserverJob?.cancel()
    ytPlayerCaptureJob?.cancel()
    tabBadgeObserverJob?.cancel()
    directFileProbeJob?.cancel()
    ytFetchJob?.cancel()
    urlProbeJob?.cancel()
    fabBadgeByTab.clear()
    browserPreviewByVideoId.clear()
    browserTabManager?.destroyAll()
    browserTabManager = null
    (getApplication<Application>() as? OneForAllApp)?.attachTabManagerForTrim(null)
    super.onCleared()
  }

  private fun publishSnapshot(next: EngineSnapshotDto, markInitialized: Boolean = true) {
    val locked = next.copy(settings = next.settings.copy(continueDownloadsScreenOff = true))
    val proxyKey =
      "${locked.torSocks5hEnabled}|${locked.settings.orbotSocksHost}|${locked.settings.orbotSocksPort}"
    if (proxyKey != lastAppliedOrbotProxyKey) {
      lastAppliedOrbotProxyKey = proxyKey
      YtDlpEngineBridge.setOrbotProxy(
        enabled = locked.torSocks5hEnabled,
        host = locked.settings.orbotSocksHost,
        socksPort = locked.settings.orbotSocksPort,
      )
    }
    val nextBrowserSlice =
      BrowserSettingsSlice(
        settings = locked.settings,
        torSocks5hEnabled = locked.torSocks5hEnabled,
        quicEnabled = locked.quicEnabled,
        adblockRulesLoaded = locked.adblockRulesLoaded,
      )
    if (_browserSettingsSlice.value != nextBrowserSlice) {
      _browserSettingsSlice.value = nextBrowserSlice
      _settingsSnapshot.value =
        EngineSnapshotDto(
          initialized = locked.initialized,
          quicEnabled = locked.quicEnabled,
          torSocks5hEnabled = locked.torSocks5hEnabled,
          adblockRulesLoaded = locked.adblockRulesLoaded,
          settings = locked.settings,
        )
      _settingsUiState.update { prev ->
        prev.copy(
          settings = locked.settings,
          quicEnabled = locked.quicEnabled,
          torSocks5hEnabled = locked.torSocks5hEnabled,
          adblockRulesLoaded = locked.adblockRulesLoaded,
        )
      }
    }
    _snapshot.value = locked
    _uiState.update { prev ->
      val nextInit = prev.isInitialized || markInitialized || locked.initialized
      if (prev.isInitialized == nextInit && prev.snapshot === locked) prev
      else prev.copy(isInitialized = nextInit, snapshot = locked)
    }
    if (locked.tasks.isNotEmpty() || _downloadsUiState.value.tasks.isNotEmpty() || markInitialized) {
      refreshDownloadsProjectionAsync()
    }
  }

  fun updateBrowserChromeSlice(next: BrowserChromeSlice) {
    if (_browserChromeState.value != next) {
      _browserChromeState.value = next
    }
  }

  fun updateBrowserFabBadgeCount(count: Int) {
    val safeCount = count.coerceAtLeast(0)
    if (_browserFabBadgeCount.value != safeCount) {
      _browserFabBadgeCount.value = safeCount
    }
  }

  fun updateMediaSheetSlice(next: MediaSheetSlice) {
    if (_mediaSheetState.value != next) {
      _mediaSheetState.value = next
    }
  }

  /**
   * Fetches the pre-sorted, pre-formatted Rust UI projection strictly off Main via
   * `nativeGetDownloadsSnapshotIfChanged(lastVersion)`. Unchanged versions return `null`
   * immediately with zero JSON parsing or allocation.
   */
  private fun refreshDownloadsProjectionAsync() {
    if (!downloadsProjectionInFlight.compareAndSet(false, true)) return
    viewModelScope.launch(Dispatchers.Default) {
      try {
        val lastVer = lastDownloadsProjectionVersion.get()
        val rawJson = NativeRustBridge.safeGetDownloadsSnapshotIfChanged(lastVer) ?: return@launch
        val parsed = parseDownloadsSliceJson(rawJson) ?: return@launch
        if (parsed.version > 0L) {
          lastDownloadsProjectionVersion.set(parsed.version)
        }
        if (_downloadsUiState.value != parsed) {
          _downloadsUiState.value = parsed
        }
      } finally {
        downloadsProjectionInFlight.set(false)
      }
    }
  }

  private fun parseDownloadsSliceJson(rawJson: String): DownloadsSlice? =
    runCatching {
      val root = JSONObject(rawJson)
      val arr = root.optJSONArray("tasks") ?: JSONArray()
      val items = ArrayList<DownloadItemUi>(arr.length())
      for (i in 0 until arr.length()) {
        val obj = arr.optJSONObject(i) ?: continue
        val id = obj.optString("id", "")
        if (id.isEmpty()) continue
        items.add(
          DownloadItemUi(
            id = id,
            name = obj.optString("name", ""),
            url = obj.optString("url", ""),
            finalPath = obj.optString("final_path", ""),
            protocol = obj.optString("protocol", "http"),
            status = obj.optString("status", "paused"),
            statusBadge = obj.optString("status_badge", "Paused"),
            isMuxing = obj.optBoolean("is_muxing", false),
            totalBytes = obj.optLong("total_bytes", 0L).coerceAtLeast(0L),
            downloadedBytes = obj.optLong("downloaded_bytes", 0L).coerceAtLeast(0L),
            speedBps = obj.optLong("speed_bps", 0L).coerceAtLeast(0L),
            etaSeconds = if (obj.isNull("eta_seconds")) null else obj.optLong("eta_seconds", 0L),
            progressFraction =
              obj.optDouble("progress_fraction", 0.0).toFloat().let {
                if (it.isFinite()) it.coerceIn(0f, 1f) else 0f
              },
            speedText = obj.optString("speed_text", "—"),
            etaText = obj.optString("eta_text", "—"),
            sizeText = obj.optString("size_text", "Calculating…"),
            activeConnections = obj.optInt("active_connections", 0).coerceAtLeast(0),
            targetConnections = obj.optInt("target_connections", 0).coerceAtLeast(0),
            createdAtEpoch = obj.optLong("created_at_epoch", 0L),
            completedAtEpoch =
              if (obj.isNull("completed_at_epoch")) null else obj.optLong("completed_at_epoch", 0L),
            errorMessage =
              if (obj.isNull("error_message")) null else obj.optString("error_message", "").ifBlank { null },
          )
        )
      }
      DownloadsSlice(
        version = root.optLong("version", 0L),
        initialized = root.optBoolean("initialized", false),
        activeCount = root.optInt("active_count", 0).coerceAtLeast(0),
        muxingCount = root.optInt("muxing_count", 0).coerceAtLeast(0),
        totalSpeedBps = root.optLong("total_speed_bps", 0L).coerceAtLeast(0L),
        totalSpeedText = root.optString("total_speed_text", "—"),
        quicEnabled = root.optBoolean("quic_enabled", true),
        torSocks5hEnabled = root.optBoolean("tor_socks5h_enabled", false),
        adblockRulesLoaded = root.optInt("adblock_rules_loaded", 0).coerceAtLeast(0),
        networkGeneration = root.optLong("network_generation", 0L),
        tasks = items,
      )
    }.getOrNull()

  private fun publishToast(message: String?) {
    _toastMessage.value = message
    _uiState.update { it.copy(toastMessage = message) }
  }

  private fun hasActiveDownloads(snapshot: EngineSnapshotDto): Boolean =
    snapshot.activeDownloads > 0 ||
      snapshot.tasks.any { it.isActive || it.isMuxing }

  private fun fetchAndPublishSnapshot(
    syncService: Boolean = false,
  ): EngineSnapshotDto {
    val version = NativeRustBridge.safeGetDownloadsVersion()
    val next = NativeRustBridge.safeGetSnapshot()
    if (version > 0L) {
      lastRenderedVersion = version
      snapshotReader.markVersionSeen(version)
    }
    publishSnapshot(next, markInitialized = true)
    if (syncService) {
      syncForegroundService(hasActiveDownloads(next))
    }
    return next
  }

  private fun refreshSnapshotImmediate(
    syncService: Boolean = false,
  ): EngineSnapshotDto {
    val currentVersion = NativeRustBridge.safeGetDownloadsVersion()
    if (currentVersion > 0L && _uiState.value.isInitialized) {
      val frame = snapshotReader.readIfChanged(currentVersion)
      if (frame != null && !frame.contendedRetry) {
        val merged = snapshotReader.tryMergeIntoSnapshot(_snapshot.value, frame)
        if (merged != null) {
          lastRenderedVersion = frame.versionSeq
          if (merged !== _snapshot.value) {
            publishSnapshot(merged, markInitialized = true)
          }
          if (syncService) {
            syncForegroundService(hasActiveDownloads(merged))
          }
          return merged
        }
      }
    }
    return fetchAndPublishSnapshot(syncService = syncService)
  }

  private fun startSnapshotLoop() {
    viewModelScope.launch(Dispatchers.Default) {
      val nativeReady =
        withContext(Dispatchers.IO) {
          (getApplication<Application>() as? OneForAllApp)?.awaitNativeCoreReady() ?: false
        }
      if (!nativeReady) {
        publishSnapshot(_snapshot.value, markInitialized = true)
      } else {
        withContext(Dispatchers.IO) {
          val initialVersion = NativeRustBridge.safeGetDownloadsVersion()
          val initialSnap = NativeRustBridge.safeGetSnapshot()
          val migratedHttpUa =
            BrowserTabManager.normalizeLegacyUaSelection(
              initialSnap.settings.activeHttpUa,
              initialSnap.settings.customUserAgents,
            )
          val migratedHttpsUa =
            BrowserTabManager.normalizeLegacyUaSelection(
              initialSnap.settings.activeHttpsUa,
              initialSnap.settings.customUserAgents,
            )
          if (
            migratedHttpUa != initialSnap.settings.activeHttpUa ||
              migratedHttpsUa != initialSnap.settings.activeHttpsUa
          ) {
            NativeRustBridge.safeSaveSettings(
              initialSnap.settings.copy(
                activeHttpUa = migratedHttpUa,
                activeHttpsUa = migratedHttpsUa,
              )
            )
          }
          if (
            (initialSnap.torSocks5hEnabled || initialSnap.settings.orbotEnabled) &&
              !NativeRustBridge.safeIsOrbotReachable()
          ) {
            Log.w(
              TAG,
              "Persisted orbotEnabled=true at startup but Orbot is unreachable; keeping switch ON without silent clearnet fallback",
            )
            publishToast("Tor/Orbot switch is ON, but Orbot is not running/reachable — start Orbot or turn OFF the Tor switch")
            fetchAndPublishSnapshot(syncService = true)
          } else {
            if (initialVersion > 0L) {
              lastRenderedVersion = initialVersion
              snapshotReader.markVersionSeen(initialVersion)
            }
            publishSnapshot(initialSnap, markInitialized = true)
            syncForegroundService(hasActiveDownloads(initialSnap))
          }
          // Pre-warm Settings metrics off Main after first snapshot settles so opening Settings
          // renders full cache/storage/engine info with zero delay on Frame 1.
          refreshSettingsMetricsAsync()
        }
      }

      while (isActive) {
        val currentVersion = NativeRustBridge.safeGetDownloadsVersion()
        val snap =
          if (
            currentVersion > 0L &&
              currentVersion == snapshotReader.lastSeenVersion &&
              _uiState.value.isInitialized
          ) {
            _snapshot.value
          } else if (currentVersion > 0L) {
            val frame = snapshotReader.readIfChanged(currentVersion)
            when {
              frame == null || frame.contendedRetry -> _snapshot.value
              !_uiState.value.isInitialized -> {
                withContext(Dispatchers.IO) {
                  fetchAndPublishSnapshot(syncService = true)
                }
              }
              else -> {
                val merged = snapshotReader.tryMergeIntoSnapshot(_snapshot.value, frame)
                if (merged == null) {
                  // Structural change (task added/removed/status/mux transition): fetch full DTO once
                  // so isMuxing, checksums, segments, and settings stay completely in sync.
                  withContext(Dispatchers.IO) {
                    fetchAndPublishSnapshot(syncService = true)
                  }
                } else if (merged !== _snapshot.value) {
                  lastRenderedVersion = frame.versionSeq
                  publishSnapshot(merged, markInitialized = true)
                  syncForegroundService(hasActiveDownloads(merged))
                  merged
                } else {
                  lastRenderedVersion = frame.versionSeq
                  merged
                }
              }
            }
          } else if (!_uiState.value.isInitialized) {
            withContext(Dispatchers.IO) {
              fetchAndPublishSnapshot(syncService = true)
            }
          } else {
            _snapshot.value
          }

        val hasActiveWork = hasActiveDownloads(snap)
        delay(if (hasActiveWork) ACTIVE_POLL_INTERVAL_MS else IDLE_POLL_INTERVAL_MS)
      }
    }
  }

  private fun syncForegroundService(hasActive: Boolean) {
    if (hasActive) {
      DownloadForegroundService.startOrSync(getApplication<Application>())
    }
  }

  fun refreshNow() {
    viewModelScope.launch(Dispatchers.IO) {
      fetchAndPublishSnapshot(syncService = true)
    }
  }

  fun showToast(message: String) {
    publishToast(message)
  }

  fun clearToastMessage() {
    publishToast(null)
  }

  fun dismissBrowserDownloadBanner(id: Long? = null) {
    if (id == null) {
      _browserDownloadBanner.value = null
    } else {
      _browserDownloadBanner.update { cur -> if (cur?.id == id) null else cur }
    }
  }

  private fun publishBrowserDownloadBanner(info: PendingBannerInfo): Long {
    val bannerId = bannerSeq.incrementAndGet()
    _browserDownloadBanner.value =
      BrowserDownloadBannerState(
        id = bannerId,
        fileName = info.fileName.trim().ifEmpty { "download" },
        detailText = info.detailText.trim(),
        isAudioOnly = info.isAudioOnly,
      )
    return bannerId
  }

  /**
   * Auto-probes pasted YouTube OR direct/Tor links via Rust's `nativeProbeDownloadUrl`.
   * Rust caches both YouTube `yt-dlp` metadata (10-min TTL) and direct HTTP/Tor probe metadata
   * (5-min TTL) so tapping Download starts immediately with ZERO second fetch.
   */
  fun probeDownloadUrl(
    url: String,
    headers: Map<String, String> = emptyMap(),
    immediate: Boolean = false,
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
        lower.startsWith("ftp://") ||
        lower.startsWith("magnet:") ||
        lower.startsWith("ed2k://")
    if (!isSupportedScheme) {
      _urlProbeState.value = UrlProbeUiState(url = trimmed, isLoading = false, result = null)
      return
    }

    _urlProbeState.value = UrlProbeUiState(url = trimmed, isLoading = true, result = null)
    urlProbeJob =
      viewModelScope.launch(Dispatchers.IO) {
        if (!immediate) {
          delay(URL_PROBE_DEBOUNCE_MS)
        }
        startEngineAfterFirstFrame()
        (getApplication<Application>() as? OneForAllApp)?.awaitNativeCoreReady()
        val effectiveHeaders = buildBrowserContextHeaders(trimmed, headers)
        val probed = NativeRustBridge.safeProbeDownloadUrl(trimmed, effectiveHeaders)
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

  /**
   * Builds non-destructive auth/context headers (`Cookie`, `Referer`, `User-Agent`) for a URL
   * without lazily initializing the WebView engine on cold start.
   */
  fun buildBrowserContextHeaders(
    targetUrl: String,
    existingHeaders: Map<String, String> = emptyMap(),
    preferActiveTabReferer: Boolean = false,
  ): Map<String, String> {
    val clean = LinkedHashMap(BrowserTabManager.sanitizeMediaRequestHeaders(existingHeaders))
    val lower = targetUrl.lowercase(Locale.US)
    val isHttp = lower.startsWith("http://") || lower.startsWith("https://")
    if (!isHttp) return clean
    val initializedManager = browserTabManager?.takeIf { it.state.value.initialized }
    if (initializedManager != null) {
      val (tabUrl, tabUa) = initializedManager.getActiveTabContext()
      if (clean.keys.none { it.equals("Cookie", ignoreCase = true) }) {
        initializedManager.getCookiesForUrl(targetUrl).takeIf { it.isNotBlank() }?.let {
          clean["Cookie"] = it
        }
      }
      if (clean.keys.none { it.equals("User-Agent", ignoreCase = true) } && tabUa.isNotBlank()) {
        clean["User-Agent"] = tabUa
      }
      if (preferActiveTabReferer &&
        clean.keys.none { it.equals("Referer", ignoreCase = true) } &&
        tabUrl.isNotBlank()
      ) {
        clean["Referer"] = tabUrl
      }
    }
    if (clean.keys.none { it.equals("Referer", ignoreCase = true) }) {
      BrowserTabManager.extractOrigin(targetUrl)?.let { clean["Referer"] = "$it/" }
    }
    return BrowserTabManager.sanitizeMediaRequestHeaders(clean)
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
    fromBrowser: Boolean = false,
    enrichBrowserHeaders: Boolean = false,
    preferActiveTabReferer: Boolean = false,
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
    val sanitizedHeaders = BrowserTabManager.sanitizeMediaRequestHeaders(customHeaders)
    val request =
      EnqueueDownloadRequestDto(
        url = trimmed,
        fileName = cleanName,
        originalExt = resolvedOriginalExt,
        protocol = protocol,
        mimeType = mimeType?.trim()?.takeIf { it.isNotEmpty() },
        maxConnections = maxConnections,
        customHeaders = sanitizedHeaders,
        expectedChecksum = cleanChecksum,
        expectedChecksumAlgo = if (cleanChecksum != null) "auto" else "none",
        knownTotalBytes = knownTotalBytes?.takeIf { it > 0L },
        knownSupportsRange = knownSupportsRange,
        etag = etag?.trim()?.takeIf { it.isNotEmpty() },
        lastModified = lastModified?.trim()?.takeIf { it.isNotEmpty() },
      )
    val display = cleanName ?: trimmed.substringAfterLast('/').substringBefore('?').takeIf { it.isNotBlank() } ?: trimmed.take(48)
    val bannerInfo =
      if (fromBrowser) {
        val extLabel = resolvedOriginalExt?.uppercase(Locale.US).orEmpty()
        val sizeLabel =
          knownTotalBytes?.takeIf { it > 0L }?.let(Formatters::formatMegabytesOrGigabytes).orEmpty()
        val detail =
          listOf(extLabel, sizeLabel).filter { it.isNotEmpty() }.joinToString(" · ")
        val isAudioExt =
          resolvedOriginalExt?.lowercase(Locale.US) in
            setOf("m4a", "mp3", "opus", "ogg", "flac", "wav", "aac")
        PendingBannerInfo(
          fileName = display,
          detailText = detail,
          isAudioOnly = isAudioExt,
        )
      } else {
        null
      }
    dispatchEnqueue(
      request = request,
      displayName = display,
      browserBanner = bannerInfo,
      enrichBrowserHeaders = enrichBrowserHeaders,
      preferActiveTabReferer = preferActiveTabReferer,
    )
  }

  /**
   * Loads the immutable snapshot of non-YouTube universal assets captured by Rust for [tabId]
   * using the conditional O(1) `BROWSER_ASSETS_STATE_VERSION` gate. Unchanged polls return
   * `null` from Rust with zero allocation and zero JSON parsing.
   */
  fun refreshUniversalBrowserAssets(tabId: String) {
    if (tabId.isBlank()) return
    viewModelScope.launch(Dispatchers.IO) {
      val lastVer = lastBrowserAssetsVersionByTab[tabId] ?: 0L
      val rawJson =
        NativeRustBridge.safeGetTabAssetsSnapshotIfChanged(
          tabId = tabId,
          category = "all",
          includeBlocked = false,
          lastVersion = lastVer,
        ) ?: return@launch
      val parsedPair =
        runCatching {
          val root = JSONObject(rawJson)
          val nextVer = root.optLong("version", 0L)
          val rootFabThumb = root.optString("fab_thumbnail_url", "").trim().takeIf { it.isNotEmpty() }
          val arr = root.optJSONArray("assets") ?: JSONArray()
          val list = ArrayList<BrowserAssetItemUi>(arr.length())
          for (i in 0 until arr.length()) {
            val obj = arr.optJSONObject(i) ?: continue
            val id = obj.optString("id", "").trim()
            val url = obj.optString("url", "").trim()
            if (id.isEmpty() || url.isEmpty()) continue
            val kind = obj.optString("kind", "other")
            val filename = obj.optString("filename", "")
            val mimeType = obj.optString("mime_type", "")
            val cat =
              when (obj.optString("category", "").lowercase(Locale.US)) {
                "videos" -> com.oneforall.oneforall.ui.browser.BrowserAssetCategory.VIDEOS
                "streams" -> com.oneforall.oneforall.ui.browser.BrowserAssetCategory.STREAMS
                "images" -> com.oneforall.oneforall.ui.browser.BrowserAssetCategory.IMAGES
                "docs" -> com.oneforall.oneforall.ui.browser.BrowserAssetCategory.DOCS
                "archives" -> com.oneforall.oneforall.ui.browser.BrowserAssetCategory.ARCHIVES
                "audio" -> com.oneforall.oneforall.ui.browser.BrowserAssetCategory.AUDIO
                else -> classifyBrowserAssetCategory(kind, filename, url, mimeType)
              }
            val thumb =
              obj.optString("thumbnail_url", "").trim().takeIf { it.isNotEmpty() }
                ?: obj.optString("poster_url", "").trim().takeIf { it.isNotEmpty() }
                ?: if (cat == com.oneforall.oneforall.ui.browser.BrowserAssetCategory.IMAGES) url else null
            list.add(
              BrowserAssetItemUi(
                id = id,
                url = url,
                canonicalUrl = obj.optString("canonical_url", url),
                kind = kind,
                mimeType = mimeType,
                filename = filename,
                sizeBytes = obj.optLong("size_bytes", 0L).coerceAtLeast(0L),
                pageUrl = obj.optString("page_url", ""),
                source = obj.optString("source", "network"),
                confirmedPlayable = obj.optBoolean("confirmed_playable", false),
                headerCount = obj.optInt("header_count", 0).coerceAtLeast(0),
                category = cat,
                thumbnailUrl = thumb,
              )
            )
          }
          Triple(nextVer, rootFabThumb, list)
        }.getOrNull() ?: return@launch
      val (nextVer, rootFabThumb, parsed) = parsedPair
      if (nextVer > 0L) {
        lastBrowserAssetsVersionByTab[tabId] = nextVer
      }
      _universalBrowserAssets.update { prev ->
        if (prev[tabId] == parsed) prev else prev + (tabId to parsed)
      }
      val fabThumb =
        rootFabThumb
          ?: NativeRustBridge.safeGetTabFabSummary(tabId)?.let { raw ->
            runCatching {
              JSONObject(raw).optString("thumbnail_url", "").trim().takeIf { it.isNotEmpty() }
            }.getOrNull()
          }
          ?: parsed.firstNotNullOfOrNull { it.thumbnailUrl }
      if (!fabThumb.isNullOrBlank()) {
        val current = fabBadgeByTab[tabId]
        val liveUrl = browserTabManager?.state?.value?.tabs?.firstOrNull { it.id == tabId }?.url.orEmpty()
        val updated =
          if (current != null && (liveUrl.isEmpty() || BrowserTabManager.isSameLogicalPage(current.pageUrl, liveUrl))) {
            if (current.thumbnailUrl == fabThumb) current else current.copy(thumbnailUrl = fabThumb)
          } else {
            BrowserFabBadgeUiState(tabId = tabId, pageUrl = liveUrl, thumbnailUrl = fabThumb)
          }
        if (updated != current) {
          publishTabFabBadge(updated)
        }
      }
    }
  }

  /**
   * Enqueues one or more non-YouTube universal assets through Rust's batch pipeline so every
   * download hydrates full WebView headers, per-URL cookies, and strict Tor/Orbot routing.
   */
  fun enqueueBatchBrowserDownloads(tabId: String, assetIds: List<String>) {
    val cleanIds = assetIds.map { it.trim() }.filter { it.isNotEmpty() }.distinct()
    if (tabId.isBlank() || cleanIds.isEmpty()) return
    viewModelScope.launch(Dispatchers.IO) {
      val currentSnap = _snapshot.value
      val forceTor = currentSnap.torSocks5hEnabled || currentSnap.settings.orbotEnabled
      val payload =
        JSONObject()
          .put("assetIds", JSONArray(cleanIds))
          .put("maxConnections", currentSnap.settings.defaultConnections.coerceIn(1, 32))
          .toString()
      val responseJson = NativeRustBridge.safeEnqueueBatchDownloadsJson(tabId, payload, forceTor)
      val (enqueued, firstError) =
        runCatching {
          val obj = JSONObject(responseJson)
          val count = obj.optInt("enqueued", 0)
          val errs = obj.optJSONArray("errors")
          val firstErr =
            if (errs != null && errs.length() > 0) errs.optString(0, "").takeIf { it.isNotBlank() }
            else null
          count to firstErr
        }.getOrDefault(0 to "Batch enqueue failed")
      if (enqueued > 0) {
        DownloadForegroundService.startOrSync(getApplication<Application>())
        publishToast(
          if (enqueued == 1) "Started 1 download" else "Started $enqueued downloads"
        )
      } else if (!firstError.isNullOrBlank()) {
        publishToast(firstError)
      }
      fetchAndPublishSnapshot(syncService = enqueued > 0)
    }
  }

  /**
   * Enqueues a media stream selected from [MediaFetcherBottomSheet] or [AddDownloadBottomSheet],
   * forwarding `format.protocol`, `pairedAudioUrl`, `videoFormatId`, `audioFormatId`, `webpageUrl`,
   * `httpHeadersJson`, `suggestedFilename`, and `originalExt` verbatim to Rust.
   */
  fun enqueueMediaDownload(
    format: MediaStreamFormatDto,
    suggestedFilename: String,
    maxConnections: Int? = null,
    videoId: String? = null,
    originalExt: String? = null,
    fromBrowser: Boolean = false,
    extraHeaders: Map<String, String> = emptyMap(),
    enrichBrowserHeaders: Boolean = false,
    preferActiveTabReferer: Boolean = false,
  ) {
    val trimmedUrl = format.url.trim().ifEmpty { format.videoUrl?.trim().orEmpty() }
    val cleanVideoId = videoId?.trim()?.takeIf { it.isNotEmpty() }
    val effectiveUrl =
      trimmedUrl.ifEmpty {
        val vid = cleanVideoId ?: BrowserTabManager.extractYouTubeVideoId(format.webpageUrl.orEmpty())
        val fid =
          format.videoFormatId?.trim()?.takeIf { it.isNotEmpty() }
            ?: format.audioFormatId?.trim()?.takeIf { it.isNotEmpty() }
            ?: "best"
        if (!vid.isNullOrBlank()) "ytdlp://resolve/$vid/$fid" else ""
      }
    if (effectiveUrl.isEmpty()) return

    val resolvedProtocol =
      format.protocol.trim().ifEmpty {
        if (format.isHls) "hls" else "http"
      }
    val pairedAudio =
      format.pairedAudioUrl?.trim()?.takeIf { it.isNotEmpty() }
        ?: format.audioUrl?.trim()?.takeIf { it.isNotEmpty() }
    val cleanFileName = suggestedFilename.trim().takeIf { it.isNotEmpty() }
    val resolvedOriginalExt =
      originalExt?.trim()?.trimStart('.')?.takeIf { it.isNotEmpty() }
        ?: cleanFileName?.let { Formatters.splitFilenameAndExtension(it).second.trimStart('.').takeIf(String::isNotEmpty) }
        ?: format.containerExt.trim().trimStart('.').lowercase(Locale.US).takeIf { it.isNotEmpty() }
        ?: format.container.trim().lowercase(Locale.US).takeIf { it.isNotEmpty() && it != "m3u8" && it != "m3u" }
        ?: if (format.hasVideo) "mp4" else "m4a"

    val isYouTubeMedia =
      cleanVideoId != null ||
        format.needsYtdlpUrlResolve ||
        effectiveUrl.startsWith("ytdlp://resolve/", ignoreCase = true) ||
        format.webpageUrl?.contains("youtube.com", ignoreCase = true) == true ||
        format.webpageUrl?.contains("youtu.be", ignoreCase = true) == true ||
        effectiveUrl.contains("googlevideo.com", ignoreCase = true)
    val resolvedConnections =
      when {
        maxConnections != null && maxConnections > 0 -> maxConnections.coerceIn(1, 32)
        isYouTubeMedia -> 16
        else -> _snapshot.value.settings.defaultConnections.takeIf { it > 0 }?.coerceIn(1, 32) ?: 16
      }

    val sanitizedExtra = BrowserTabManager.sanitizeMediaRequestHeaders(extraHeaders)
    val mergedRequired =
      LinkedHashMap<String, String>(format.requiredHeaders.size + sanitizedExtra.size).apply {
        putAll(format.requiredHeaders)
        val existingLower = keys.mapTo(HashSet()) { it.lowercase(Locale.US) }
        for ((k, v) in sanitizedExtra) {
          if (k.lowercase(Locale.US) !in existingLower) {
            put(k, v)
          }
        }
      }

    val request =
      EnqueueDownloadRequestDto(
        url = effectiveUrl,
        audioUrl = pairedAudio,
        pairedAudioUrl = pairedAudio,
        fileName = cleanFileName,
        originalExt = resolvedOriginalExt,
        protocol = resolvedProtocol,
        mimeType = format.mimeType.trim().takeIf { it.isNotEmpty() },
        videoId = cleanVideoId,
        maxConnections = resolvedConnections,
        customHeaders = sanitizedExtra,
        requiredHeaders = mergedRequired,
        knownTotalBytes = format.contentLengthBytes.takeIf { it > 0L } ?: format.totalBytes.takeIf { it > 0L },
        knownSupportsRange =
          if (
            format.isHls ||
              resolvedProtocol.equals("hls", ignoreCase = true) ||
              resolvedProtocol.contains("m3u8", ignoreCase = true)
          ) {
            null
          } else {
            true
          },
        ytVideoFormatId = format.videoFormatId?.trim()?.takeIf { it.isNotEmpty() },
        ytAudioFormatId = format.audioFormatId?.trim()?.takeIf { it.isNotEmpty() },
        ytWebpageUrl = format.webpageUrl?.trim()?.takeIf { it.isNotEmpty() },
        httpHeadersJson = format.httpHeadersJson.trim().takeIf { it.isNotEmpty() && it != "{}" },
      )
    val display = cleanFileName ?: effectiveUrl.take(48)
    val bannerInfo =
      if (fromBrowser) {
        val isAudioOnly = !format.hasVideo && format.hasAudio
        val totalBytes = resolveFormatTotalBytes(format)
        val sizeLabel =
          when {
            totalBytes > 0L -> Formatters.formatMegabytesOrGigabytes(totalBytes)
            format.sizeMb > 0.0 -> String.format(Locale.US, "%.1f MB", format.sizeMb)
            else -> ""
          }
        val qualityLabel =
          format.qualityLabel.trim().ifEmpty {
            when {
              isAudioOnly && format.bitrateBps > 0L -> "${format.bitrateBps / 1000L} kbps"
              else -> resolvedOriginalExt.uppercase(Locale.US)
            }
          }
        PendingBannerInfo(
          fileName = display,
          detailText = listOf(qualityLabel, sizeLabel).filter { it.isNotEmpty() }.joinToString(" · "),
          isAudioOnly = isAudioOnly,
        )
      } else {
        null
      }
    dispatchEnqueue(
      request = request,
      displayName = display,
      browserBanner = bannerInfo,
      enrichBrowserHeaders = enrichBrowserHeaders,
      preferActiveTabReferer = preferActiveTabReferer,
    )
  }

  private fun dispatchEnqueue(
    request: EnqueueDownloadRequestDto,
    displayName: String,
    browserBanner: PendingBannerInfo? = null,
    enrichBrowserHeaders: Boolean = false,
    preferActiveTabReferer: Boolean = false,
  ) {
    val optimisticBannerId =
      if (browserBanner != null) publishBrowserDownloadBanner(browserBanner) else null
    viewModelScope.launch(Dispatchers.IO) {
      startEngineAfterFirstFrame()
      (getApplication<Application>() as? OneForAllApp)?.awaitNativeCoreReady()
      val finalRequest =
        if (enrichBrowserHeaders) {
          val headerTarget =
            request.url.takeIf { it.startsWith("http://", true) || it.startsWith("https://", true) }
              ?: request.ytWebpageUrl.orEmpty()
          if (headerTarget.isNotBlank()) {
            val baseHeaders =
              if (request.requiredHeaders.isNotEmpty()) request.requiredHeaders else request.customHeaders
            val enriched =
              buildBrowserContextHeaders(
                targetUrl = headerTarget,
                existingHeaders = baseHeaders,
                preferActiveTabReferer = preferActiveTabReferer,
              )
            if (request.requiredHeaders.isNotEmpty()) {
              request.copy(customHeaders = enriched, requiredHeaders = enriched)
            } else {
              request.copy(customHeaders = enriched)
            }
          } else {
            request
          }
        } else {
          request
        }
      val activeIdsBefore =
        _snapshot.value.tasks
          .asSequence()
          .filter { it.isActive }
          .map { it.id }
          .toHashSet()
      val response = NativeRustBridge.safeEnqueueDownload(finalRequest)
      if (response.ok) {
        val wasDeduplicated = response.taskId != null && response.taskId in activeIdsBefore
        if (wasDeduplicated) {
          if (optimisticBannerId != null) {
            dismissBrowserDownloadBanner(optimisticBannerId)
          }
        } else if (browserBanner == null) {
          publishToast("Download started: $displayName")
        }
        DownloadForegroundService.ensureRunning(getApplication<Application>())
      } else {
        if (optimisticBannerId != null) {
          dismissBrowserDownloadBanner(optimisticBannerId)
        }
        val errMsg = response.error?.takeIf { it.isNotBlank() } ?: "Unable to start download"
        Log.e(
          TAG,
          "nativeEnqueueDownload rejected (protocol=${request.protocol}, url=${request.url}): $errMsg",
        )
        publishToast(errMsg)
      }
      refreshSnapshotImmediate(syncService = response.ok)
    }
  }

  fun pauseOrResume(taskId: String) {
    val task = _snapshot.value.tasks.firstOrNull { it.id == taskId }
    viewModelScope.launch(Dispatchers.IO) {
      if (task != null && task.isFailed) {
        retryFailedTaskInternal(task)
      } else {
        NativeRustBridge.safePauseResume(taskId)
        DownloadForegroundService.ensureRunning(getApplication<Application>())
      }
      fetchAndPublishSnapshot(syncService = true)
    }
  }

  private suspend fun retryFailedTaskInternal(task: DownloadTaskDto) {
    val isOnion = BrowserTabManager.isOnionUrlHost(task.url)
    if (isOnion) {
      val currentSnap = _snapshot.value
      val torOn = currentSnap.torSocks5hEnabled || currentSnap.settings.orbotEnabled
      if (!torOn) {
        publishToast("Tor/Orbot switch is OFF — turn ON the top Tor/Orbot switch to access .onion links")
        return
      }
      if (!NativeRustBridge.safeIsOrbotReachable()) {
        publishToast("Tor/Orbot switch is ON, but Orbot is not running/reachable — start Orbot or turn OFF the Tor switch")
        return
      }
    }

    if (shouldRestartFromZeroOnRetry(task.errorMessage)) {
      val cleanHeaders = BrowserTabManager.sanitizeMediaRequestHeaders(task.customHeaders)
      val cleanExt =
        task.name
          .takeIf { it.isNotBlank() }
          ?.let { Formatters.splitFilenameAndExtension(it).second.trimStart('.').takeIf(String::isNotEmpty) }
      val freshReq =
        EnqueueDownloadRequestDto(
          url = task.url.trim(),
          fileName = task.name.trim().takeIf { it.isNotEmpty() },
          originalExt = cleanExt,
          protocol = task.protocol.ifBlank { "http" },
          maxConnections = task.maxConnections.takeIf { it > 0 },
          customHeaders = cleanHeaders,
          expectedChecksum = task.expectedChecksum?.trim()?.takeIf { it.isNotEmpty() },
          expectedChecksumAlgo = task.expectedChecksumAlgo.ifBlank { "none" },
        )
      NativeRustBridge.safeDeleteTasks(listOf(task.id), deleteFiles = true)
      val response = NativeRustBridge.safeEnqueueDownload(freshReq)
      if (response.ok) {
        DownloadForegroundService.ensureRunning(getApplication<Application>())
      } else {
        publishToast(response.error?.takeIf { it.isNotBlank() } ?: "Unable to restart download")
      }
    } else {
      NativeRustBridge.safePauseResume(task.id)
      DownloadForegroundService.ensureRunning(getApplication<Application>())
    }
  }

  fun pauseOrResumeTasks(taskIds: Collection<String>) {
    if (taskIds.isEmpty()) return
    viewModelScope.launch(Dispatchers.IO) {
      val tasksById = _snapshot.value.tasks.associateBy { it.id }
      var touchedPauseResume = false
      taskIds.forEach { id ->
        val task = tasksById[id]
        if (task != null && task.isFailed) {
          retryFailedTaskInternal(task)
        } else {
          NativeRustBridge.safePauseResume(id)
          touchedPauseResume = true
        }
      }
      if (touchedPauseResume) {
        DownloadForegroundService.ensureRunning(getApplication<Application>())
      }
      fetchAndPublishSnapshot(syncService = true)
    }
  }

  fun deleteTasks(taskIds: Collection<String>, deleteFiles: Boolean) {
    if (taskIds.isEmpty()) return
    viewModelScope.launch(Dispatchers.IO) {
      taskIds.forEach { id ->
        YtDlpEngineBridge.cancelProcess("dl_$id")
        NativeRustBridge.cancelConscryptDownload(id)
      }
      NativeRustBridge.safeDeleteTasks(taskIds.toList(), deleteFiles)
      fetchAndPublishSnapshot(syncService = true)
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
        DownloadForegroundService.startOrSync(getApplication<Application>())
      } else {
        publishToast("Failed to update URL (code $rc)")
      }
      fetchAndPublishSnapshot(syncService = rc == 0)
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

  fun setContinueDownloadsScreenOff(@Suppress("UNUSED_PARAMETER") enabled: Boolean) {
    saveSettings(_snapshot.value.settings.copy(continueDownloadsScreenOff = true))
  }

  /**
   * Asynchronously refreshes all Settings screen metrics (directory sizes, SQLite task count,
   * AdBlock rules, Orbot reachability, `yt-dlp` cached version, battery optimization exemption,
   * and all-files storage access) strictly on [Dispatchers.IO].
   */
  fun refreshSettingsMetricsAsync() {
    if (!settingsMetricsRefreshing.compareAndSet(false, true)) return
    viewModelScope.launch(Dispatchers.IO) {
      try {
        val app = getApplication<Application>()
        val isBatteryExempt =
          runCatching { BatteryOptimizationHelper.isIgnoringBatteryOptimizations(app) }
            .getOrDefault(true)
        val hasAllFilesAccess =
          if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            runCatching { Environment.isExternalStorageManager() }.getOrDefault(false)
          } else {
            true
          }
        val ytDlpVersion =
          runCatching { YtDlpEngineBridge.readCachedVersionForUi(app) }.getOrDefault("")
        val rawJson = NativeRustBridge.safeGetSettingsSnapshotJson(refreshBlocking = true)
        val jsonObj =
          if (!rawJson.isNullOrBlank()) {
            runCatching { JSONObject(rawJson) }.getOrNull()
          } else {
            null
          }
        _settingsUiState.update { prev ->
          if (jsonObj != null) {
            prev.copy(
              quicEnabled = jsonObj.optBoolean("quic_enabled", prev.quicEnabled),
              torSocks5hEnabled =
                jsonObj.optBoolean("tor_socks5h_enabled", prev.torSocks5hEnabled),
              orbotReachable = jsonObj.optBoolean("orbot_reachable", prev.orbotReachable),
              adblockRulesLoaded =
                jsonObj.optInt("adblock_rules_loaded", prev.adblockRulesLoaded),
              muxStagingBytes = jsonObj.optLong("mux_staging_bytes", prev.muxStagingBytes),
              playerJsBytes = jsonObj.optLong("player_js_bytes", prev.playerJsBytes),
              ejsBundlesBytes = jsonObj.optLong("ejs_bundles_bytes", prev.ejsBundlesBytes),
              cacheDirBytes = jsonObj.optLong("cache_dir_bytes", prev.cacheDirBytes),
              sqliteTaskCount = jsonObj.optLong("sqlite_task_count", prev.sqliteTaskCount),
              ytDlpVersion = ytDlpVersion.ifEmpty { prev.ytDlpVersion },
              isBatteryExempt = isBatteryExempt,
              hasAllFilesAccess = hasAllFilesAccess,
              isMetricsLoaded = true,
            )
          } else {
            prev.copy(
              ytDlpVersion = ytDlpVersion.ifEmpty { prev.ytDlpVersion },
              isBatteryExempt = isBatteryExempt,
              hasAllFilesAccess = hasAllFilesAccess,
            )
          }
        }
      } catch (e: CancellationException) {
        throw e
      } catch (t: Throwable) {
        Log.w(TAG, "refreshSettingsMetricsAsync failed: ${t.message}")
      } finally {
        settingsMetricsRefreshing.set(false)
      }
    }
  }

  fun saveSettings(updated: AppSettingsDto) {
    val normalized =
      updated.copy(
        continueDownloadsScreenOff = true,
        activeHttpUa =
          BrowserTabManager.normalizeLegacyUaSelection(
            updated.activeHttpUa,
            updated.customUserAgents,
          ),
        activeHttpsUa =
          BrowserTabManager.normalizeLegacyUaSelection(
            updated.activeHttpsUa,
            updated.customUserAgents,
          ),
      )
    publishSnapshot(
      _snapshot.value.copy(
        quicEnabled = normalized.quicEnabled,
        torSocks5hEnabled = normalized.orbotEnabled,
        settings = normalized,
      ),
      markInitialized = false,
    )
    viewModelScope.launch(Dispatchers.Main.immediate) {
      browserTabManager?.syncSettings(normalized)
    }
    viewModelScope.launch(Dispatchers.IO) {
      NativeRustBridge.safeSaveSettings(normalized)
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
      startEngineAfterFirstFrame()
      (getApplication<Application>() as? OneForAllApp)?.awaitNativeCoreReady()
      NativeRustBridge.safeFetchMediaFormats(pageUrl, sniffedEntries)
    }

  fun cancelActiveMediaFetch(tabId: String) {
    if (tabId.isBlank()) return
    viewModelScope.launch(Dispatchers.IO) {
      YtDlpEngineBridge.cancelActiveFetch()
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
    private const val UI_PREFS_NAME = "oneforall_ui_prefs"
    private const val KEY_BATTERY_OPT_BANNER_DISMISSED = "battery_opt_banner_dismissed"
    private const val ACTIVE_POLL_INTERVAL_MS = 350L
    private const val IDLE_POLL_INTERVAL_MS = 2000L
    private const val LIVE_STATS_POLL_INTERVAL_MS = 250L
    private const val LIVE_STATS_IDLE_POLL_INTERVAL_MS = 1000L
    private const val URL_PROBE_DEBOUNCE_MS = 250L

    fun extractValidDownloadUrl(raw: String): String? {
      val text = raw.trim()
      if (text.isEmpty()) return null
      val lower = text.lowercase(Locale.US)
      return if (
        lower.startsWith("http://") ||
          lower.startsWith("https://") ||
          lower.startsWith("magnet:") ||
          lower.startsWith("ed2k://")
      ) {
        text
      } else {
        null
      }
    }

    /**
     * Parses Rust's `nativeGetTaskDetailsJson` payload using manual `org.json` APIs
     * (zero reflection, 100% R8 full-mode safe, zero extra `-keep` rules required).
     */
    internal fun parseLiveTaskStatsJson(raw: String): LiveTaskStatsUi? {
      if (raw.isBlank()) return null
      return runCatching {
        val obj = JSONObject(raw)
        val taskId = obj.optString("id", "")
        if (taskId.isBlank()) return null
        val maxConns = obj.optInt("max_connections", 16).coerceAtLeast(1)
        val targetConns = obj.optInt("target_connections", maxConns).let { if (it > 0) it else maxConns }
        val segArray: JSONArray? = obj.optJSONArray("segments")
        val slots = ArrayList<LiveConnectionSlotUi>(segArray?.length() ?: 0)
        if (segArray != null) {
          for (i in 0 until segArray.length()) {
            val s = segArray.optJSONObject(i) ?: continue
            val start = s.optLong("start_byte", 0L).coerceAtLeast(0L)
            val end = s.optLong("end_byte", 0L).coerceAtLeast(0L)
            val downloaded = s.optLong("downloaded_bytes", 0L).coerceAtLeast(0L)
            val current =
              if (s.has("current_byte") && !s.isNull("current_byte")) {
                s.optLong("current_byte", start + downloaded).coerceAtLeast(start)
              } else {
                start + downloaded
              }
            val cumulative =
              if (s.has("cumulative_downloaded_bytes") && !s.isNull("cumulative_downloaded_bytes")) {
                s.optLong("cumulative_downloaded_bytes", downloaded).coerceAtLeast(downloaded)
              } else {
                downloaded
              }
            val lastErr =
              if (s.has("last_error") && !s.isNull("last_error")) {
                s.optString("last_error", "").takeIf { it.isNotBlank() }
              } else {
                null
              }
            slots.add(
              LiveConnectionSlotUi(
                connectionIndex = s.optInt("connection_index", i),
                startByte = start,
                currentByte = current,
                endByte = end,
                downloadedBytes = downloaded,
                cumulativeDownloadedBytes = cumulative,
                speedBps = s.optLong("speed_bps", 0L).coerceAtLeast(0L),
                status = s.optString("status", "idle"),
                retryCount = s.optInt("retry_count", 0).coerceAtLeast(0),
                lastError = lastErr,
              )
            )
          }
          slots.sortBy { it.connectionIndex }
        }
        val activeConns =
          if (obj.has("active_connections") && !obj.isNull("active_connections")) {
            obj.optInt("active_connections", 0).coerceAtLeast(0)
          } else {
            slots.count {
              it.status == "active" || it.status == "connecting" || it.status == "retrying"
            }
          }
        val histArray: JSONArray? = obj.optJSONArray("speed_history_bps")
        val history = ArrayList<Long>(histArray?.length() ?: 0)
        if (histArray != null) {
          for (i in 0 until histArray.length()) {
            history.add(histArray.optLong(i, 0L).coerceAtLeast(0L))
          }
        }
        val eta =
          if (obj.has("eta_seconds") && !obj.isNull("eta_seconds")) {
            obj.optLong("eta_seconds", -1L).takeIf { it >= 0L }
          } else {
            null
          }
        LiveTaskStatsUi(
          taskId = taskId,
          name = obj.optString("name", ""),
          status = obj.optString("status", "downloading"),
          totalBytes = obj.optLong("total_bytes", 0L).coerceAtLeast(0L),
          downloadedBytes = obj.optLong("downloaded_bytes", 0L).coerceAtLeast(0L),
          speedBps = obj.optLong("speed_bps", 0L).coerceAtLeast(0L),
          avgSpeedBps = obj.optLong("avg_speed_bps", 0L).coerceAtLeast(0L),
          etaSeconds = eta,
          durationSecs = obj.optLong("duration_secs", 0L).coerceAtLeast(0L),
          activeConnections = activeConns,
          targetConnections = targetConns,
          maxConnections = maxConns,
          speedHistoryBps = history,
          connections = slots,
        )
      }.getOrNull()
    }

    private fun buildFallbackLiveStats(task: DownloadTaskDto): LiveTaskStatsUi {
      val slots =
        task.segments.sortedBy { it.connectionIndex }.map { s ->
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
      return LiveTaskStatsUi(
        taskId = task.id,
        name = task.name,
        status = task.status,
        totalBytes = task.totalBytes,
        downloadedBytes = task.downloadedBytes,
        speedBps = task.speedBps,
        avgSpeedBps = 0L,
        etaSeconds = task.etaSeconds,
        durationSecs = task.durationSecs,
        activeConnections =
          slots.count {
            it.status == "active" || it.status == "connecting" || it.status == "retrying"
          },
        targetConnections = task.maxConnections.coerceAtLeast(1),
        maxConnections = task.maxConnections.coerceAtLeast(1),
        speedHistoryBps = emptyList(),
        connections = slots,
      )
    }

    private val RESTART_FROM_ZERO_KEYWORDS =
      listOf(
        "html",
        "xml",
        "json",
        "corrupt",
        "truncated",
        "moov",
        "ftyp",
        "ebml",
        "magic",
        "content-range",
        "missing byte gap",
        "incomplete",
        "size mismatch",
        "integrity",
        "invalid container",
        "error page",
        "split",
      )

    fun shouldRestartFromZeroOnRetry(errorMessage: String?): Boolean {
      val lower = errorMessage?.trim()?.lowercase(Locale.US)?.takeIf { it.isNotEmpty() } ?: return false
      return RESTART_FROM_ZERO_KEYWORDS.any { lower.contains(it) }
    }
  }
}
