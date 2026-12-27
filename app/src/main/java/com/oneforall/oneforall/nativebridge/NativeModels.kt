package com.oneforall.oneforall.nativebridge

import androidx.annotation.Keep
import androidx.compose.runtime.Immutable
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable

/**
 * `@Immutable` Kotlin DTOs mirroring the Rust `models.rs`, `torrent_trackers.rs`,
 * `adblock_engine.rs`, and `media_fetcher.rs` structs transferred across JNI as
 * compact JSON byte buffers.
 *
 * Annotating every snapshot DTO with [Immutable] guarantees Compose Strong Skipping treats
 * `List<...>` and `Map<...>` fields as stable and skips unchanged task cards, segment bars,
 * and media format rows during 250 ms live updates.
 */
@Keep
@Immutable
@Serializable
data class EngineSnapshotDto(
  @SerialName("engine_version") val engineVersion: String = "0.0.0",
  val initialized: Boolean = false,
  @SerialName("active_downloads") val activeDownloads: Int = 0,
  @SerialName("total_speed_bps") val totalSpeedBps: Long = 0L,
  @SerialName("quic_enabled") val quicEnabled: Boolean = true,
  @SerialName("tor_socks5h_enabled") val torSocks5hEnabled: Boolean = false,
  @SerialName("adblock_rules_loaded") val adblockRulesLoaded: Int = 0,
  @SerialName("network_generation") val networkGeneration: Long = 0L,
  @SerialName("network_type") val networkType: String = "unknown",
  val tasks: List<DownloadTaskDto> = emptyList(),
  val settings: AppSettingsDto = AppSettingsDto(),
)

@Keep
@Immutable
@Serializable
data class PendingMuxDto(
  @SerialName("video_path") val videoPath: String = "",
  @SerialName("audio_path") val audioPath: String = "",
  @SerialName("output_path") val outputPath: String = "",
  @SerialName("video_task_id") val videoTaskId: String = "",
  @SerialName("audio_task_id") val audioTaskId: String = "",
  val status: String = "pending",
  @SerialName("error_message") val errorMessage: String? = null,
)

@Keep
@Immutable
@Serializable
data class EnqueueResponseDto(
  val ok: Boolean = false,
  @SerialName("task_id") val taskId: String? = null,
  val error: String? = null,
)

@Keep
@Immutable
@Serializable
data class SniffedMediaInputDto(
  val url: String = "",
  @SerialName("mime_type") val mimeType: String? = null,
  val referer: String? = null,
  val origin: String? = null,
  val cookie: String? = null,
  @SerialName("user_agent") val userAgent: String? = null,
  val pot: String? = null,
  @SerialName("visitor_data") val visitorData: String? = null,
  @SerialName("video_id") val videoId: String? = null,
  val sts: Long? = null,
  @SerialName("client_version") val clientVersion: String? = null,
  @SerialName("hls_manifest_url") val hlsManifestUrl: String? = null,
  @SerialName("player_js_url") val playerJsUrl: String? = null,
  @SerialName("page_title") val pageTitle: String? = null,
  @SerialName("parent_page_url") val parentPageUrl: String? = null,
  @SerialName("navigation_generation") val navigationGeneration: Long = 0L,
  @SerialName("total_bytes") val totalBytes: Long = 0L,
)

@Keep
@Immutable
@Serializable
data class DownloadTaskDto(
  val id: String = "",
  val name: String = "",
  val url: String = "",
  @SerialName("final_path") val finalPath: String = "",
  val protocol: String = "http",
  val status: String = "downloading",
  @SerialName("total_bytes") val totalBytes: Long = 0L,
  @SerialName("downloaded_bytes") val downloadedBytes: Long = 0L,
  @SerialName("speed_bps") val speedBps: Long = 0L,
  @SerialName("eta_seconds") val etaSeconds: Long? = null,
  @SerialName("duration_secs") val durationSecs: Long = 0L,
  @SerialName("created_at_epoch") val createdAtEpoch: Long = 0L,
  @SerialName("completed_at_epoch") val completedAtEpoch: Long? = null,
  @SerialName("max_connections") val maxConnections: Int = 16,
  @SerialName("supports_range") val supportsRange: Boolean = false,
  @SerialName("custom_headers") val customHeaders: Map<String, String> = emptyMap(),
  @SerialName("expected_checksum") val expectedChecksum: String? = null,
  @SerialName("expected_checksum_algo") val expectedChecksumAlgo: String = "none",
  @SerialName("computed_checksums") val computedChecksums: ComputedChecksumsDto = ComputedChecksumsDto(),
  val integrity: IntegrityTelemetryDto = IntegrityTelemetryDto(),
  @SerialName("post_checksum_report") val postChecksumReport: PostChecksumReportDto? = null,
  @SerialName("pending_mux") val pendingMux: PendingMuxDto? = null,
  val files: List<TaskFileEntryDto> = emptyList(),
  val segments: List<SegmentProgressDto> = emptyList(),
  @SerialName("error_message") val errorMessage: String? = null,
  @SerialName("internal_hidden") val internalHidden: Boolean = false,
  @SerialName("parent_task_id") val parentTaskId: String? = null,
  @SerialName("child_task_id") val childTaskId: String? = null,
  @SerialName("storage_path") val storagePath: String? = null,
) {
  val progressFraction: Float
    get() =
      if (totalBytes > 0L) {
        (downloadedBytes.toDouble() / totalBytes.toDouble()).toFloat().coerceIn(0f, 1f)
      } else {
        0f
      }

  val isMuxing: Boolean
    get() =
      status.equals("muxing", ignoreCase = true) ||
        status.equals("muxing_ready", ignoreCase = true) ||
        pendingMux?.status.equals("pending", ignoreCase = true)

  val isActive: Boolean
    get() = status == "downloading" || status == "verifying" || isMuxing

  val isPaused: Boolean
    get() = status == "paused"

  val isCompleted: Boolean
    get() = status == "completed"

  val isFailed: Boolean
    get() = status == "failed"
}

@Keep
@Immutable
@Serializable
data class ComputedChecksumsDto(
  val crc32: String? = null,
  val crc32c: String? = null,
  val md5: String? = null,
  val sha1: String? = null,
  val sha256: String? = null,
  val blake3: String? = null,
  val sha512: String? = null,
)

@Keep
@Immutable
@Serializable
data class IntegrityTelemetryDto(
  @SerialName("tier_id") val tierId: String = "tier4_http_composable",
  @SerialName("active_protocol_name")
  val activeProtocolName: String = "Tier 4 · HTTP Composable + ETag Guard",
  @SerialName("repair_unit_bytes") val repairUnitBytes: Long = 0L,
  @SerialName("verified_blocks") val verifiedBlocks: Long = 0L,
  @SerialName("repaired_blocks") val repairedBlocks: Long = 0L,
  @SerialName("bytes_saved_by_pinpoint_repair") val bytesSavedByPinpointRepair: Long = 0L,
  @SerialName("etag_guard_active") val etagGuardActive: Boolean = false,
  @SerialName("zero_reread_crc32c_verified") val zeroRereadCrc32cVerified: Boolean = false,
  @SerialName("version_change_detected") val versionChangeDetected: Boolean = false,
  @SerialName("active_mirror_url") val activeMirrorUrl: String? = null,
)

@Keep
@Immutable
@Serializable
data class PostChecksumReportDto(
  @SerialName("algorithm_used") val algorithmUsed: String = "auto",
  @SerialName("expected_hash") val expectedHash: String? = null,
  @SerialName("computed_hash") val computedHash: String? = null,
  @SerialName("verification_time_ms") val verificationTimeMs: Long = 0L,
  @SerialName("throughput_mbps") val throughputMbps: Double = 0.0,
  val status: String = "skipped",
  @SerialName("repair_stage_used") val repairStageUsed: String? = null,
  @SerialName("repaired_bytes") val repairedBytes: Long = 0L,
  @SerialName("repair_attempts") val repairAttempts: Int = 0,
  @SerialName("detail_message") val detailMessage: String? = null,
  @SerialName("zero_reread") val zeroReread: Boolean = false,
)

@Keep
@Immutable
@Serializable
data class TaskFileEntryDto(
  val index: Int = 0,
  @SerialName("relative_path") val relativePath: String = "",
  @SerialName("size_bytes") val sizeBytes: Long = 0L,
  @SerialName("downloaded_bytes") val downloadedBytes: Long = 0L,
  val selected: Boolean = true,
) {
  val progressFraction: Float
    get() =
      if (sizeBytes > 0L) {
        (downloadedBytes.toDouble() / sizeBytes.toDouble()).toFloat().coerceIn(0f, 1f)
      } else {
        0f
      }
}

@Keep
@Immutable
@Serializable
data class SegmentProgressDto(
  @SerialName("connection_index") val connectionIndex: Int = 0,
  @SerialName("start_byte") val startByte: Long = 0L,
  @SerialName("end_byte") val endByte: Long = 0L,
  @SerialName("downloaded_bytes") val downloadedBytes: Long = 0L,
  @SerialName("speed_bps") val speedBps: Long = 0L,
  val status: String = "idle",
  @SerialName("retry_count") val retryCount: Int = 0,
  @SerialName("last_error") val lastError: String? = null,
) {
  val totalBytes: Long
    get() = if (endByte >= startByte) (endByte - startByte + 1L) else 0L

  val progressFraction: Float
    get() =
      if (totalBytes > 0L) {
        (downloadedBytes.toDouble() / totalBytes.toDouble()).toFloat().coerceIn(0f, 1f)
      } else {
        0f
      }
}

@Keep
@Immutable
@Serializable
data class CustomUserAgentDto(
  val id: String = "",
  val name: String = "",
  val value: String = "",
)

@Keep
@Immutable
@Serializable
data class TrackerSubscriptionDto(
  val id: String = "",
  val name: String = "",
  val url: String = "",
  val enabled: Boolean = true,
  @SerialName("last_updated_epoch") val lastUpdatedEpoch: Long = 0L,
  @SerialName("tracker_count") val trackerCount: Int = 0,
)

@Keep
@Immutable
@Serializable
data class BrowserFavoriteDto(
  val id: String = "",
  val title: String = "",
  val url: String = "",
  @SerialName("favicon_path") val faviconPath: String? = null,
  @SerialName("created_at_epoch") val createdAtEpoch: Long = 0L,
)

@Keep
@Immutable
@Serializable
data class AppSettingsDto(
  @SerialName("default_download_dir")
  val defaultDownloadDir: String = "/storage/emulated/0/Download/One for all",
  @SerialName("default_connections") val defaultConnections: Int = 16,
  @SerialName("max_concurrent_downloads") val maxConcurrentDownloads: Int = 3,
  @SerialName("quic_enabled") val quicEnabled: Boolean = true,
  @SerialName("orbot_enabled") val orbotEnabled: Boolean = false,
  @SerialName("orbot_socks_host") val orbotSocksHost: String = "127.0.0.1",
  @SerialName("orbot_socks_port") val orbotSocksPort: Int = 9050,
  @SerialName("orbot_http_port") val orbotHttpPort: Int = 8118,
  @SerialName("active_http_ua") val activeHttpUa: String = "chrome_android",
  @SerialName("active_https_ua") val activeHttpsUa: String = "chrome_android",
  @SerialName("custom_user_agents") val customUserAgents: List<CustomUserAgentDto> = emptyList(),
  @SerialName("auto_checksum_algo") val autoChecksumAlgo: String = "auto",
  @SerialName("piece_size_bytes") val pieceSizeBytes: Long = 0L,
  @SerialName("adaptive_integrity_enabled") val adaptiveIntegrityEnabled: Boolean = true,
  @SerialName("etag_if_range_guard") val etagIfRangeGuard: Boolean = true,
  @SerialName("cross_mirror_failover_repair") val crossMirrorFailoverRepair: Boolean = true,
  @SerialName("post_checksum_enabled") val postChecksumEnabled: Boolean = true,
  @SerialName("post_checksum_algo") val postChecksumAlgo: String = "auto",
  @SerialName("post_checksum_auto_repair") val postChecksumAutoRepair: Boolean = true,
  @SerialName("post_checksum_max_repair_attempts") val postChecksumMaxRepairAttempts: Int = 2,
  @SerialName("post_checksum_always_compute_blake3")
  val postChecksumAlwaysComputeBlake3: Boolean = true,
  @SerialName("aria2_enabled") val aria2Enabled: Boolean = true,
  @SerialName("yt_dlp_enabled") val ytDlpEnabled: Boolean = true,
  @SerialName("ed2k_enabled") val ed2kEnabled: Boolean = true,
  @SerialName("adblock_global_enabled") val adblockGlobalEnabled: Boolean = true,
  @SerialName("adblock_disabled_domains") val adblockDisabledDomains: List<String> = emptyList(),
  @SerialName("torrent_tracker_subscriptions")
  val torrentTrackerSubscriptions: List<TrackerSubscriptionDto> = emptyList(),
  @SerialName("custom_trackers") val customTrackers: List<String> = emptyList(),
  val favorites: List<BrowserFavoriteDto> = emptyList(),
  @SerialName("continue_downloads_screen_off") val continueDownloadsScreenOff: Boolean = true,
)

@Keep
@Immutable
@Serializable
data class EnqueueDownloadRequestDto(
  val url: String,
  @SerialName("audio_url") val audioUrl: String? = null,
  @SerialName("paired_audio_url") val pairedAudioUrl: String? = null,
  @SerialName("file_name") val fileName: String? = null,
  @SerialName("dest_dir") val destDir: String? = null,
  val protocol: String = "http",
  @SerialName("mime_type") val mimeType: String? = null,
  @SerialName("original_ext") val originalExt: String? = null,
  @SerialName("video_id") val videoId: String? = null,
  @SerialName("max_connections") val maxConnections: Int? = null,
  @SerialName("custom_headers") val customHeaders: Map<String, String> = emptyMap(),
  @SerialName("required_headers") val requiredHeaders: Map<String, String> = emptyMap(),
  @SerialName("expected_checksum") val expectedChecksum: String? = null,
  @SerialName("expected_checksum_algo") val expectedChecksumAlgo: String = "none",
  @SerialName("torrent_base64") val torrentBase64: String? = null,
  @SerialName("blake3_root_hex") val blake3RootHex: String? = null,
  @SerialName("bao_outboard_base64") val baoOutboardBase64: String? = null,
  @SerialName("bt_v2_pieces_root_hex") val btV2PiecesRootHex: String? = null,
  @SerialName("bt_v2_leaf_hashes_hex") val btV2LeafHashesHex: List<String> = emptyList(),
  @SerialName("aich_root_hash") val aichRootHash: String? = null,
  val mirrors: List<String> = emptyList(),
  @SerialName("known_total_bytes") val knownTotalBytes: Long? = null,
  @SerialName("known_supports_range") val knownSupportsRange: Boolean? = null,
  val etag: String? = null,
  @SerialName("last_modified") val lastModified: String? = null,
  @SerialName("yt_video_format_id") val ytVideoFormatId: String? = null,
  @SerialName("yt_audio_format_id") val ytAudioFormatId: String? = null,
  @SerialName("yt_webpage_url") val ytWebpageUrl: String? = null,
  @SerialName("http_headers_json") val httpHeadersJson: String? = null,
)

@Keep
@Immutable
@Serializable
data class TrackerRefreshSummaryDto(
  val subscriptions: List<TrackerSubscriptionDto> = emptyList(),
  @SerialName("custom_trackers") val customTrackers: List<String> = emptyList(),
  @SerialName("total_unique_trackers") val totalUniqueTrackers: Int = 0,
  @SerialName("updated_at_epoch") val updatedAtEpoch: Long = 0L,
)

@Keep
@Immutable
@Serializable
data class CosmeticPayloadDto(
  val enabled: Boolean = false,
  @SerialName("hide_selectors") val hideSelectors: List<String> = emptyList(),
  @SerialName("injected_script") val injectedScript: String = "",
  val exceptions: List<String> = emptyList(),
  val generichide: Boolean = false,
)

@Keep
@Immutable
@Serializable
data class MediaStreamFormatDto(
  val itag: Int? = null,
  @SerialName("video_format_id") val videoFormatId: String? = null,
  @SerialName("audio_format_id") val audioFormatId: String? = null,
  val url: String = "",
  @SerialName("video_url") val videoUrl: String? = null,
  @SerialName("audio_url") val audioUrl: String? = null,
  @SerialName("paired_audio_url") val pairedAudioUrl: String? = null,
  @SerialName("paired_audio_mime") val pairedAudioMime: String? = null,
  @SerialName("paired_audio_bytes") val pairedAudioBytes: Long = 0L,
  @SerialName("mime_type") val mimeType: String = "",
  val container: String = "",
  @SerialName("container_ext") val containerExt: String = "",
  val extension: String = "",
  @SerialName("quality_label") val qualityLabel: String = "",
  val width: Int? = null,
  val height: Int? = null,
  val fps: Int? = null,
  @SerialName("bitrate_bps") val bitrateBps: Long = 0L,
  @SerialName("content_length_bytes") val contentLengthBytes: Long = 0L,
  @SerialName("total_bytes") val totalBytes: Long = 0L,
  @SerialName("size_mb") val sizeMb: Double = 0.0,
  @SerialName("is_progressive") val isProgressive: Boolean = false,
  @SerialName("has_video") val hasVideo: Boolean = false,
  @SerialName("has_audio") val hasAudio: Boolean = false,
  @SerialName("needs_ffmpeg_mux") val needsFfmpegMux: Boolean = false,
  @SerialName("is_hls") val isHls: Boolean = false,
  val protocol: String = "http",
  val codec: String? = null,
  @SerialName("required_headers") val requiredHeaders: Map<String, String> = emptyMap(),
  @SerialName("http_headers_json") val httpHeadersJson: String = "",
  @SerialName("webpage_url") val webpageUrl: String? = null,
  @SerialName("is_capped_fallback") val isCappedFallback: Boolean = false,
  @SerialName("needs_ytdlp_url_resolve") val needsYtdlpUrlResolve: Boolean = false,
)

@Keep
@Immutable
@Serializable
data class MediaFetchResultDto(
  @SerialName("source_url") val sourceUrl: String = "",
  val extractor: String = "",
  @SerialName("video_id") val videoId: String? = null,
  val title: String = "",
  val author: String? = null,
  @SerialName("thumbnail_url") val thumbnailUrl: String? = null,
  @SerialName("duration_secs") val durationSecs: Long = 0L,
  val extension: String = "",
  @SerialName("total_bytes") val totalBytes: Long = 0L,
  @SerialName("progressive_streams") val progressiveStreams: List<MediaStreamFormatDto> = emptyList(),
  @SerialName("adaptive_video_streams")
  val adaptiveVideoStreams: List<MediaStreamFormatDto> = emptyList(),
  @SerialName("adaptive_audio_streams")
  val adaptiveAudioStreams: List<MediaStreamFormatDto> = emptyList(),
  val error: String? = null,
)

@Keep
@Immutable
@Serializable
data class FileBadgeClassificationDto(
  val extension: String = "",
  @SerialName("is_downloadable") val isDownloadable: Boolean = false,
)

@Keep
@Immutable
@Serializable
data class UrlProbeResultDto(
  val ok: Boolean = false,
  @SerialName("is_media_page") val isMediaPage: Boolean = false,
  val title: String = "",
  val filename: String = "",
  @SerialName("base_name") val baseName: String = "",
  val extension: String = "",
  @SerialName("mime_type") val mimeType: String = "",
  @SerialName("total_bytes") val totalBytes: Long = 0L,
  @SerialName("supports_range") val supportsRange: Boolean = false,
  @SerialName("resolved_url") val resolvedUrl: String = "",
  val formats: List<MediaStreamFormatDto> = emptyList(),
  val error: String? = null,
)

typealias DownloadTaskUi = DownloadTaskDto
typealias SegmentUi = SegmentProgressDto
typealias MediaFormatUi = MediaStreamFormatDto

/**
 * Built-in User-Agent keys matching Rust `network.rs::BUILTIN_USER_AGENTS`.
 */
@Immutable
data class BuiltinUserAgentOption(
  val id: String,
  val label: String,
)

val BUILTIN_USER_AGENT_OPTIONS: List<BuiltinUserAgentOption> =
  listOf(
    BuiltinUserAgentOption("chrome_android", "Chrome Android 159"),
    BuiltinUserAgentOption("chrome_desktop", "Chrome Desktop 159"),
    BuiltinUserAgentOption("tor_browser", "Tor Browser"),
    BuiltinUserAgentOption("firefox_android", "Firefox Android 162"),
    BuiltinUserAgentOption("firefox_desktop", "Firefox Desktop 162"),
    BuiltinUserAgentOption("brave", "Brave Android 159"),
    BuiltinUserAgentOption("edge", "Edge Android 159"),
    BuiltinUserAgentOption("safari", "Safari iOS 27.3"),
  )
