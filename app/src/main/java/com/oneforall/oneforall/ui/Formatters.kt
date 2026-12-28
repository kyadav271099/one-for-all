package com.oneforall.oneforall.ui

import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.util.Locale

/**
 * Pure presentation formatters for immutable Rust snapshot values.
 */
object Formatters {
  private const val KB = 1024.0
  private const val MB = 1024.0 * 1024.0
  private const val GB = 1024.0 * 1024.0 * 1024.0

  private val TIMESTAMP_FORMATTER: DateTimeFormatter =
    DateTimeFormatter.ofPattern("yyyy-MM-dd HH:mm:ss", Locale.US)

  fun formatBytes(bytes: Long): String {
    if (bytes <= 0L) return "0 B"
    val d = bytes.toDouble()
    return when {
      d >= GB -> String.format(Locale.US, "%.2f GB", d / GB)
      d >= MB -> String.format(Locale.US, "%.2f MB", d / MB)
      d >= KB -> String.format(Locale.US, "%.1f KB", d / KB)
      else -> "$bytes B"
    }
  }

  /**
   * Formats exact downloaded amounts in MB or GB for per-connection statistics rows.
   */
  fun formatMegabytesOrGigabytes(bytes: Long): String {
    val clamped = bytes.coerceAtLeast(0L).toDouble()
    return if (clamped >= GB) {
      String.format(Locale.US, "%.2f GB", clamped / GB)
    } else {
      String.format(Locale.US, "%.2f MB", clamped / MB)
    }
  }

  fun formatSpeed(bytesPerSec: Long): String {
    if (bytesPerSec <= 0L) return "0 B/s"
    return when {
      bytesPerSec >= 1_073_741_824L ->
        String.format(Locale.US, "%.2f GB/s", bytesPerSec.toDouble() / GB)
      bytesPerSec >= 1_048_576L ->
        String.format(Locale.US, "%.2f MB/s", bytesPerSec.toDouble() / MB)
      bytesPerSec >= 1_024L ->
        String.format(Locale.US, "%.1f KB/s", bytesPerSec.toDouble() / KB)
      else -> "$bytesPerSec B/s"
    }
  }

  fun formatDuration(seconds: Long): String {
    val total = seconds.coerceAtLeast(0L)
    val hrs = total / 3600L
    val mins = (total % 3600L) / 60L
    val secs = total % 60L
    return if (hrs > 0L) {
      String.format(Locale.US, "%dh %02dm %02ds", hrs, mins, secs)
    } else if (mins > 0L) {
      String.format(Locale.US, "%dm %02ds", mins, secs)
    } else {
      String.format(Locale.US, "%ds", secs)
    }
  }

  fun formatEpochTimestamp(epochSecs: Long?): String {
    if (epochSecs == null || epochSecs <= 0L) return "—"
    return TIMESTAMP_FORMATTER.format(
      Instant.ofEpochSecond(epochSecs).atZone(ZoneId.systemDefault())
    )
  }

  fun formatProtocolLabel(protocol: String): String =
    when (protocol.lowercase(Locale.US)) {
      "http" -> "HTTP / QUIC"
      "youtube" -> "YouTube"
      "torrent" -> "BitTorrent"
      "aria2" -> "aria2"
      "ed2k" -> "eD2k"
      else -> protocol.uppercase(Locale.US)
    }

  fun formatStatusLabel(status: String): String =
    when (status.lowercase(Locale.US)) {
      "downloading" -> "Downloading"
      "paused" -> "Paused"
      "completed" -> "Completed"
      "failed" -> "Failed"
      "verifying" -> "Verifying"
      "muxing", "muxing_ready" -> "Merging"
      "active" -> "Active"
      "connecting" -> "Connecting"
      "stolen" -> "Work-Stolen"
      "retrying" -> "Retrying"
      "idle" -> "Idle"
      else -> status.replaceFirstChar { it.uppercase() }
    }

  /**
   * Formats exact power-of-two / protocol block sizes (16 KiB, 180 KiB, 256 KiB, 1 MiB, 2 MiB).
   */
  fun formatBinaryBlockSize(bytes: Long): String {
    if (bytes <= 0L) return "Adaptive"
    val mib = 1024L * 1024L
    val kib = 1024L
    return when {
      bytes >= mib && bytes % mib == 0L -> "${bytes / mib} MiB"
      bytes >= mib -> String.format(Locale.US, "%.1f MiB", bytes.toDouble() / mib.toDouble())
      bytes >= kib && bytes % kib == 0L -> "${bytes / kib} KiB"
      bytes >= kib -> String.format(Locale.US, "%.1f KiB", bytes.toDouble() / kib.toDouble())
      else -> "$bytes B"
    }
  }

  /**
   * Maps Rust `IntegrityTelemetry.tier_id` to concise Material 3 badge labels.
   */
  fun formatNegotiatedProtocolBadge(tierId: String, fallbackName: String): String =
    when (tierId.lowercase(Locale.US)) {
      "tier1_blake3_bao" -> "BLAKE3 Bao · 16 KiB Merkle"
      "tier1_bt_v2_merkle" -> "BitTorrent v2 · 16 KiB"
      "tier2_ed2k_aich" -> "eD2k AICH · 180 KiB"
      "tier3_metalink4_cloud" -> "Metalink4 · Multi-Mirror"
      "tier4_http_composable" -> "HTTP RFC 9530 + HW CRC32C"
      else -> fallbackName.ifBlank { "HTTP RFC 9530 + HW CRC32C" }
    }

  /**
   * Formats Rust `PostChecksumReport.algorithm_used` for Material 3 display badges.
   */
  fun formatChecksumAlgorithmLabel(algo: String, zeroReread: Boolean = false): String =
    when (algo.lowercase(Locale.US)) {
      "crc32c" -> if (zeroReread) "CRC32C (0ms In-Flight)" else "CRC32C (HW Castagnoli)"
      "blake3" -> "BLAKE3 (NEON)"
      "sha256" -> "SHA-256"
      "sha512" -> "SHA-512"
      "sha1" -> "SHA-1"
      "md5" -> "MD5"
      "crc32" -> "CRC32"
      "auto" -> "Auto"
      "none" -> "Disabled"
      else -> algo.uppercase(Locale.US)
    }

  /**
   * Formats verification latency and throughput from Rust `PostChecksumReport`.
   */
  fun formatVerificationSpeedSummary(
    timeMs: Long,
    throughputMbps: Double,
    zeroReread: Boolean,
  ): String {
    if (zeroReread) {
      return if (timeMs <= 0L) "Verified in <1 ms · 0-Re-Read" else "Verified in $timeMs ms · 0-Re-Read"
    }
    val timePart =
      if (timeMs >= 1000L) {
        String.format(Locale.US, "%.2f s", timeMs / 1000.0)
      } else {
        "$timeMs ms"
      }
    return if (throughputMbps >= 1.0) {
      val speedPart = String.format(Locale.US, "%,.0f MB/s", throughputMbps)
      "Verified in $timePart · $speedPart"
    } else {
      "Verified in $timePart"
    }
  }

  /**
   * Maps Rust 3-stage auto-repair identifiers to human-readable labels.
   */
  fun formatRepairStageLabel(stage: String?): String =
    when (stage?.lowercase(Locale.US)) {
      "stage1_pinpoint_tree" -> "Pinpoint Merkle / Piece Repair"
      "stage2_risk_scored_segments" -> "Risk-Scored Segment Repair"
      "stage3_delta_probe_bisection" -> "Delta-Probe Bisection"
      else -> "Auto-Repair"
    }

  /**
   * Lightweight visual hint for optional checksum input fields (purely cosmetic UI feedback;
   * actual parsing and validation are delegated exclusively to Rust).
   */
  fun hintChecksumFormatLabel(rawInput: String): String? {
    val trimmed = rawInput.trim()
    if (trimmed.isEmpty()) return null
    val lower = trimmed.lowercase(Locale.US)
    val prefix = lower.substringBefore(':', "").ifEmpty { lower.substringBefore('=', "") }
    when (prefix) {
      "blake3", "b3" -> return "BLAKE3"
      "sha256", "sha-256" -> return "SHA-256"
      "sha512", "sha-512" -> return "SHA-512"
      "sha1", "sha-1" -> return "SHA-1"
      "md5" -> return "MD5"
      "crc32c", "crc-32c" -> return "CRC32C"
      "crc32", "crc-32" -> return "CRC32"
    }
    val hexLen = trimmed.filterNot(Char::isWhitespace).length
    return when (hexLen) {
      8 -> "CRC32 / CRC32C"
      32 -> "MD5"
      40 -> "SHA-1"
      64 -> "SHA-256 / BLAKE3"
      128 -> "SHA-512"
      else -> "Auto-detect in Rust"
    }
  }

  private val COMPOUND_EXTENSIONS = listOf(".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst")

  /**
   * Splits a filename into `(baseName, lockedExtension)` while preserving compound archive
   * extensions (`.tar.gz`, `.tar.xz`, `.tar.bz2`, `.tar.zst`) and standard extensions
   * (`.mp4`, `.webm`, `.m4a`, `.apk`, `.zip`, `.pdf`, etc.) with a leading dot.
   */
  fun splitFilenameAndExtension(name: String): Pair<String, String> {
    val fileOnly = name.trim().substringAfterLast('/').substringAfterLast('\\').trim()
    if (fileOnly.isEmpty()) return "" to ""
    val lower = fileOnly.lowercase(Locale.US)
    for (compound in COMPOUND_EXTENSIONS) {
      if (lower.endsWith(compound) && fileOnly.length > compound.length) {
        val base = fileOnly.substring(0, fileOnly.length - compound.length)
        return base to compound
      }
    }
    val dotIdx = fileOnly.lastIndexOf('.')
    if (dotIdx > 0 && dotIdx < fileOnly.length - 1) {
      val rawExt = fileOnly.substring(dotIdx + 1)
      if (rawExt.length in 1..10 && rawExt.all { it.isLetterOrDigit() }) {
        return fileOnly.substring(0, dotIdx) to ".${rawExt.lowercase(Locale.US)}"
      }
    }
    return fileOnly to ""
  }

  fun combineFilenameWithLockedExtension(baseName: String, lockedExtension: String): String {
    val cleanExt =
      lockedExtension.trim().let { ext ->
        when {
          ext.isEmpty() -> ""
          ext.startsWith('.') -> ext.lowercase(Locale.US)
          else -> ".${ext.lowercase(Locale.US)}"
        }
      }
    val cleanBase = baseName.trim().trimEnd('.')
    if (cleanExt.isEmpty()) return cleanBase
    if (cleanBase.isEmpty()) return "download$cleanExt"
    if (cleanBase.endsWith(cleanExt, ignoreCase = true) && cleanBase.length > cleanExt.length) {
      return cleanBase
    }
    return "$cleanBase$cleanExt"
  }

  private val GENERIC_MIME_SUBTYPES =
    setOf("octet-stream", "force-download", "download", "unknown", "binary")

  /**
   * Normalizes a raw extension string into a clean dot-prefixed lowercase token (e.g., `".mkv"`,
   * `".mp4"`, `".jpg"`, `".tar.gz"`), returning `null` if blank or invalid.
   */
  fun normalizeDotExtension(raw: String?): String? {
    val cleaned = raw?.trim()?.lowercase(Locale.US)?.trimStart('.').orEmpty()
    if (cleaned.isEmpty() || cleaned.length > 12) return null
    if (!cleaned.all { it.isLetterOrDigit() || it == '.' }) return null
    if (cleaned.startsWith('.') || cleaned.endsWith('.')) return null
    return ".$cleaned"
  }

  /**
   * Resolves the canonical dot-prefixed container extension (e.g., `".mp4"`, `".webm"`, `".m4a"`)
   * for a Rust-provided [com.oneforall.oneforall.nativebridge.MediaStreamFormatDto].
   */
  fun resolveFormatDotExtension(
    format: com.oneforall.oneforall.nativebridge.MediaStreamFormatDto,
  ): String {
    normalizeDotExtension(format.extension)?.let { return it }
    normalizeDotExtension(
      format.containerExt.takeUnless {
        it.equals("m3u8", ignoreCase = true) || it.equals("m3u", ignoreCase = true)
      }
    )?.let { return it }
    normalizeDotExtension(
      format.container.takeUnless {
        it.equals("m3u8", ignoreCase = true) || it.equals("m3u", ignoreCase = true)
      }
    )?.let { return it }
    return if (format.hasVideo) ".mp4" else ".m4a"
  }

  /**
   * Resolves the clean file format chip label (e.g., `".MP4"`, `".MKV"`, `".JPG"`, `".ZIP"`) for
   * the Download Link bottom sheet, never displaying generic `"OCTET-STREAM"`.
   */
  fun resolveDownloadFormatChip(
    selectedFormat: com.oneforall.oneforall.nativebridge.MediaStreamFormatDto?,
    lockedExt: String,
    probeExtension: String?,
    probeFilename: String?,
    probeMimeType: String?,
  ): String? {
    if (selectedFormat != null) {
      return resolveFormatDotExtension(selectedFormat).uppercase(Locale.US)
    }
    normalizeDotExtension(lockedExt)?.let { return it.uppercase(Locale.US) }
    normalizeDotExtension(probeExtension)?.let { return it.uppercase(Locale.US) }
    normalizeDotExtension(splitFilenameAndExtension(probeFilename.orEmpty()).second)?.let {
      return it.uppercase(Locale.US)
    }
    val subtype =
      probeMimeType
        ?.substringAfter('/', "")
        ?.substringBefore(';')
        ?.trim()
        ?.lowercase(Locale.US)
        .orEmpty()
    if (subtype.isEmpty() || subtype in GENERIC_MIME_SUBTYPES) {
      return null
    }
    val mapped =
      when (subtype) {
        "jpeg" -> ".jpg"
        "x-matroska" -> ".mkv"
        "quicktime" -> ".mov"
        "vnd.android.package-archive" -> ".apk"
        "x-7z-compressed" -> ".7z"
        "x-rar-compressed", "vnd.rar" -> ".rar"
        "x-gzip" -> ".gz"
        "svg+xml" -> ".svg"
        else -> normalizeDotExtension(subtype.removePrefix("x-"))
      }
    return mapped?.uppercase(Locale.US)
  }

  /**
   * Formats raw codec strings returned by Rust (e.g. `av01.0.08M.08`, `vp09.00.41.08`,
   * `avc1.640028`, `mp4a.40.2`, `opus`) into crisp Material 3 chip labels (`AV1`, `VP9`,
   * `H.264`, `AAC`, `Opus`).
   */
  fun formatCodecDisplayBadge(rawCodec: String?, isAudio: Boolean = false): String? {
    val cleaned = rawCodec?.trim().orEmpty()
    if (cleaned.isEmpty() || cleaned.equals("none", ignoreCase = true) || cleaned.equals("unknown", ignoreCase = true)) {
      return null
    }
    val lower = cleaned.lowercase(Locale.US)
    return when {
      lower.startsWith("av01") || lower.startsWith("av1") -> "AV1"
      lower.startsWith("vp09") || lower.startsWith("vp9") -> "VP9"
      lower.startsWith("vp08") || lower.startsWith("vp8") -> "VP8"
      lower.startsWith("avc1") || lower.startsWith("avc3") || lower.contains("h264") || lower.contains("h.264") -> "H.264"
      lower.startsWith("hev1") || lower.startsWith("hvc1") || lower.contains("hevc") || lower.contains("h265") -> "HEVC"
      lower.startsWith("mp4a") || lower.startsWith("aac") -> "AAC"
      lower.startsWith("opus") -> "Opus"
      lower.startsWith("vorbis") -> "Vorbis"
      lower.startsWith("mp3") -> "MP3"
      lower.startsWith("flac") -> "FLAC"
      isAudio && lower.contains("m4a") -> "AAC"
      else -> cleaned.substringBefore('.').uppercase(Locale.US).take(10)
    }
  }

  private val FILENAME_TAG_CLEAN_REGEX = Regex("""[^A-Za-z0-9]+""")

  private val REDUNDANT_FILENAME_TAGS =
    setOf(
      "direct",
      "direct_stream",
      "direct_file",
      "direct_video",
      "direct_download",
      "hls",
      "hls_stream",
      "dash",
      "dash_stream",
      "stream",
      "video",
      "media",
      "unknown",
      "default",
      "original",
      "best",
    )

  /**
   * Produces a clean, filesystem-safe quality suffix tag (`2160p`, `1440p`, `1080p60`, `1080p`,
   * `720p`, `480p`, `360p`, `audio_m4a`, `audio_opus`) for default YouTube/media filenames.
   * Omits redundant technical labels such as `direct` or `hls_stream`.
   */
  fun buildQualityFilenameTag(
    format: com.oneforall.oneforall.nativebridge.MediaStreamFormatDto?,
  ): String {
    if (format == null) return ""
    val isAudioOnly = !format.hasVideo && format.hasAudio
    if (isAudioOnly) {
      val ext = resolveFormatDotExtension(format).trimStart('.').lowercase(Locale.US)
      val codecLower = format.codec?.lowercase(Locale.US).orEmpty()
      return when {
        codecLower.contains("opus") -> "audio_opus"
        ext == "m4a" || codecLower.startsWith("mp4a") || codecLower.contains("aac") -> "audio_m4a"
        ext.isNotEmpty() -> "audio_$ext"
        else -> "audio"
      }
    }
    val height = format.height ?: 0
    if (height > 0) {
      val fps = format.fps ?: 0
      return if (fps >= 48) "${height}p${fps}" else "${height}p"
    }
    val rawLabel = format.qualityLabel.substringBefore('·').substringBefore('•').trim()
    val slug = rawLabel
      .replace(FILENAME_TAG_CLEAN_REGEX, "_")
      .trim('_')
      .lowercase(Locale.US)
      .take(20)
    return if (slug.isEmpty() || slug in REDUNDANT_FILENAME_TAGS) "" else slug
  }
}

fun splitFilenameAndExtension(name: String): Pair<String, String> =
  Formatters.splitFilenameAndExtension(name)
