package com.oneforall.oneforall.nativebridge

import android.util.Log
import androidx.annotation.Keep
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json

/**
 * Thin JNI bridge for `liboneforall_rust.so`.
 *
 * Cold-start invariant: zero `System.loadLibrary` or heavy initialization runs inside static
 * `<clinit>` on the main thread. Native shared libraries are loaded lazily on `Dispatchers.IO`
 * via [ensureLoaded] from `OneForAllApp` in exact dependency order:
 * `c++_shared` -> `oneforall_cpp` -> `oneforall_rust`.
 *
 * All core download, QUIC, Orbot SOCKS5h, Brave AdBlock, InnerTube extraction,
 * tracker subscription, and SQLite persistence logic runs exclusively inside Rust.
 */
@Keep
object NativeRustBridge {
  private const val TAG = "NativeRustBridge"

  const val NETWORK_UNKNOWN: Int = 0
  const val NETWORK_WIFI: Int = 1
  const val NETWORK_CELLULAR: Int = 2
  const val NETWORK_ETHERNET: Int = 3
  const val NETWORK_VPN: Int = 4

  // Single shared pre-configured Json instance (zero per-poll allocations)
  val json: Json = Json {
    ignoreUnknownKeys = true
    isLenient = true
    coerceInputValues = true
    encodeDefaults = true
    explicitNulls = false
  }

  private val loadLock = Any()

  @Volatile
  private var loadAttempted: Boolean = false

  @Volatile
  var isLoaded: Boolean = false
    private set

  /**
   * Idempotently loads `c++_shared` -> `oneforall_cpp` -> `oneforall_rust` in exact dependency
   * order. Triggered lazily on `Dispatchers.IO` from `OneForAllApp` so `<clinit>` stays instant.
   */
  fun ensureLoaded(): Boolean {
    if (loadAttempted) return isLoaded
    synchronized(loadLock) {
      if (loadAttempted) return isLoaded
      NativeCppBridge.ensureLoaded()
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

  @JvmStatic external fun nativeInit(dbPath: String, cacheDir: String, toolsDir: String): Int

  @JvmStatic external fun nativeGetStateVersion(): Long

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

  @JvmStatic
  external fun nativeCompleteMux(
    taskId: String,
    outputPath: String,
    success: Boolean,
    errorMsg: String,
  ): Int

  @JvmStatic external fun nativeSetOrbotEnabled(enabled: Boolean): Int

  @JvmStatic external fun nativeOnNetworkChanged(networkType: Int): Int

  @JvmStatic external fun nativeOnNetworkAvailable(): Int

  @JvmStatic external fun nativeGetDownloadsJson(): ByteArray?

  @JvmStatic external fun nativeGetSettingsJson(): ByteArray?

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
  external fun nativeCancelActiveMediaFetch(tabId: String): Int

  @JvmStatic
  external fun nativeProbeDownloadUrl(url: String, headersJson: String): String

  @JvmStatic
  external fun nativeRenameTask(taskId: String, newName: String): Int

  @JvmStatic
  external fun nativeUpdateWebViewYouTubeSession(sessionJson: String): Int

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

  fun safeCompleteMux(
    taskId: String,
    outputPath: String,
    ok: Boolean,
    errorMsg: String = "",
  ): Int {
    if (!isLoaded) return -100
    return runCatching {
      nativeCompleteMux(taskId, outputPath, ok, errorMsg)
    }.getOrDefault(-101)
  }

  fun safeSetOrbotEnabled(enabled: Boolean): Int {
    if (!isLoaded) return -100
    return runCatching { nativeSetOrbotEnabled(enabled) }.getOrDefault(-101)
  }

  fun safeOnNetworkChanged(networkType: Int): Int {
    if (!isLoaded) return -100
    return runCatching { nativeOnNetworkChanged(networkType) }.getOrDefault(-101)
  }

  fun safeOnNetworkAvailable(): Int {
    if (!isLoaded) return -100
    return runCatching { nativeOnNetworkAvailable() }.getOrDefault(-101)
  }

  fun safeGetDownloads(): List<DownloadTaskDto> {
    if (!isLoaded) return emptyList()
    return runCatching {
      val bytes = nativeGetDownloadsJson() ?: return emptyList()
      json.decodeFromString<List<DownloadTaskDto>>(bytes.decodeToString())
    }.getOrDefault(emptyList())
  }

  fun safeGetSettings(): AppSettingsDto {
    if (!isLoaded) return AppSettingsDto()
    return runCatching {
      val bytes = nativeGetSettingsJson() ?: return AppSettingsDto()
      json.decodeFromString<AppSettingsDto>(bytes.decodeToString())
    }.getOrDefault(AppSettingsDto())
  }

  fun safeSaveSettings(settings: AppSettingsDto): Int {
    if (!isLoaded) return -100
    return runCatching {
      nativeSaveSettingsJson(json.encodeToString(settings))
    }.getOrDefault(-101)
  }

  fun safeUpdateSettings(settings: AppSettingsDto): Int {
    if (!isLoaded) return -100
    return runCatching {
      nativeUpdateSettingsJson(json.encodeToString(settings))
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

  fun safeCancelActiveMediaFetch(tabId: String): Int {
    if (!isLoaded) return 0
    return runCatching { nativeCancelActiveMediaFetch(tabId) }.getOrDefault(-101)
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

  fun safeUpdateWebViewYouTubeSession(sessionJson: String): Int {
    if (!isLoaded || sessionJson.isBlank()) return 0
    return runCatching { nativeUpdateWebViewYouTubeSession(sessionJson) }.getOrDefault(-101)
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

  @Volatile
  private var ytDecipherDelegate: ((playerJsUrl: String, payloadJson: String) -> String)? = null

  @Volatile
  private var ytWebViewSessionDelegate: ((videoId: String) -> Boolean)? = null

  fun registerYouTubeNativeCallbacks(
    onDecipherUrls: ((playerJsUrl: String, payloadJson: String) -> String)?,
    onRequestWebViewSession: ((videoId: String) -> Boolean)?,
  ) {
    ytDecipherDelegate = onDecipherUrls
    ytWebViewSessionDelegate = onRequestWebViewSession
  }

  /**
   * Batched native -> Kotlin JNI callback invoked by Rust when a YouTube `MWEB`/`TVHTML5`
   * stream requires `n=` or `signatureCipher` evaluation inside Android WebView's V8 engine.
   * Always returns valid JSON (`"{}"` if WebView is uninitialized or unavailable).
   */
  @Keep
  @JvmStatic
  fun decipherYouTubeUrlsFromNative(playerJsUrl: String, payloadJson: String): String {
    val handler = ytDecipherDelegate ?: return "{}"
    return runCatching {
      handler(playerJsUrl, payloadJson).takeIf { it.isNotBlank() } ?: "{}"
    }.getOrElse { err ->
      Log.w(TAG, "decipherYouTubeUrlsFromNative failed: ${err.message}")
      "{}"
    }
  }

  /**
   * On-demand native -> Kotlin JNI callback invoked by Rust Stage 5 fallback when all direct
   * InnerTube clients are 60s-capped and no live WebView `poToken` is cached for `videoId`.
   */
  @Keep
  @JvmStatic
  fun requestYouTubeWebViewSessionFromNative(videoId: String): Boolean {
    val handler = ytWebViewSessionDelegate ?: return false
    return runCatching {
      handler(videoId)
    }.getOrElse { err ->
      Log.w(TAG, "requestYouTubeWebViewSessionFromNative failed: ${err.message}")
      false
    }
  }
}
