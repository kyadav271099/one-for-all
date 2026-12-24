package com.oneforall.oneforall.nativebridge

import android.util.Log
import androidx.annotation.Keep

/**
 * Thin JNI declaration surface for `liboneforall_cpp.so` (C++20 NDK layer:
 * POSIX `fallocate`/`ftruncate` pre-allocation, lock-free `pwrite64`/`pread64`,
 * hardware-accelerated CRC32/CRC32C/MD5/SHA-1/SHA-256 hashing, and `aria2c`/`ffmpeg`/`yt-dlp`
 * subprocess supervision).
 *
 * Cold-start invariant: zero `System.loadLibrary` calls run in static `<clinit>`.
 * Libraries are loaded lazily on `Dispatchers.IO` via [ensureLoaded] in exact dependency order:
 * `c++_shared` -> `oneforall_cpp`.
 */
@Keep
object NativeCppBridge {
  private const val TAG = "NativeCppBridge"

  const val HASH_CRC32: Int = 0
  const val HASH_MD5: Int = 1
  const val HASH_SHA1: Int = 2
  const val HASH_SHA256: Int = 3
  const val HASH_CRC32C: Int = 4
  const val HASH_BLAKE3: Int = 5
  const val HASH_SHA512: Int = 6

  private val loadLock = Any()

  @Volatile
  private var loadAttempted: Boolean = false

  @Volatile
  var isLoaded: Boolean = false
    private set

  /**
   * Idempotently loads `libc++_shared.so` and `liboneforall_cpp.so`.
   * Must be invoked from a background (`Dispatchers.IO`) thread.
   */
  fun ensureLoaded(): Boolean {
    if (loadAttempted) return isLoaded
    synchronized(loadLock) {
      if (loadAttempted) return isLoaded
      runCatching { System.loadLibrary("c++_shared") }
        .onFailure { runCatching { Log.w(TAG, "c++_shared load skipped: ${it.message}") } }
      isLoaded =
        runCatching {
          System.loadLibrary("oneforall_cpp")
          true
        }.onFailure { runCatching { Log.w(TAG, "liboneforall_cpp unavailable: ${it.message}") } }
          .getOrDefault(false)
      loadAttempted = true
      return isLoaded
    }
  }

  @JvmStatic external fun nativePreallocateFile(path: String, totalBytes: Long): Long

  @JvmStatic
  external fun nativeAttachFdPreallocate(
    rawFd: Int,
    takeOwnership: Boolean,
    totalBytes: Long,
  ): Long

  @JvmStatic
  external fun nativePwriteOffset(
    handleId: Long,
    offset: Long,
    data: ByteArray,
    dataOffset: Int,
    length: Int,
  ): Long

  @JvmStatic
  external fun nativePreadOffset(
    handleId: Long,
    offset: Long,
    buffer: ByteArray,
    bufferOffset: Int,
    length: Int,
  ): Long

  @JvmStatic external fun nativeFsyncFile(handleId: Long): Int

  @JvmStatic external fun nativeCloseFile(handleId: Long): Int

  @JvmStatic
  external fun nativeHashHandleRange(
    handleId: Long,
    offset: Long,
    length: Long,
    algorithm: Int,
  ): String?

  @JvmStatic
  external fun nativeHashFile(
    path: String,
    offset: Long,
    length: Long,
    algorithm: Int,
  ): String?

  @JvmStatic
  external fun nativeMmapStreamHash(
    path: String,
    offset: Long,
    length: Long,
    algorithm: Int,
  ): String?

  @JvmStatic
  external fun nativeVerifyFileChecksum(
    path: String,
    algorithm: Int,
    expectedHex: String,
  ): Boolean

  @JvmStatic
  external fun nativeCrc32cBuffer(
    data: ByteArray,
    dataOffset: Int,
    length: Int,
    initialCrc: Int,
  ): Int

  @JvmStatic
  external fun nativeCrc32cCombine(
    crc1: Int,
    crc2: Int,
    len2: Long,
  ): Int

  @JvmStatic
  external fun nativeSpawnTool(
    executable: String,
    args: Array<String>,
    workingDir: String?,
    useOrbotProxy: Boolean,
    orbotSocksPort: Int,
    orbotHttpPort: Int,
  ): Long

  @JvmStatic external fun nativePollToolOutput(procId: Long, maxBytes: Int): String?

  @JvmStatic external fun nativeGetToolExitCode(procId: Long): Int

  @JvmStatic external fun nativeCancelTool(procId: Long, graceTimeoutMs: Int): Int

  @JvmStatic external fun nativeReapTool(procId: Long): Int

  @JvmStatic external fun nativeCancelAllTools()

  @JvmStatic external fun nativeGetPageSizeBytes(): Long

  @JvmStatic
  external fun nativeMuxAdaptiveFiles(
    videoPath: String,
    audioPath: String,
    outputPath: String,
    isWebm: Boolean,
  ): Int

  fun safeMuxAdaptiveFiles(
    videoPath: String,
    audioPath: String,
    outputPath: String,
    isWebm: Boolean,
  ): Int {
    if (!ensureLoaded()) return -1
    return runCatching {
      nativeMuxAdaptiveFiles(
        videoPath = videoPath,
        audioPath = audioPath,
        outputPath = outputPath,
        isWebm = isWebm,
      )
    }.onFailure {
      runCatching { Log.w(TAG, "nativeMuxAdaptiveFiles failed: ${it.message}") }
    }.getOrDefault(-1)
  }

  fun safePageSizeBytes(): Long {
    if (!isLoaded) return 4096L
    return runCatching { nativeGetPageSizeBytes() }.getOrDefault(4096L)
  }
}
