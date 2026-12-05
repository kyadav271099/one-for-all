package com.oneforall.oneforall.nativebridge

import android.util.Log
import androidx.annotation.Keep
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json

/**
 * Thin JNI bridge for `liboneforall_rust.so`.
 *
 * Loads native shared libraries in exact dependency order:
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

  val json: Json = Json {
    ignoreUnknownKeys = true
    encodeDefaults = true
    explicitNulls = false
  }

  @Volatile
  var isLoaded: Boolean = false
    private set

  init {
    // Enforce exact shared library load order: c++_shared -> oneforall_cpp -> oneforall_rust
    runCatching { System.loadLibrary("c++_shared") }
      .onFailure { runCatching { Log.w(TAG, "c++_shared load skipped: ${it.message}") } }
    val cppReady = NativeCppBridge.isLoaded
    if (!cppReady) {
      runCatching { System.loadLibrary("oneforall_cpp") }
        .onFailure { runCatching { Log.w(TAG, "oneforall_cpp preload skipped: ${it.message}") } }
    }
    isLoaded =
      runCatching {
        System.loadLibrary("oneforall_rust")
        true
      }.onFailure { runCatching { Log.w(TAG, "liboneforall_rust unavailable: ${it.message}") } }
        .getOrDefault(false)
  }

  @JvmStatic external fun nativeInit(dbPath: String, cacheDir: String, toolsDir: String): Int

  @JvmStatic external fun nativeGetSnapshotJson(): ByteArray?

  @JvmStatic external fun nativeEnqueueDownload(requestJson: String): Int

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

  @JvmStatic external fun nativeOnNetworkChanged(networkType: Int): Int

  @JvmStatic external fun nativeGetSettingsJson(): ByteArray?

  @JvmStatic external fun nativeSaveSettingsJson(settingsJson: String): Int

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
    if (!isLoaded) return -100
    return runCatching { nativeInit(dbPath, cacheDir, toolsDir) }.getOrDefault(-101)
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

  fun safeEnqueueDownload(request: EnqueueDownloadRequestDto): Int {
    if (!isLoaded) return -100
    return runCatching {
      nativeEnqueueDownload(json.encodeToString(request))
    }.getOrDefault(-101)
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

  fun safeOnNetworkChanged(networkType: Int): Int {
    if (!isLoaded) return -100
    return runCatching { nativeOnNetworkChanged(networkType) }.getOrDefault(-101)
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

  fun safeFetchMediaFormats(pageUrl: String, sniffedUrls: List<String>): MediaFetchResultDto? {
    if (!isLoaded) return null
    return runCatching {
      val sniffedJson = json.encodeToString(sniffedUrls)
      val bytes = nativeFetchMediaFormats(pageUrl, sniffedJson) ?: return null
      json.decodeFromString<MediaFetchResultDto>(bytes.decodeToString())
    }.getOrNull()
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
}
