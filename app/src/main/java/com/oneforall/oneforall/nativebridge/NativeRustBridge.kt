package com.oneforall.oneforall.nativebridge

import android.content.Context
import android.media.MediaScannerConnection
import android.net.Uri
import android.util.Log
import android.webkit.CookieManager
import androidx.annotation.Keep
import com.oneforall.oneforall.bridge.YtDlpEngineBridge
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.RandomAccessFile
import java.net.HttpURLConnection
import java.net.InetSocketAddress
import java.net.Proxy
import java.net.URL
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import okhttp3.Call
import okhttp3.ConnectionPool
import okhttp3.Dispatcher
import okhttp3.OkHttpClient
import okhttp3.Protocol
import okhttp3.Request
import org.json.JSONObject

/**
 * Thin JNI bridge for `liboneforall_rust.so`.
 *
 * Cold-start invariant: zero `System.loadLibrary` or heavy initialization runs inside static
 * `<clinit>` on the main thread. Native shared libraries and [YtDlpEngineBridge] are initialized
 * lazily on `Dispatchers.IO`.
 *
 * All JSON format parsing, resolution grouping/sorting, probe caching, direct multi-connection
 * downloading, real-time speed math, extension-locked renaming, and SQLite state run in Rust.
 */
@Keep
object NativeRustBridge {
  private const val TAG = "NativeRustBridge"

  const val NETWORK_UNKNOWN: Int = 0
  const val NETWORK_WIFI: Int = 1
  const val NETWORK_CELLULAR: Int = 2
  const val NETWORK_ETHERNET: Int = 3
  const val NETWORK_VPN: Int = 4

  // Compact integer resource type codes matching Rust `adblock_engine.rs::map_resource_type_code`.
  const val ADBLOCK_TYPE_DOCUMENT: Int = 0
  const val ADBLOCK_TYPE_SUBDOCUMENT: Int = 1
  const val ADBLOCK_TYPE_SCRIPT: Int = 2
  const val ADBLOCK_TYPE_STYLESHEET: Int = 3
  const val ADBLOCK_TYPE_IMAGE: Int = 4
  const val ADBLOCK_TYPE_FONT: Int = 5
  const val ADBLOCK_TYPE_MEDIA: Int = 6
  const val ADBLOCK_TYPE_XHR: Int = 7
  const val ADBLOCK_TYPE_WEBSOCKET: Int = 8
  const val ADBLOCK_TYPE_PING: Int = 9
  const val ADBLOCK_TYPE_OBJECT: Int = 10
  const val ADBLOCK_TYPE_OTHER: Int = 11

  // Lazily initialized on first background JNI worker call (zero <clinit> work on main thread)
  val json: Json by lazy(LazyThreadSafetyMode.PUBLICATION) {
    Json {
      ignoreUnknownKeys = true
      isLenient = true
      coerceInputValues = true
      encodeDefaults = true
      explicitNulls = false
    }
  }

  private val loadLock = Any()

  @Volatile
  private var appContext: Context? = null

  @Volatile
  private var loadAttempted: Boolean = false

  @Volatile
  var isLoaded: Boolean = false
    private set

  @Volatile
  var isFfmpegLoaded: Boolean = false
    private set

  private val ffmpegDependencyLibs =
    arrayOf("avutil", "swresample", "avcodec", "avformat", "oneforall_ffmpeg")

  fun initApplicationContext(context: Context) {
    val applicationContext = context.applicationContext
    appContext = applicationContext
    YtDlpEngineBridge.attachApplicationContext(applicationContext)
  }

  /**
   * Idempotently loads native libraries in strict dependency order:
   * `c++_shared` -> `oneforall_cpp` -> `avutil` -> `swresample` -> `avcodec` -> `avformat` ->
   * `oneforall_ffmpeg` -> `oneforall_rust`.
   * Triggered lazily on `Dispatchers.IO` from `OneForAllApp` so `<clinit>` stays instant.
   */
  fun ensureLoaded(): Boolean {
    if (loadAttempted) return isLoaded
    synchronized(loadLock) {
      if (loadAttempted) return isLoaded
      runCatching { System.loadLibrary("c++_shared") }
      NativeCppBridge.ensureLoaded()
      var ffmpegOk = true
      for (libName in ffmpegDependencyLibs) {
        val loaded =
          runCatching {
            System.loadLibrary(libName)
            true
          }.onFailure {
            runCatching { Log.w(TAG, "lib$libName unavailable: ${it.message}") }
          }.getOrDefault(false)
        if (!loaded) {
          ffmpegOk = false
        }
      }
      isFfmpegLoaded = ffmpegOk
      isLoaded =
        runCatching {
          System.loadLibrary("oneforall_rust")
          true
        }.onFailure { runCatching { Log.w(TAG, "liboneforall_rust unavailable: ${it.message}") } }
          .getOrDefault(false)
      loadAttempted = true
      return isLoaded
    }
  }

  /**
   * Lightweight JNI callback fired from Rust after FFmpeg 8.1.4 finishes writing a final media
   * file. Strictly limited to notifying Android's `MediaScannerConnection` so galleries/players
   * index the file immediately.
   */
  @JvmStatic
  fun onDownloadFileCompleted(taskId: String, finalPath: String, mimeType: String) {
    val cleanPath = finalPath.trim()
    if (cleanPath.isEmpty()) return
    val ctx = appContext ?: return
    val mimeTypes =
      mimeType.trim().takeIf { it.isNotEmpty() && it != "*/*" }?.let { arrayOf(it) }
    runCatching {
      MediaScannerConnection.scanFile(ctx, arrayOf(cleanPath), mimeTypes, null)
      Log.i(TAG, "MediaScanner notified for task=$taskId path=$cleanPath")
    }.onFailure { err ->
      Log.w(TAG, "MediaScanner scanFile failed for task=$taskId: ${err.message}")
    }
  }

  @JvmStatic external fun nativeInit(dbPath: String, cacheDir: String, toolsDir: String): Int

  @JvmStatic external fun nativeGetStateVersion(): Long

  // Registered via JNI_OnLoad -> RegisterNatives in `jni_bridge.rs`.
  // Note: `dalvik.annotation.optimization.{CriticalNative,FastNative}` are omitted from the public
  // Android 37 `android.jar`, and `nativeGetDownloadsVersion` is registered to a standard JNI ABI
  // trampoline in Rust (`native_get_downloads_version`) to guarantee crash-free ART ABI parity.
  @JvmStatic external fun nativeGetDownloadsVersion(): Long

  @JvmStatic external fun nativeWriteDownloadsSnapshotDirect(directBuffer: java.nio.ByteBuffer): Int

  @JvmStatic
  external fun nativeShouldBlockUrlFast(
    url: String,
    sourceUrl: String,
    resourceType: Int,
  ): Boolean

  @JvmStatic external fun nativeGetSnapshotJson(): ByteArray?

  @JvmStatic external fun nativeEnqueueDownload(requestJson: String): ByteArray?

  @JvmStatic external fun nativePauseResume(taskId: String): Int

  @JvmStatic external fun nativeDeleteTasks(taskIdsJson: String, deleteFiles: Boolean): Int

  @JvmStatic
  external fun nativeUpdateTaskUrl(taskId: String, newUrl: String, headersJson: String): Int

  @JvmStatic external fun nativeGetTaskDetailsJson(taskId: String): ByteArray?

  @JvmStatic
  external fun nativeSetExpectedChecksum(
    taskId: String,
    algo: String,
    expectedHex: String,
  ): Boolean

  @JvmStatic external fun nativeTriggerChecksumVerifyAndRepair(taskId: String): Boolean

  @JvmStatic external fun nativeSetOrbotEnabled(enabled: Boolean): Int

  @JvmStatic external fun nativeIsOrbotReachable(): Boolean

  @JvmStatic external fun nativeOnNetworkChanged(networkType: Int): Int

  @JvmStatic external fun nativeOnNetworkAvailable(): Int

  @JvmStatic external fun nativeGetDownloadsJson(): ByteArray?

  @JvmStatic external fun nativeGetSettingsJson(): ByteArray?

  @JvmStatic external fun nativeGetSettingsSnapshotJson(refreshBlocking: Boolean): ByteArray?

  @JvmStatic external fun nativeSaveSettingsJson(settingsJson: String): Int

  @JvmStatic external fun nativeUpdateSettingsJson(settingsJson: String): Int

  @JvmStatic
  external fun nativeAdblockShouldBlock(
    url: String,
    sourceUrl: String,
    resourceType: String,
  ): Boolean

  @JvmStatic external fun nativeAdblockCosmetic(url: String): ByteArray?

  @JvmStatic external fun nativeSetSiteAdblock(domain: String, enabled: Boolean): Int

  @JvmStatic external fun nativeRefreshAdblockFilters(): Int

  @JvmStatic
  external fun nativeFetchMediaFormats(pageUrl: String, sniffedUrlsJson: String): ByteArray?

  @JvmStatic
  external fun nativeIngestBrowserYouTubePlayerJson(
    videoId: String,
    webpageUrl: String,
    playerResponseJson: String,
  ): String

  @JvmStatic
  external fun nativeUpdateYoutubeSession(
    videoId: String,
    visitorData: String,
    poToken: String,
    cookies: String,
  ): Int

  @JvmStatic
  external fun nativeIngestLiveYoutubeStream(
    videoId: String,
    streamUrl: String,
    userAgent: String,
  ): Int

  @JvmStatic
  external fun nativeCancelActiveMediaFetch(tabId: String): Int

  @JvmStatic
  external fun nativeClearTabMedia(tabId: String, newNavGeneration: Long): Int

  @JvmStatic
  external fun nativeMarkUrlRejected403(url: String): Int

  @JvmStatic
  external fun nativeProbeDownloadUrl(url: String, headersJson: String): String

  @JvmStatic
  external fun nativeIngestBrowserAssetJson(tabId: String, assetJson: String): Int

  @JvmStatic
  external fun nativeGetBrowserAssetByUrlJson(tabId: String, url: String): ByteArray?

  @JvmStatic
  external fun nativeIngestBrowserAssetsBatch(
    tabId: String,
    pageUrl: String,
    pageTitle: String,
    batchJson: String,
  ): Int

  @JvmStatic
  external fun nativeGetBrowserAssetsJson(tabId: String): ByteArray?

  @JvmStatic
  external fun nativeGetBrowserAssetsVersion(): Long

  @JvmStatic
  external fun nativeGetDownloadsSnapshotIfChanged(lastVersion: Long): String?

  @JvmStatic
  external fun nativeGetTabAssetsSnapshotIfChanged(
    tabId: String,
    category: String,
    includeBlocked: Boolean,
    lastVersion: Long,
  ): String?

  @JvmStatic
  external fun nativeGetTabFabSummary(tabId: String): String?

  @JvmStatic
  external fun nativeTrimMemory(level: Int): Int

  @JvmStatic
  external fun nativeEnqueueBatchDownloadsJson(
    tabId: String,
    payloadJson: String,
    forceTor: Boolean,
  ): ByteArray?

  @JvmStatic
  external fun nativeRenameTask(taskId: String, newName: String): Int

  @JvmStatic
  external fun nativeParseAndCacheYtDlpJson(sourceUrl: String, rawJson: String): String

  @JvmStatic
  external fun nativeClassifyFileBadge(filename: String, url: String, mimeType: String): String

  @JvmStatic
  external fun nativeUpdateExternalTaskProgress(
    taskId: String,
    downloadedBytes: Long,
    totalBytes: Long,
  )

  @JvmStatic
  external fun nativeCancelTask(taskId: String): Int

  @JvmStatic external fun nativeRefreshTrackers(): ByteArray?

  @JvmStatic external fun nativeAddTrackerSub(url: String): Int

  @JvmStatic external fun nativeRemoveTrackerSub(url: String): Int

  @JvmStatic external fun nativeToggleTrackerSub(url: String, enabled: Boolean): Int

  @JvmStatic external fun nativeSaveCustomTrackers(trackersText: String): Int

  @JvmStatic external fun nativeAddFavorite(title: String, url: String): Int

  @JvmStatic external fun nativeRemoveFavorite(url: String): Int

  @JvmStatic external fun nativeShutdown(): Int

  // --- Thin JSON Decoding / Encoding Glue (Zero Business Logic) ---

  fun safeInit(dbPath: String, cacheDir: String, toolsDir: String): Int {
    if (!ensureLoaded()) return -100
    return runCatching { nativeInit(dbPath, cacheDir, toolsDir) }.getOrDefault(-101)
  }

  fun safeGetStateVersion(): Long {
    if (!isLoaded) return -1L
    return runCatching { nativeGetStateVersion() }.getOrDefault(-1L)
  }

  fun safeGetDownloadsVersion(): Long {
    if (!isLoaded) return -1L
    return runCatching { nativeGetDownloadsVersion() }.getOrDefault(-1L)
  }

  fun safeWriteDownloadsSnapshotDirect(directBuffer: java.nio.ByteBuffer): Int {
    if (!isLoaded) return -1
    return runCatching { nativeWriteDownloadsSnapshotDirect(directBuffer) }.getOrDefault(-1)
  }

  fun safeGetSnapshot(): EngineSnapshotDto {
    if (!isLoaded) return EngineSnapshotDto()
    return runCatching {
      val bytes = nativeGetSnapshotJson() ?: return EngineSnapshotDto()
      json.decodeFromString<EngineSnapshotDto>(bytes.decodeToString())
    }.getOrDefault(EngineSnapshotDto())
  }

  fun safeGetTaskDetails(taskId: String): DownloadTaskDto? {
    if (!isLoaded) return null
    return runCatching {
      val bytes = nativeGetTaskDetailsJson(taskId) ?: return null
      json.decodeFromString<DownloadTaskDto>(bytes.decodeToString())
    }.getOrNull()
  }

  fun safeEnqueueDownload(request: EnqueueDownloadRequestDto): EnqueueResponseDto {
    if (!isLoaded) {
      return EnqueueResponseDto(
        ok = false,
        error = "Native Rust core not yet compiled into APK",
      )
    }
    return runCatching {
      val payloadJson = json.encodeToString(request)
      val bytes = nativeEnqueueDownload(payloadJson)
      if (bytes == null || bytes.isEmpty()) {
        EnqueueResponseDto(ok = false, error = "Empty response from native download engine")
      } else {
        json.decodeFromString<EnqueueResponseDto>(bytes.decodeToString())
      }
    }.getOrElse { err ->
      Log.e(TAG, "nativeEnqueueDownload bridge exception: ${err.message}", err)
      EnqueueResponseDto(ok = false, error = err.message ?: "Native download enqueue failed")
    }
  }

  fun safePauseResume(taskId: String): Int {
    if (!isLoaded) return -100
    return runCatching { nativePauseResume(taskId) }.getOrDefault(-101)
  }

  fun safeDeleteTasks(taskIds: List<String>, deleteFiles: Boolean): Int {
    if (!isLoaded) return -100
    return runCatching {
      nativeDeleteTasks(json.encodeToString(taskIds), deleteFiles)
    }.getOrDefault(-101)
  }

  fun safeUpdateTaskUrl(
    taskId: String,
    newUrl: String,
    headers: Map<String, String> = emptyMap(),
  ): Int {
    if (!isLoaded) return -100
    return runCatching {
      val headersJson = if (headers.isEmpty()) "" else json.encodeToString(headers)
      nativeUpdateTaskUrl(taskId, newUrl, headersJson)
    }.getOrDefault(-101)
  }

  fun safeSetExpectedChecksum(taskId: String, algo: String, expectedHex: String): Boolean {
    if (!isLoaded) return false
    return runCatching { nativeSetExpectedChecksum(taskId, algo, expectedHex) }.getOrDefault(false)
  }

  fun safeTriggerChecksumVerifyAndRepair(taskId: String): Boolean {
    if (!isLoaded) return false
    return runCatching { nativeTriggerChecksumVerifyAndRepair(taskId) }.getOrDefault(false)
  }

  fun safeSetOrbotEnabled(enabled: Boolean): Int {
    if (!isLoaded) return -100
    return runCatching { nativeSetOrbotEnabled(enabled) }.getOrDefault(-101)
  }

  fun safeIsOrbotReachable(): Boolean {
    if (!isLoaded) return false
    return runCatching { nativeIsOrbotReachable() }.getOrDefault(false)
  }

  fun safeOnNetworkChanged(networkType: Int): Int {
    if (!isLoaded) return -100
    return runCatching { nativeOnNetworkChanged(networkType) }.getOrDefault(-101)
  }

  fun safeOnNetworkAvailable(): Int {
    if (!isLoaded) return -100
    return runCatching { nativeOnNetworkAvailable() }.getOrDefault(-101)
  }


  fun safeGetSettings(): AppSettingsDto {
    if (!isLoaded) return AppSettingsDto()
    return runCatching {
      val bytes = nativeGetSettingsJson() ?: return AppSettingsDto()
      json.decodeFromString<AppSettingsDto>(bytes.decodeToString())
    }.getOrDefault(AppSettingsDto())
  }

  /**
   * Reads the batched Rust Settings snapshot (settings + cache/storage sizes + AdBlock rule count
   * + SQLite task count + Orbot reachability). Pass `refreshBlocking = true` ONLY on `Dispatchers.IO`.
   */
  fun safeGetSettingsSnapshotJson(refreshBlocking: Boolean): String? {
    if (!isLoaded) return null
    return runCatching {
      nativeGetSettingsSnapshotJson(refreshBlocking)?.decodeToString()
    }.getOrNull()
  }

  fun safeSaveSettings(settings: AppSettingsDto): Int {
    if (!isLoaded) return -100
    return runCatching {
      nativeSaveSettingsJson(json.encodeToString(settings))
    }.getOrDefault(-101)
  }


  fun safeSetSiteAdblock(domain: String, enabled: Boolean): Int {
    if (!isLoaded) return -100
    return runCatching { nativeSetSiteAdblock(domain, enabled) }.getOrDefault(-101)
  }

  fun safeRefreshAdblockFilters(): Int {
    if (!isLoaded) return -100
    return runCatching { nativeRefreshAdblockFilters() }.getOrDefault(-101)
  }

  fun safeRefreshTrackers(): TrackerRefreshSummaryDto? {
    if (!isLoaded) return null
    return runCatching {
      val bytes = nativeRefreshTrackers() ?: return null
      json.decodeFromString<TrackerRefreshSummaryDto>(bytes.decodeToString())
    }.getOrNull()
  }

  fun safeAddTrackerSub(url: String): Int {
    if (!isLoaded) return -100
    return runCatching { nativeAddTrackerSub(url) }.getOrDefault(-101)
  }

  fun safeRemoveTrackerSub(url: String): Int {
    if (!isLoaded) return -100
    return runCatching { nativeRemoveTrackerSub(url) }.getOrDefault(-101)
  }

  fun safeToggleTrackerSub(url: String, enabled: Boolean): Int {
    if (!isLoaded) return -100
    return runCatching { nativeToggleTrackerSub(url, enabled) }.getOrDefault(-101)
  }

  fun safeSaveCustomTrackers(trackersText: String): Int {
    if (!isLoaded) return -100
    return runCatching { nativeSaveCustomTrackers(trackersText) }.getOrDefault(-101)
  }

  fun safeAdblockShouldBlock(url: String, sourceUrl: String, resourceType: String): Boolean {
    if (!isLoaded) return false
    return runCatching {
      nativeAdblockShouldBlock(url, sourceUrl, resourceType)
    }.getOrDefault(false)
  }

  fun safeShouldBlockUrlFast(url: String, sourceUrl: String, resourceType: Int): Boolean {
    if (!isLoaded) return false
    return runCatching {
      nativeShouldBlockUrlFast(url, sourceUrl, resourceType)
    }.getOrDefault(false)
  }

  fun safeAdblockCosmetic(url: String): CosmeticPayloadDto {
    if (!isLoaded) return CosmeticPayloadDto()
    return runCatching {
      val bytes = nativeAdblockCosmetic(url) ?: return CosmeticPayloadDto()
      json.decodeFromString<CosmeticPayloadDto>(bytes.decodeToString())
    }.getOrDefault(CosmeticPayloadDto())
  }

  fun safeFetchMediaFormats(
    pageUrl: String,
    sniffedEntries: List<SniffedMediaInputDto>,
  ): MediaFetchResultDto? {
    if (!isLoaded) return null
    return runCatching {
      val sniffedJson = json.encodeToString(sniffedEntries)
      val bytes = nativeFetchMediaFormats(pageUrl, sniffedJson) ?: return null
      json.decodeFromString<MediaFetchResultDto>(bytes.decodeToString())
    }.getOrNull()
  }

  fun safeIngestBrowserYouTubePlayerJson(
    videoId: String,
    webpageUrl: String,
    playerResponseJson: String,
  ): MediaFetchResultDto? {
    if (!isLoaded || playerResponseJson.isBlank()) return null
    return runCatching {
      val raw = nativeIngestBrowserYouTubePlayerJson(videoId, webpageUrl, playerResponseJson)
      if (raw.isBlank()) return null
      json.decodeFromString<MediaFetchResultDto>(raw)
    }.getOrNull()
  }

  fun safeUpdateYoutubeSession(
    videoId: String,
    visitorData: String = "",
    poToken: String = "",
    cookies: String = "",
  ): Int {
    if (!isLoaded) return -100
    return runCatching {
      nativeUpdateYoutubeSession(videoId, visitorData, poToken, cookies)
    }.getOrDefault(-101)
  }

  fun safeIngestLiveYoutubeStream(
    videoId: String,
    streamUrl: String,
    userAgent: String = "",
  ): Int {
    if (!isLoaded || videoId.isBlank() || streamUrl.isBlank()) return -100
    return runCatching {
      nativeIngestLiveYoutubeStream(videoId, streamUrl, userAgent)
    }.getOrDefault(-101)
  }

  fun safeCancelActiveMediaFetch(tabId: String): Int {
    if (!isLoaded) return 0
    return runCatching { nativeCancelActiveMediaFetch(tabId) }.getOrDefault(-101)
  }

  fun safeClearTabMedia(tabId: String, newNavGeneration: Long): Int {
    if (!isLoaded) return 0
    return runCatching { nativeClearTabMedia(tabId, newNavGeneration) }.getOrDefault(-101)
  }

  fun safeMarkUrlRejected403(url: String): Int {
    if (!isLoaded || url.isBlank()) return 0
    return runCatching { nativeMarkUrlRejected403(url.trim()) }.getOrDefault(-101)
  }

  fun safeProbeDownloadUrl(
    url: String,
    headers: Map<String, String> = emptyMap(),
  ): UrlProbeResultDto {
    if (!isLoaded) {
      return UrlProbeResultDto(
        ok = false,
        resolvedUrl = url,
        error = "Native Rust core not yet initialized",
      )
    }
    return runCatching {
      val headersJson = if (headers.isEmpty()) "" else json.encodeToString(headers)
      val raw = nativeProbeDownloadUrl(url, headersJson)
      if (raw.isBlank()) {
        UrlProbeResultDto(ok = false, resolvedUrl = url, error = "Empty probe response")
      } else {
        json.decodeFromString<UrlProbeResultDto>(raw)
      }
    }.getOrElse { err ->
      Log.w(TAG, "nativeProbeDownloadUrl bridge exception: ${err.message}")
      UrlProbeResultDto(
        ok = false,
        resolvedUrl = url,
        error = err.message ?: "Unable to probe download link",
      )
    }
  }

  fun safeRenameTask(taskId: String, newName: String): Int {
    if (!isLoaded) return -100
    return runCatching { nativeRenameTask(taskId, newName) }.getOrDefault(-101)
  }


  fun safeClassifyFileBadge(
    filename: String = "",
    url: String = "",
    mimeType: String = "",
  ): FileBadgeClassificationDto {
    if (!isLoaded) return FileBadgeClassificationDto()
    return runCatching {
      val raw = nativeClassifyFileBadge(filename, url, mimeType)
      if (raw.isBlank()) {
        FileBadgeClassificationDto()
      } else {
        json.decodeFromString<FileBadgeClassificationDto>(raw)
      }
    }.getOrDefault(FileBadgeClassificationDto())
  }

  fun safeUpdateExternalTaskProgress(taskId: String, downloadedBytes: Long, totalBytes: Long) {
    if (!isLoaded || taskId.isBlank()) return
    runCatching { nativeUpdateExternalTaskProgress(taskId, downloadedBytes, totalBytes) }
  }

  fun safeIngestBrowserAssetJson(tabId: String, assetJson: String): Int {
    if (!isLoaded || tabId.isBlank() || assetJson.isBlank()) return 0
    return runCatching { nativeIngestBrowserAssetJson(tabId, assetJson) }.getOrDefault(0)
  }

  fun safeGetBrowserAssetByUrlJson(tabId: String, url: String): String {
    if (!isLoaded || url.isBlank()) return "{\"found\":false}"
    return runCatching {
      val bytes = nativeGetBrowserAssetByUrlJson(tabId, url) ?: return@runCatching "{\"found\":false}"
      String(bytes, Charsets.UTF_8)
    }.getOrDefault("{\"found\":false}")
  }

  fun safeIngestBrowserAssetsBatch(
    tabId: String,
    pageUrl: String,
    pageTitle: String,
    batchJson: String,
  ): Int {
    if (!isLoaded || tabId.isBlank() || batchJson.isBlank()) return 0
    return runCatching {
      nativeIngestBrowserAssetsBatch(tabId, pageUrl, pageTitle, batchJson)
    }.getOrDefault(0)
  }

  fun safeGetBrowserAssetsJson(tabId: String): String {
    if (!isLoaded || tabId.isBlank()) return "{\"tab_id\":\"\",\"total\":0,\"assets\":[]}"
    return runCatching {
      val bytes = nativeGetBrowserAssetsJson(tabId) ?: return@runCatching "{\"tab_id\":\"\",\"total\":0,\"assets\":[]}"
      String(bytes, Charsets.UTF_8)
    }.getOrDefault("{\"tab_id\":\"\",\"total\":0,\"assets\":[]}")
  }

  /** O(1) monotonic browser assets version probe for skipping unchanged UI refreshes. */
  fun safeGetBrowserAssetsVersion(): Long {
    if (!isLoaded) return 0L
    return runCatching { nativeGetBrowserAssetsVersion() }.getOrDefault(0L)
  }

  /**
   * Conditional O(1) downloads projection poll. Returns `null` immediately when Rust's
   * `DOWNLOADS_STATE_VERSION` equals [lastVersion] (zero JSON rebuild or allocation).
   */
  fun safeGetDownloadsSnapshotIfChanged(lastVersion: Long): String? {
    if (!isLoaded) return null
    return runCatching { nativeGetDownloadsSnapshotIfChanged(lastVersion) }.getOrNull()
  }

  /**
   * Conditional O(1) pre-filtered browser assets projection poll. Returns `null` immediately
   * when Rust's `BROWSER_ASSETS_STATE_VERSION` equals [lastVersion].
   */
  fun safeGetTabAssetsSnapshotIfChanged(
    tabId: String,
    category: String = "all",
    includeBlocked: Boolean = false,
    lastVersion: Long = 0L,
  ): String? {
    if (!isLoaded || tabId.isBlank()) return null
    return runCatching {
      nativeGetTabAssetsSnapshotIfChanged(tabId, category, includeBlocked, lastVersion)
    }.getOrNull()
  }

  /** Lightweight per-tab Maglev FAB summary JSON (`tab_id`, `asset_count`, `fab_thumbnail_url`). */
  fun safeGetTabFabSummary(tabId: String): String? {
    if (!isLoaded || tabId.isBlank()) return null
    return runCatching { nativeGetTabFabSummary(tabId) }.getOrNull()
  }

  /** Forwards Android `onTrimMemory(level)` into Rust to bound in-memory caches. */
  fun safeTrimMemory(level: Int): Int {
    if (!isLoaded) return 0
    return runCatching { nativeTrimMemory(level) }.getOrDefault(0)
  }

  fun safeEnqueueBatchDownloadsJson(
    tabId: String,
    payloadJson: String,
    forceTor: Boolean,
  ): String {
    if (!isLoaded || tabId.isBlank() || payloadJson.isBlank()) {
      return "{\"ok\":false,\"enqueued\":0,\"taskIds\":[],\"errors\":[\"engine_unavailable\"]}"
    }
    return runCatching {
      val bytes =
        nativeEnqueueBatchDownloadsJson(tabId, payloadJson, forceTor)
          ?: return@runCatching "{\"ok\":false,\"enqueued\":0,\"taskIds\":[],\"errors\":[\"null_response\"]}"
      String(bytes, Charsets.UTF_8)
    }.getOrDefault("{\"ok\":false,\"enqueued\":0,\"taskIds\":[],\"errors\":[\"jni_error\"]}")
  }


  fun safeAddFavorite(title: String, url: String): Int {
    if (!isLoaded) return -100
    return runCatching { nativeAddFavorite(title, url) }.getOrDefault(-101)
  }

  fun safeRemoveFavorite(url: String): Int {
    if (!isLoaded) return -100
    return runCatching { nativeRemoveFavorite(url) }.getOrDefault(-101)
  }

  fun safeShutdown(): Int {
    if (!isLoaded) return 0
    return runCatching { nativeShutdown() }.getOrDefault(-101)
  }

  // --- Native Rust -> Kotlin JNI Callbacks (Embedded yt-dlp + QuickJS Process Glue) ---

  /**
   * Native -> Kotlin JNI callback invoked by Rust for each step of the Rust-orchestrated
   * 3-strategy YouTube fetch ladder (`0` = fast `youtube:skip=hls,dash,translated_subs`,
   * `1` = `youtube:skip=translated_subs` with HLS/DASH, `2` = clean cache + WebView cookies).
   *
   * Matches exact JNI signature `(Ljava/lang/String;Ljava/lang/String;I)Ljava/lang/String;`.
   */
  @Keep
  @JvmStatic
  fun fetchYtDlpInfoJsonFromNative(url: String, processId: String, strategy: Int): String {
    return YtDlpEngineBridge.fetchInfoJson(
      url = url,
      processId = processId.trim().ifEmpty { "yt_fetch" },
      strategy = strategy,
    )
  }

  /**
   * Native -> Kotlin JNI callback invoked by Rust ONLY when direct Rust HTTP hits HTTP 403/410 or
   * HLS/SABR on a YouTube track. Delegates to [YtDlpEngineBridge.downloadTrackFallback].
   */
  @Keep
  @JvmStatic
  fun runYtDlpTrackDownloadFromNative(
    taskId: String,
    webpageUrl: String,
    formatId: String,
    outputPartPath: String,
    isAudio: Boolean,
    headersJson: String,
  ): String? {
    val parsedHeaders = parseHeaderMapFromJson(headersJson)
    return YtDlpEngineBridge.downloadTrackFallbackWithError(
      taskId = taskId,
      webpageUrl = webpageUrl,
      formatId = formatId,
      outputPartPath = outputPartPath,
      isAudio = isAudio,
      headers = parsedHeaders,
    )
  }

  private fun parseHeaderMapFromJson(headersJson: String): Map<String, String> {
    val trimmed = headersJson.trim()
    if (trimmed.isEmpty() || trimmed == "{}") return emptyMap()
    return runCatching {
      val obj = JSONObject(trimmed)
      val out = LinkedHashMap<String, String>(obj.length())
      val keys = obj.keys()
      while (keys.hasNext()) {
        val rawKey = keys.next()?.trim().orEmpty()
        if (rawKey.isEmpty() || rawKey.contains('\r') || rawKey.contains('\n')) continue
        if (rawKey.equals("x-oneforall-top-url", ignoreCase = true)) continue
        val rawVal = obj.optString(rawKey, "").trim()
        if (rawVal.isEmpty() || rawVal.contains('\r') || rawVal.contains('\n')) continue
        out[rawKey] = rawVal
      }
      out
    }.getOrDefault(emptyMap())
  }

  /**
   * Native -> Kotlin JNI callback invoked by Rust on task pause/cancel/delete to immediately
   * terminate any running embedded `yt-dlp` subprocess.
   */
  @Keep
  @JvmStatic
  fun cancelYtDlpProcessFromNative(processId: String) {
    cancelConscryptDownload(processId)
    YtDlpEngineBridge.cancelProcess(processId)
  }

  /**
   * Native -> Kotlin JNI callback invoked by Rust when a download pins/unpins a YouTube video ID,
   * preventing speculative browse/preview probes from killing an active download's `yt-dlp` fetch.
   *
   * Matches exact JNI signature `(Ljava/lang/String;Z)V`.
   */
  @Keep
  @JvmStatic
  fun setYtDlpVideoPinnedFromNative(videoId: String, pinned: Boolean) {
    YtDlpEngineBridge.setVideoPinned(videoId, pinned)
  }

  /**
   * Native -> Kotlin JNI callback invoked by Rust at most once per `player_hash` when a local
   * cached `player.js` lacks an `oneforall_ejs_bundle_<hash>.json` and native `n`-extraction missed.
   *
   * Matches exact JNI signature `(Ljava/lang/String;Ljava/lang/String;)V`.
   */
  @Keep
  @JvmStatic
  fun prewarmEjsBundleFromNative(playerHash: String, playerJsPath: String) {
    YtDlpEngineBridge.prewarmEjsBundleForPlayer(playerHash, playerJsPath)
  }

  /**
   * Native -> Kotlin BoringSSL/Conscrypt `HttpURLConnection` fetch/redirect fallback helper.
   * Uses Android's platform TLS stack plus `CookieManager` and exact frame
   * `Referer`/`Origin`/`User-Agent` headers for TLS-strict hosts (e.g. `streamtape.com`
   * `CloseNotify` and HTTP-403 HLS playlists). Does not alter any of the 45 Kotlin -> Rust
   * `external fun` JNI signatures.
   *
   * Matches exact JNI signature `(Ljava/lang/String;Ljava/lang/String;Z)Ljava/lang/String;`.
   */
  @Keep
  @JvmStatic
  fun fetchUrlViaAndroidHttpFromNative(
    url: String,
    headersJson: String,
    followRedirects: Boolean,
  ): String {
    val startUrl = url.trim()
    if (!isSafeHttpUrlForBridge(startUrl)) {
      return buildHttpFallbackJson(
        ok = false,
        status = 0,
        finalUrl = startUrl,
        contentType = "",
        location = "",
        body = "",
        error = "unsupported_url",
      )
    }
    val parsedHeaders = parseSanitizedHeadersJson(headersJson)
    val startHost = runCatching { Uri.parse(startUrl).host?.lowercase(Locale.US)?.trimEnd('.') }.getOrNull().orEmpty()
    val maxRedirects = if (followRedirects) 10 else 0
    val maxBodyBytes = 2 * 1024 * 1024
    var currentUrl = startUrl
    var redirectCount = 0

    while (true) {
      var conn: HttpURLConnection? = null
      try {
        val parsed = URL(currentUrl)
        val currentHost = parsed.host?.lowercase(Locale.US)?.trimEnd('.').orEmpty()
        val sameHostAsStart = startHost.isNotEmpty() && currentHost == startHost
        conn = (parsed.openConnection() as? HttpURLConnection)
          ?: return buildHttpFallbackJson(
            ok = false,
            status = 0,
            finalUrl = currentUrl,
            contentType = "",
            contentLength = -1L,
            location = "",
            body = "",
            error = "not_http_connection",
          )
        conn.instanceFollowRedirects = false
        conn.requestMethod = "GET"
        conn.connectTimeout = 12_000
        conn.readTimeout = 15_000
        conn.useCaches = false
        conn.setRequestProperty("Accept-Encoding", "identity")

        var hasCookieHeader = false
        parsedHeaders.forEach { (k, v) ->
          if (k.equals("Cookie", ignoreCase = true)) {
            if (sameHostAsStart) {
              hasCookieHeader = true
              conn.setRequestProperty(k, v)
            }
          } else {
            conn.setRequestProperty(k, v)
          }
        }
        if (!hasCookieHeader) {
          val liveCookie =
            runCatching { CookieManager.getInstance().getCookie(currentUrl) }
              .getOrNull()
              ?.trim()
              ?.takeIf { it.isNotEmpty() && it.none { ch -> ch == '\r' || ch == '\n' || ch.isISOControl() } }
          if (liveCookie != null) {
            conn.setRequestProperty("Cookie", liveCookie)
          }
        }

        val status = conn.responseCode
        val location = conn.getHeaderField("Location").orEmpty().trim()
        val contentType = conn.contentType.orEmpty().trim()
        val contentLength = runCatching { conn.contentLengthLong }.getOrDefault(-1L)

        if (
          (status == HttpURLConnection.HTTP_MOVED_PERM ||
            status == HttpURLConnection.HTTP_MOVED_TEMP ||
            status == HttpURLConnection.HTTP_SEE_OTHER ||
            status == 307 ||
            status == 308) &&
          location.isNotEmpty() &&
          redirectCount < maxRedirects
        ) {
          val nextUrl =
            runCatching { URL(parsed, location).toString() }
              .getOrNull()
              ?.trim()
              .orEmpty()
          if (!isSafeHttpUrlForBridge(nextUrl)) {
            return buildHttpFallbackJson(
              ok = false,
              status = status,
              finalUrl = currentUrl,
              contentType = contentType,
              contentLength = contentLength,
              location = location,
              body = "",
              error = "unsafe_redirect_target",
            )
          }
          currentUrl = nextUrl
          redirectCount += 1
          continue
        }

        // On direct binary media responses (200/206), return immediately with 0 body bytes read
        // so Rust's multi-segment engine downloads the resolved CDN URL at full speed.
        val ctLower = contentType.substringBefore(';').trim().lowercase(Locale.US)
        val isBinaryMedia =
          ctLower.startsWith("video/") ||
            ctLower.startsWith("audio/") ||
            ctLower.startsWith("image/") ||
            ctLower == "application/octet-stream" ||
            contentLength > maxBodyBytes.toLong()
        val skipBodyRead = (status == HttpURLConnection.HTTP_OK || status == 206) && isBinaryMedia

        val bodyText =
          if (skipBodyRead) {
            ""
          } else {
            val stream =
              if (status in 200..299) {
                conn.inputStream
              } else {
                conn.errorStream ?: conn.inputStream
              }
            val bodyBytes =
              if (stream != null) {
                stream.use { input ->
                  val out = ByteArrayOutputStream(8192)
                  val buf = ByteArray(8192)
                  while (out.size() < maxBodyBytes) {
                    val read = input.read(buf, 0, minOf(buf.size, maxBodyBytes - out.size()))
                    if (read <= 0) break
                    out.write(buf, 0, read)
                  }
                  out.toByteArray()
                }
              } else {
                ByteArray(0)
              }
            bodyBytes.toString(Charsets.UTF_8)
          }
        return buildHttpFallbackJson(
          ok = status in 200..299,
          status = status,
          finalUrl = currentUrl,
          contentType = contentType,
          contentLength = contentLength,
          location = location,
          body = bodyText,
          error = if (status in 200..299) "" else "http_$status",
        )
      } catch (err: Throwable) {
        return buildHttpFallbackJson(
          ok = false,
          status = 0,
          finalUrl = currentUrl,
          contentType = "",
          contentLength = -1L,
          location = "",
          body = "",
          error = err.message?.take(240).orEmpty().ifEmpty { err.javaClass.simpleName },
        )
      } finally {
        runCatching { conn?.disconnect() }
      }
    }
  }

  private val activeConscryptCalls = ConcurrentHashMap<String, Call>()
  private val cancelledConscryptTasks = ConcurrentHashMap.newKeySet<String>()

  // Bounded dispatchers & connection pools: strictly isolated between direct (NO_PROXY) and Tor
  // (lazy — zero threads or sockets allocated when Tor is OFF).
  private val directDispatcher: Dispatcher by lazy(LazyThreadSafetyMode.SYNCHRONIZED) {
    Dispatcher().apply {
      maxRequests = 16
      maxRequestsPerHost = 4
    }
  }
  private val directConnectionPool: ConnectionPool by lazy(LazyThreadSafetyMode.SYNCHRONIZED) {
    ConnectionPool(4, 30, TimeUnit.SECONDS)
  }

  private val torDispatcher: Dispatcher by lazy(LazyThreadSafetyMode.SYNCHRONIZED) {
    Dispatcher().apply {
      maxRequests = 8
      maxRequestsPerHost = 4
    }
  }
  private val torConnectionPool: ConnectionPool by lazy(LazyThreadSafetyMode.SYNCHRONIZED) {
    ConnectionPool(4, 30, TimeUnit.SECONDS)
  }

  // Strictly separated singleton OkHttpClients: direct NEVER touches Orbot; Tor NEVER touches NO_PROXY.
  private val directOkHttpClient: OkHttpClient by lazy(LazyThreadSafetyMode.SYNCHRONIZED) {
    OkHttpClient.Builder()
      .dispatcher(directDispatcher)
      .connectionPool(directConnectionPool)
      .proxy(Proxy.NO_PROXY)
      .protocols(listOf(Protocol.HTTP_2, Protocol.HTTP_1_1))
      .followRedirects(false)
      .followSslRedirects(false)
      .retryOnConnectionFailure(true)
      .connectTimeout(15, TimeUnit.SECONDS)
      .readTimeout(35, TimeUnit.SECONDS)
      .writeTimeout(15, TimeUnit.SECONDS)
      .build()
  }

  private val torSocksOkHttpClient: OkHttpClient by lazy(LazyThreadSafetyMode.SYNCHRONIZED) {
    OkHttpClient.Builder()
      .dispatcher(torDispatcher)
      .connectionPool(torConnectionPool)
      .proxy(Proxy(Proxy.Type.SOCKS, InetSocketAddress("127.0.0.1", 9050)))
      .protocols(listOf(Protocol.HTTP_2, Protocol.HTTP_1_1))
      .followRedirects(false)
      .followSslRedirects(false)
      .retryOnConnectionFailure(false)
      .connectTimeout(25, TimeUnit.SECONDS)
      .readTimeout(50, TimeUnit.SECONDS)
      .writeTimeout(20, TimeUnit.SECONDS)
      .build()
  }

  private val torHttpOkHttpClient: OkHttpClient by lazy(LazyThreadSafetyMode.SYNCHRONIZED) {
    OkHttpClient.Builder()
      .dispatcher(torDispatcher)
      .connectionPool(torConnectionPool)
      .proxy(Proxy(Proxy.Type.HTTP, InetSocketAddress("127.0.0.1", 8118)))
      .protocols(listOf(Protocol.HTTP_2, Protocol.HTTP_1_1))
      .followRedirects(false)
      .followSslRedirects(false)
      .retryOnConnectionFailure(false)
      .connectTimeout(25, TimeUnit.SECONDS)
      .readTimeout(50, TimeUnit.SECONDS)
      .writeTimeout(20, TimeUnit.SECONDS)
      .build()
  }

  /**
   * Exposes the shared bounded [OkHttpClient] singleton for lightweight UI thumbnails.
   * Strictly honors [forceTor]: never leaks direct clearnet when Tor is ON.
   */
  fun getSharedHttpClient(forceTor: Boolean): OkHttpClient =
    if (forceTor) torSocksOkHttpClient else directOkHttpClient

  /** Secondary Orbot HTTP proxy fallback (`127.0.0.1:8118`) used only when Tor is ON. */
  fun getSharedTorHttpFallbackClient(): OkHttpClient = torHttpOkHttpClient

  fun cancelConscryptDownload(taskId: String) {
    val id = taskId.trim()
    if (id.isEmpty()) return
    cancelledConscryptTasks.add(id)
    activeConscryptCalls.remove(id)?.cancel()
  }

  /**
   * Native -> Kotlin BoringSSL/Conscrypt OkHttp HTTP/2 + HTTP/1.1 ALPN streaming file download
   * fallback for non-YouTube HTTP 403 hosts. Strictly honors [forceTor]: routes exclusively via
   * local Orbot SOCKS5 (`127.0.0.1:9050`) -> HTTP (`127.0.0.1:8118`) when `true`, and exclusively
   * via `Proxy.NO_PROXY` when `false`. Zero fabricated `Origin` headers.
   *
   * Matches exact JNI signature
   * `(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;JZ)Ljava/lang/String;`.
   */
  @Keep
  @JvmStatic
  fun conscryptDownloadToFileFromNative(
    taskId: String,
    url: String,
    headersJson: String,
    destPath: String,
    resumeOffset: Long,
    forceTor: Boolean,
  ): String {
    val startUrl = url.trim()
    if (!isSafeHttpUrlForBridge(startUrl) || destPath.isBlank()) {
      return buildConscryptDownloadJson(
        ok = false,
        status = 0,
        finalUrl = startUrl,
        contentType = "",
        bytesWritten = 0L,
        totalBytes = 0L,
        error = "invalid_url_or_dest",
      )
    }

    val cleanTaskId = taskId.trim()
    if (cleanTaskId.isNotEmpty()) {
      cancelledConscryptTasks.remove(cleanTaskId)
    }

    val clients: List<OkHttpClient> =
      if (forceTor) {
        listOf(torSocksOkHttpClient, torHttpOkHttpClient)
      } else {
        listOf(directOkHttpClient)
      }

    val parsedHeaders = parseSanitizedHeadersJson(headersJson)
    val startHost =
      runCatching { Uri.parse(startUrl).host?.lowercase(Locale.US)?.trimEnd('.') }
        .getOrNull()
        .orEmpty()
    val destFile = File(destPath)
    destFile.parentFile?.mkdirs()

    var lastError = "connection_failed"
    for ((clientIdx, client) in clients.withIndex()) {
      var currentUrl = startUrl
      var redirectCount = 0
      val maxRedirects = 10
      try {
        while (true) {
          if (cleanTaskId.isNotEmpty() && cancelledConscryptTasks.contains(cleanTaskId)) {
            return buildConscryptDownloadJson(
              ok = false,
              status = 0,
              finalUrl = currentUrl,
              contentType = "",
              bytesWritten = 0L,
              totalBytes = 0L,
              error = "cancelled",
            )
          }

          val parsed = URL(currentUrl)
          val currentHost = parsed.host?.lowercase(Locale.US)?.trimEnd('.').orEmpty()
          val sameHostAsStart = startHost.isNotEmpty() && currentHost == startHost
          val reqBuilder =
            Request.Builder()
              .url(currentUrl)
              .get()
              .header("Accept-Encoding", "identity")

          var hasCookieHeader = false
          var hasRangeHeader = false
          parsedHeaders.forEach { (k, v) ->
            when {
              k.equals("Cookie", ignoreCase = true) -> {
                if (sameHostAsStart) {
                  hasCookieHeader = true
                  reqBuilder.header(k, v)
                }
              }
              k.equals("Range", ignoreCase = true) -> {
                hasRangeHeader = true
                reqBuilder.header(k, v)
              }
              else -> reqBuilder.header(k, v)
            }
          }
          if (!hasCookieHeader) {
            val liveCookie =
              runCatching { CookieManager.getInstance().getCookie(currentUrl) }
                .getOrNull()
                ?.trim()
                ?.takeIf { it.isNotEmpty() && it.none { ch -> ch == '\r' || ch == '\n' || ch.isISOControl() } }
            if (liveCookie != null) {
              reqBuilder.header("Cookie", liveCookie)
            }
          }
          if (resumeOffset > 0L && !hasRangeHeader) {
            reqBuilder.header("Range", "bytes=$resumeOffset-")
          } else if (!hasRangeHeader) {
            reqBuilder.header("Range", "bytes=0-")
          }

          val call = client.newCall(reqBuilder.build())
          if (cleanTaskId.isNotEmpty()) {
            activeConscryptCalls[cleanTaskId] = call
          }
          try {
            call.execute().use { response ->
              val status = response.code
              val location = response.header("Location").orEmpty().trim()
              val contentType = response.header("Content-Type").orEmpty().trim()

              if (
                (status == 301 || status == 302 || status == 303 || status == 307 || status == 308) &&
                location.isNotEmpty() &&
                redirectCount < maxRedirects
              ) {
                val nextUrl =
                  runCatching { URL(parsed, location).toString() }
                    .getOrNull()
                    ?.trim()
                    .orEmpty()
                if (!isSafeHttpUrlForBridge(nextUrl)) {
                  return buildConscryptDownloadJson(
                    ok = false,
                    status = status,
                    finalUrl = currentUrl,
                    contentType = contentType,
                    bytesWritten = 0L,
                    totalBytes = 0L,
                    error = "unsafe_redirect_target",
                  )
                }
                currentUrl = nextUrl
                redirectCount += 1
                return@use
              }

              if (status !in 200..299) {
                return buildConscryptDownloadJson(
                  ok = false,
                  status = status,
                  finalUrl = currentUrl,
                  contentType = contentType,
                  bytesWritten = 0L,
                  totalBytes = 0L,
                  error = "http_$status",
                )
              }

              val ctLower = contentType.substringBefore(';').trim().lowercase(Locale.US)
              if (ctLower == "text/html" || ctLower == "application/xhtml+xml") {
                return buildConscryptDownloadJson(
                  ok = false,
                  status = status,
                  finalUrl = currentUrl,
                  contentType = contentType,
                  bytesWritten = 0L,
                  totalBytes = 0L,
                  error = "html_error_page",
                )
              }

              val body = response.body
                ?: return buildConscryptDownloadJson(
                  ok = false,
                  status = status,
                  finalUrl = currentUrl,
                  contentType = contentType,
                  bytesWritten = 0L,
                  totalBytes = 0L,
                  error = "empty_body",
                )

              val contentRange = response.header("Content-Range").orEmpty()
              val totalFromRange =
                Regex("""bytes\s+(?:\d+-\d+|\*)/(\d+)""", RegexOption.IGNORE_CASE)
                  .find(contentRange)
                  ?.groupValues
                  ?.getOrNull(1)
                  ?.toLongOrNull()
                  ?.takeIf { it > 0L }
                  ?: 0L
              val contentLength = body.contentLength()
              val expectedTotal =
                when {
                  totalFromRange > 0L -> totalFromRange
                  status == 206 && contentLength > 0L -> contentLength + resumeOffset.coerceAtLeast(0L)
                  contentLength > 0L -> contentLength
                  else -> 0L
                }

              val seekOffset = if (status == 206 && resumeOffset > 0L) resumeOffset else 0L
              var written = seekOffset
              var lastProgressMs = 0L
              val buf = ByteArray(128 * 1024)
              RandomAccessFile(destFile, "rw").use { raf ->
                if (seekOffset == 0L) {
                  raf.setLength(0L)
                } else {
                  raf.seek(seekOffset)
                }
                body.byteStream().use { input ->
                  while (true) {
                    if (
                      cleanTaskId.isNotEmpty() &&
                      cancelledConscryptTasks.contains(cleanTaskId)
                    ) {
                      return buildConscryptDownloadJson(
                        ok = false,
                        status = status,
                        finalUrl = currentUrl,
                        contentType = contentType,
                        bytesWritten = written,
                        totalBytes = maxOf(expectedTotal, written),
                        error = "cancelled",
                      )
                    }
                    val read = input.read(buf)
                    if (read <= 0) break
                    raf.write(buf, 0, read)
                    written += read.toLong()
                    val now = System.currentTimeMillis()
                    if (now - lastProgressMs >= 150L) {
                      lastProgressMs = now
                      safeUpdateExternalTaskProgress(
                        cleanTaskId,
                        written,
                        maxOf(expectedTotal, written),
                      )
                    }
                  }
                }
              }
              safeUpdateExternalTaskProgress(cleanTaskId, written, maxOf(expectedTotal, written))
              return buildConscryptDownloadJson(
                ok = written > 0L,
                status = status,
                finalUrl = currentUrl,
                contentType = contentType,
                bytesWritten = written,
                totalBytes = maxOf(expectedTotal, written),
                error = if (written > 0L) "" else "empty_body",
              )
            }
          } finally {
            if (cleanTaskId.isNotEmpty()) {
              activeConscryptCalls.remove(cleanTaskId, call)
            }
          }
        }
      } catch (err: Throwable) {
        if (cleanTaskId.isNotEmpty() && cancelledConscryptTasks.contains(cleanTaskId)) {
          return buildConscryptDownloadJson(
            ok = false,
            status = 0,
            finalUrl = currentUrl,
            contentType = "",
            bytesWritten = 0L,
            totalBytes = 0L,
            error = "cancelled",
          )
        }
        lastError = err.message?.take(240).orEmpty().ifEmpty { err.javaClass.simpleName }
        if (!forceTor || clientIdx + 1 >= clients.size) {
          return buildConscryptDownloadJson(
            ok = false,
            status = 0,
            finalUrl = currentUrl,
            contentType = "",
            bytesWritten = 0L,
            totalBytes = 0L,
            error = if (forceTor) "tor_proxy_error:$lastError" else lastError,
          )
        }
      } finally {
        if (cleanTaskId.isNotEmpty() && clientIdx + 1 >= clients.size) {
          cancelledConscryptTasks.remove(cleanTaskId)
        }
      }
    }
    return buildConscryptDownloadJson(
      ok = false,
      status = 0,
      finalUrl = startUrl,
      contentType = "",
      bytesWritten = 0L,
      totalBytes = 0L,
      error = lastError,
    )
  }

  private fun buildConscryptDownloadJson(
    ok: Boolean,
    status: Int,
    finalUrl: String,
    contentType: String,
    bytesWritten: Long,
    totalBytes: Long,
    error: String,
  ): String {
    return JSONObject()
      .put("ok", ok)
      .put("status", status)
      .put("finalUrl", finalUrl)
      .put("contentType", contentType)
      .put("bytesWritten", bytesWritten)
      .put("totalBytes", totalBytes)
      .put("error", error)
      .toString()
  }

  private fun isSafeHttpUrlForBridge(raw: String): Boolean {
    if (raw.isEmpty() || raw.any { it.isISOControl() || it.isWhitespace() }) return false
    val lower = raw.lowercase(Locale.US)
    if (!lower.startsWith("https://") && !lower.startsWith("http://")) return false
    return runCatching { !Uri.parse(raw).host.isNullOrBlank() }.getOrDefault(false)
  }

  private fun parseSanitizedHeadersJson(headersJson: String): Map<String, String> {
    if (headersJson.isBlank()) return emptyMap()
    val allowed =
      mapOf(
        "referer" to "Referer",
        "origin" to "Origin",
        "user-agent" to "User-Agent",
        "accept" to "Accept",
        "accept-language" to "Accept-Language",
        "cookie" to "Cookie",
        "sec-ch-ua" to "Sec-CH-UA",
        "sec-ch-ua-mobile" to "Sec-CH-UA-Mobile",
        "sec-ch-ua-platform" to "Sec-CH-UA-Platform",
        "sec-fetch-dest" to "Sec-Fetch-Dest",
        "sec-fetch-mode" to "Sec-Fetch-Mode",
        "sec-fetch-site" to "Sec-Fetch-Site",
        "range" to "Range",
      )
    return runCatching {
      val obj = JSONObject(headersJson)
      val out = LinkedHashMap<String, String>(allowed.size)
      val keys = obj.keys()
      while (keys.hasNext()) {
        val rawKey = keys.next().trim()
        val keyLower = rawKey.lowercase(Locale.US)
        val canonical = allowed[keyLower] ?: continue
        val rawVal = obj.optString(rawKey, "").trim()
        if (
          rawVal.isEmpty() ||
            rawVal.length > 8192 ||
            rawVal.any { it == '\r' || it == '\n' || it.isISOControl() }
        ) {
          continue
        }
        out[canonical] = rawVal
      }
      out
    }.getOrDefault(emptyMap())
  }

  private fun buildHttpFallbackJson(
    ok: Boolean,
    status: Int,
    finalUrl: String,
    contentType: String,
    contentLength: Long = -1L,
    location: String,
    body: String,
    error: String,
  ): String {
    return JSONObject()
      .put("ok", ok)
      .put("status", status)
      .put("finalUrl", finalUrl)
      .put("contentType", contentType)
      .put("contentLength", contentLength)
      .put("location", location)
      .put("body", body)
      .put("error", error)
      .toString()
  }
}
