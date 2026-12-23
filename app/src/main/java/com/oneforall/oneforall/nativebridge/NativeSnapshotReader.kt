package com.oneforall.oneforall.nativebridge

import androidx.compose.runtime.Immutable
import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.math.max
import kotlin.math.min

/**
 * Immutable decoded task record matching Rust `segment_engine.rs::write_downloads_snapshot_direct`.
 */
@Immutable
data class BinaryTaskRecord(
  val id: String,
  val name: String,
  val finalPath: String,
  val url: String,
  val errorMessage: String?,
  val status: String,
  val protocol: String,
  val activeConnections: Int,
  val downloadedBytes: Long,
  val totalBytes: Long,
  val speedBps: Long,
  val etaSeconds: Long?,
  val createdAtEpoch: Long,
  val isHiddenChild: Boolean,
  val isMuxing: Boolean,
)

/**
 * Immutable decoded frame header + task records returned from the persistent off-heap buffer.
 */
@Immutable
data class BinarySnapshotFrame(
  val initialized: Boolean,
  val contendedRetry: Boolean,
  val versionSeq: Long,
  val tasks: List<BinaryTaskRecord>,
)

/**
 * Zero-GC reusable off-heap [ByteBuffer] decoder for Rust's little-endian binary download snapshot
 * (`magic = 0x4F464131`, `format_version = 1`).
 *
 * - Allocates a single persistent `64 KiB` direct buffer (grows smoothly on `-requiredCapacity`,
 *   capped at `8 MiB`).
 * - Gates every tick on `NativeRustBridge.safeGetDownloadsVersion()`: when unchanged, returns `null`
 *   immediately with zero bytes copied, zero allocations, and zero Compose recompositions.
 * - Reuses a single UTF-8 scratch [ByteArray] across every string field in the snapshot.
 */
class NativeSnapshotReader(
  initialCapacityBytes: Int = INITIAL_CAPACITY_BYTES,
) {
  private val lock = Any()
  private var directBuffer: ByteBuffer = allocateLittleEndianDirect(initialCapacityBytes)
  private var scratchBytes: ByteArray = ByteArray(INITIAL_SCRATCH_BYTES)

  @Volatile
  var lastSeenVersion: Long = -1L
    private set

  fun markVersionSeen(version: Long) {
    if (version > 0L) {
      lastSeenVersion = version
    }
  }

  fun resetVersion() {
    lastSeenVersion = -1L
  }

  /**
   * Checks the lock-free Rust downloads version counter and decodes the binary snapshot only when
   * it changed since [lastSeenVersion]. Returns `null` immediately when idle.
   */
  fun readIfChanged(knownVersion: Long = NativeRustBridge.safeGetDownloadsVersion()): BinarySnapshotFrame? {
    if (knownVersion <= 0L) return null
    if (knownVersion == lastSeenVersion) return null

    synchronized(lock) {
      if (knownVersion == lastSeenVersion) return null

      var attempts = 0
      while (attempts < MAX_ATTEMPTS) {
        attempts++
        directBuffer.clear()
        val result = NativeRustBridge.safeWriteDownloadsSnapshotDirect(directBuffer)
        if (result < 0) {
          val required = -result
          if (result == -1 || required <= directBuffer.capacity() || required > MAX_CAPACITY_BYTES) {
            return null
          }
          val nextCap = min(MAX_CAPACITY_BYTES, max(required, directBuffer.capacity() * 2))
          directBuffer = allocateLittleEndianDirect(nextCap)
          continue
        }
        if (result < HEADER_SIZE_BYTES) {
          return null
        }

        directBuffer.position(0)
        directBuffer.limit(result)
        val frame = decodeBufferLocked(directBuffer) ?: return null
        if (frame.contendedRetry) {
          if (attempts < MAX_ATTEMPTS) continue
          return frame
        }
        if (frame.versionSeq > 0L) {
          lastSeenVersion = frame.versionSeq
        } else {
          lastSeenVersion = knownVersion
        }
        return frame
      }
      return null
    }
  }

  /**
   * Decodes a little-endian binary snapshot directly from [buffer] (`position`..`limit`).
   * Exposed as `internal` so JVM unit tests can validate byte-for-byte parity with Rust.
   */
  internal fun decodeFromBuffer(buffer: ByteBuffer): BinarySnapshotFrame? =
    synchronized(lock) {
      decodeBufferLocked(buffer)
    }

  private fun decodeBufferLocked(buffer: ByteBuffer): BinarySnapshotFrame? {
    val startPos = buffer.position()
    if (buffer.remaining() < HEADER_SIZE_BYTES) return null
    buffer.order(ByteOrder.LITTLE_ENDIAN)

    val magic = buffer.int
    val formatVersion = buffer.short.toInt() and 0xFFFF
    val flags = buffer.short.toInt() and 0xFFFF
    val versionSeq = buffer.long
    val taskCount = buffer.int

    if (magic != SNAPSHOT_MAGIC || formatVersion != SNAPSHOT_FORMAT_VERSION) {
      buffer.position(startPos)
      return null
    }
    if (taskCount < 0 || taskCount > MAX_TASKS_SANITY) {
      return null
    }

    val initialized = (flags and FLAG_ENGINE_INITIALIZED) != 0
    val contendedRetry = (flags and FLAG_CONTENDED_RETRY) != 0
    if (taskCount == 0) {
      return BinarySnapshotFrame(
        initialized = initialized,
        contendedRetry = contendedRetry,
        versionSeq = versionSeq,
        tasks = emptyList(),
      )
    }

    val records = ArrayList<BinaryTaskRecord>(taskCount)
    for (i in 0 until taskCount) {
      if (buffer.remaining() < FIXED_TASK_BYTES) return null
      val statusCode = buffer.get().toInt() and 0xFF
      val protocolCode = buffer.get().toInt() and 0xFF
      val activeConns = buffer.short.toInt() and 0xFFFF
      val downloadedBytes = buffer.long
      val totalBytes = buffer.long
      val speedBps = buffer.long
      val etaRaw = buffer.long
      val createdAtMs = buffer.long
      val isHiddenChild = (buffer.get().toInt() and 0xFF) != 0
      val isMuxing = (buffer.get().toInt() and 0xFF) != 0

      val id = readUtf8U16(buffer) ?: return null
      val fileName = readUtf8U16(buffer) ?: return null
      val finalPath = readUtf8U16(buffer) ?: return null
      val url = readUtf8U16(buffer) ?: return null
      val errorRaw = readUtf8U16(buffer) ?: return null

      records.add(
        BinaryTaskRecord(
          id = id,
          name = fileName,
          finalPath = finalPath,
          url = url,
          errorMessage = errorRaw.ifEmpty { null },
          status = decodeStatus(statusCode, isMuxing),
          protocol = decodeProtocol(protocolCode),
          activeConnections = activeConns,
          downloadedBytes = downloadedBytes,
          totalBytes = totalBytes,
          speedBps = speedBps,
          etaSeconds = if (etaRaw >= 0L) etaRaw else null,
          createdAtEpoch = if (createdAtMs > 0L) createdAtMs / 1000L else 0L,
          isHiddenChild = isHiddenChild,
          isMuxing = isMuxing,
        )
      )
    }

    return BinarySnapshotFrame(
      initialized = initialized,
      contendedRetry = contendedRetry,
      versionSeq = versionSeq,
      tasks = records,
    )
  }

  private fun readUtf8U16(buffer: ByteBuffer): String? {
    if (buffer.remaining() < 2) return null
    val len = buffer.short.toInt() and 0xFFFF
    if (len == 0) return ""
    if (buffer.remaining() < len) return null
    if (len > scratchBytes.size) {
      scratchBytes = ByteArray(max(len, scratchBytes.size * 2))
    }
    buffer.get(scratchBytes, 0, len)
    return String(scratchBytes, 0, len, Charsets.UTF_8)
  }

  /**
   * Merges a binary progress frame into [current] without JSON parsing when the task set,
   * order, status, and mux flags are unchanged. Returns `null` when a structural change requires
   * a full snapshot fetch (to refresh `pendingMux`, checksums, segments, or settings).
   */
  fun tryMergeIntoSnapshot(
    current: EngineSnapshotDto,
    frame: BinarySnapshotFrame,
  ): EngineSnapshotDto? {
    val existingTasks = current.tasks
    if (existingTasks.size != frame.tasks.size) return null
    if (current.initialized != frame.initialized) return null

    var anyChanged = false
    var activeCount = 0
    var totalSpeed = 0L
    val updatedTasks = ArrayList<DownloadTaskDto>(existingTasks.size)

    for (i in existingTasks.indices) {
      val prev = existingTasks[i]
      val rec = frame.tasks[i]
      if (prev.id != rec.id) return null
      if (prev.status != rec.status) return null
      if (prev.isMuxing != rec.isMuxing) return null
      if (prev.protocol != rec.protocol) return null

      val taskChanged =
        prev.downloadedBytes != rec.downloadedBytes ||
          prev.totalBytes != rec.totalBytes ||
          prev.speedBps != rec.speedBps ||
          prev.etaSeconds != rec.etaSeconds ||
          prev.errorMessage != rec.errorMessage ||
          prev.name != rec.name ||
          prev.finalPath != rec.finalPath

      val merged =
        if (taskChanged) {
          anyChanged = true
          prev.copy(
            name = rec.name,
            finalPath = rec.finalPath,
            errorMessage = rec.errorMessage,
            downloadedBytes = rec.downloadedBytes,
            totalBytes = rec.totalBytes,
            speedBps = rec.speedBps,
            etaSeconds = rec.etaSeconds,
          )
        } else {
          prev
        }

      if (merged.isActive) {
        activeCount++
        if (!merged.isMuxing && merged.speedBps > 0L) {
          totalSpeed += merged.speedBps
        }
      }
      updatedTasks.add(merged)
    }

    if (!anyChanged && current.activeDownloads == activeCount && current.totalSpeedBps == totalSpeed) {
      return current
    }

    return current.copy(
      initialized = frame.initialized,
      activeDownloads = activeCount,
      totalSpeedBps = totalSpeed,
      tasks = updatedTasks,
    )
  }

  companion object {
    const val SNAPSHOT_MAGIC: Int = 0x4F46_4131
    const val SNAPSHOT_FORMAT_VERSION: Int = 1
    const val HEADER_SIZE_BYTES: Int = 20
    const val FIXED_TASK_BYTES: Int = 46 // u8+u8+u16+5*i64+u8+u8 = 1+1+2+40+1+1 = 46
    const val FLAG_ENGINE_INITIALIZED: Int = 1
    const val FLAG_CONTENDED_RETRY: Int = 2

    private const val INITIAL_CAPACITY_BYTES: Int = 64 * 1024
    private const val MAX_CAPACITY_BYTES: Int = 8 * 1024 * 1024
    private const val INITIAL_SCRATCH_BYTES: Int = 4 * 1024
    private const val MAX_TASKS_SANITY: Int = 50_000
    private const val MAX_ATTEMPTS: Int = 3

    private fun allocateLittleEndianDirect(capacity: Int): ByteBuffer =
      ByteBuffer.allocateDirect(capacity.coerceIn(HEADER_SIZE_BYTES, MAX_CAPACITY_BYTES))
        .order(ByteOrder.LITTLE_ENDIAN)

    private fun decodeStatus(code: Int, isMuxing: Boolean): String =
      if (isMuxing && code != 2 && code != 3) {
        "muxing"
      } else {
        when (code) {
          0 -> "downloading"
          1 -> "paused"
          2 -> "completed"
          3 -> "failed"
          4 -> "verifying"
          else -> "downloading"
        }
      }

    private fun decodeProtocol(code: Int): String =
      when (code) {
        0 -> "http"
        1 -> "hls"
        2 -> "youtube"
        3 -> "torrent"
        4 -> "aria2"
        5 -> "ed2k"
        else -> "http"
      }
  }
}
