package com.oneforall.oneforall.nativebridge

import android.content.ContentValues
import android.content.Context
import android.media.MediaCodec
import android.media.MediaExtractor
import android.media.MediaFormat
import android.media.MediaMuxer
import android.media.MediaScannerConnection
import android.os.Build
import android.os.Environment
import android.os.ParcelFileDescriptor
import android.os.SystemClock
import android.provider.MediaStore
import android.util.Log
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.nio.ByteBuffer
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch

/**
 * Minimal Android framework [MediaExtractor] + [MediaMuxer] bridge for lossless stream-copy
 * muxing of adaptive YouTube video + audio tracks when Rust marks a task `pending_mux`
 * (and no standalone `ffmpeg` binary is bundled).
 *
 * Container & resource-safety invariants:
 * - Prefers **direct-zero-copy** C++20 muxing straight into `<finalParentDir>/.oneforall_<taskId>.mux.tmp`
 *   followed by an atomic `renameTo(finalFile)` (`copy=0ms`, zero double flash writes).
 * - Automatically deletes any partial external `.mux.tmp` and falls back to fast internal
 *   `mux_staging/<taskId>.muxed.tmp` + sequential buffered copy (and MediaStore `Downloads` insertion
 *   if Scoped Storage rejects direct `File` writes) whenever direct external write or rename fails.
 * - Automatically selects [MediaMuxer.OutputFormat.MUXER_OUTPUT_WEBM] (`.webm`) for VP8/VP9/Opus/
 *   Vorbis tracks and [MediaMuxer.OutputFormat.MUXER_OUTPUT_MPEG_4] (`.mp4`) for AVC/AV1/HEVC/AAC
 *   tracks, normalizing the final output filename extension accordingly.
 * - Every [ParcelFileDescriptor], [MediaExtractor], and [MediaMuxer] is deterministically closed /
 *   released inside `.use {}` and `try/finally` blocks so Android `CloseGuard` never logs
 *   `W System: A resource failed to call release.`.
 * - Staging `.video.part` / `.audio.part` files are deleted inside `finally` ONLY after
 *   `muxer.stop()`, `muxer.release()`, and atomic output commit succeed; they are preserved if
 *   muxing throws so failures remain diagnosable.
 * - Triggers [MediaScannerConnection.scanFile] on direct final output files so they appear
 *   immediately in Android Gallery / Files.
 * - Exposes a process-wide thread-safe [muxingInProgress] set shared between
 *   `DownloadForegroundService` and `OneForAllViewModel` so every `pending_mux` task muxes
 *   immediately in the background (even on Browser tab or screen-off) and can NEVER be muxed twice.
 * - Must always be invoked from `Dispatchers.IO`, never on the main thread.
 */
object AndroidMediaMuxerBridge {
  private const val TAG = "AndroidMediaMuxerBridge"
  private const val SAMPLE_BUFFER_BYTES = 2 * 1024 * 1024 // 2 MiB reusable direct copy buffer
  private const val SEQUENTIAL_COPY_BUFFER_BYTES = 4 * 1024 * 1024 // 4 MiB sequential copy buffer
  private const val MUX_STAGING_DIR_NAME = "mux_staging"
  private val unsafeFileCharsRegex by lazy(LazyThreadSafetyMode.PUBLICATION) {
    Regex("[^A-Za-z0-9._-]")
  }

  /**
   * Process-wide deduplication set shared between `DownloadForegroundService` and
   * `OneForAllViewModel` so an adaptive task can NEVER be muxed twice concurrently.
   */
  val muxingInProgress: MutableSet<String> = ConcurrentHashMap.newKeySet()

  /**
   * Tracks task IDs whose muxing has already reached a terminal result (completed or failed)
   * until the user explicitly retries/resumes/updates URL or deletes the task.
   */
  private val terminalMuxTaskIds: MutableSet<String> = ConcurrentHashMap.newKeySet()

  fun hasActiveMuxJobs(): Boolean = muxingInProgress.isNotEmpty()

  fun activeMuxCount(): Int = muxingInProgress.size

  fun clearTerminalState(taskId: String) {
    terminalMuxTaskIds.remove(taskId)
  }

  /**
   * Returns true when Rust has marked [task] ready for Android MediaMuxer handoff.
   * Note: Rust sets `pending_mux.status = "pending"` immediately after the adaptive video track
   * reaches `Completed`, so we intentionally check `pendingMux` regardless of whether `task.status`
   * is `"completed"`, `"muxing"`, or `"muxing_ready"` (only excluding `"failed"`).
   */
  fun isTaskPendingMux(task: DownloadTaskDto): Boolean {
    if (task.status.equals("failed", ignoreCase = true)) return false
    val pending = task.pendingMux ?: return false
    val pendingStatusOk =
      pending.status.equals("pending", ignoreCase = true) ||
        task.status.equals("muxing", ignoreCase = true) ||
        task.status.equals("muxing_ready", ignoreCase = true)
    if (!pendingStatusOk) return false
    return pending.videoPath.isNotBlank() &&
      pending.audioPath.isNotBlank() &&
      pending.outputPath.isNotBlank()
  }

  /**
   * Scans [tasks] and immediately launches background `Dispatchers.IO` muxing jobs for every
   * task awaiting Android `MediaMuxer` handoff, guarded by process-wide [muxingInProgress].
   */
  fun launchPendingMuxJobs(
    context: Context,
    scope: CoroutineScope,
    tasks: List<DownloadTaskDto>,
    onMuxFinished: ((DownloadTaskDto, MuxOutcome) -> Unit)? = null,
  ): Int {
    val appCtx = context.applicationContext
    var launched = 0
    for (task in tasks) {
      if (!isTaskPendingMux(task)) continue
      val pending = task.pendingMux ?: continue
      if (terminalMuxTaskIds.contains(task.id)) continue
      if (!muxingInProgress.add(task.id)) continue

      launched += 1
      scope.launch(Dispatchers.IO) {
        try {
          Log.i(
            TAG,
            "Starting Android MediaMuxer handoff for task ${task.id} -> ${pending.outputPath}",
          )
          val outcome = muxPendingTask(context = appCtx, pending = pending, taskId = task.id)
          terminalMuxTaskIds.add(task.id)
          NativeRustBridge.safeCompleteMux(
            taskId = task.id,
            outputPath = outcome.outputPath,
            ok = outcome.ok,
            errorMsg = outcome.errorMessage.orEmpty(),
          )
          onMuxFinished?.invoke(task, outcome)
        } catch (err: Throwable) {
          Log.e(TAG, "Unexpected mux handoff error for ${task.id}: ${err.message}", err)
          terminalMuxTaskIds.add(task.id)
          val errMsg = err.message ?: "Android MediaMuxer error"
          NativeRustBridge.safeCompleteMux(
            taskId = task.id,
            outputPath = pending.outputPath,
            ok = false,
            errorMsg = errMsg,
          )
          onMuxFinished?.invoke(
            task,
            MuxOutcome(ok = false, outputPath = pending.outputPath, errorMessage = errMsg),
          )
        } finally {
          muxingInProgress.remove(task.id)
        }
      }
    }
    return launched
  }

  data class MuxOutcome(
    val ok: Boolean,
    val outputPath: String,
    val errorMessage: String? = null,
  )

  private data class MuxContainerSpec(
    val outputFormat: Int,
    val extension: String,
    val mimeType: String,
  )

  fun muxPendingTask(
    context: Context,
    pending: PendingMuxDto,
    taskId: String = "mux_${System.nanoTime()}",
  ): MuxOutcome {
    val videoFile = File(pending.videoPath)
    val audioFile = File(pending.audioPath)
    val requestedOutputFile = File(pending.outputPath)

    if (!videoFile.isFile || !audioFile.isFile) {
      return MuxOutcome(
        ok = false,
        outputPath = pending.outputPath,
        errorMessage = "Missing adaptive track files for muxing",
      )
    }

    var videoExtractor: MediaExtractor? = null
    var audioExtractor: MediaExtractor? = null
    var muxer: MediaMuxer? = null
    var muxerStarted = false
    var muxCommittedSuccessfully = false
    var directMuxOut: File? = null
    var internalMuxOut: File? = null
    var copiedFinalTarget: File? = null

    return try {
      val muxStartMs = SystemClock.elapsedRealtime()
      val initialSpec =
        if (requestedOutputFile.name.endsWith(".webm", ignoreCase = true)) {
          MuxContainerSpec(
            outputFormat = MediaMuxer.OutputFormat.MUXER_OUTPUT_WEBM,
            extension = "webm",
            mimeType = "video/webm",
          )
        } else {
          MuxContainerSpec(
            outputFormat = MediaMuxer.OutputFormat.MUXER_OUTPUT_MPEG_4,
            extension = "mp4",
            mimeType = "video/mp4",
          )
        }
      var containerSpec = initialSpec
      var effectiveContainer = ".${containerSpec.extension}"
      var finalOutputFile = resolveNormalizedOutputFile(requestedOutputFile, containerSpec.extension)

      // Fast (< 5ms) pre-check before invoking C++20 muxer on `.webm` targets: WebmWriter rejects
      // anything outside VP8/VP9/Opus/Vorbis with -1007, so route AVC/HEVC/AV1/AAC directly to
      // `.mp4` so C++20 `isobmff-direct-faststart` succeeds on the first try.
      if (requestedOutputFile.name.endsWith(".webm", ignoreCase = true)) {
        val vMime = probeTrackMime(videoFile, "video/")
        val aMime = probeTrackMime(audioFile, "audio/")
        if (isWebmIncompatibleCodec(vMime, aMime)) {
          effectiveContainer = ".mp4"
          containerSpec =
            MuxContainerSpec(
              outputFormat = MediaMuxer.OutputFormat.MUXER_OUTPUT_MPEG_4,
              extension = "mp4",
              mimeType = "video/mp4",
            )
          finalOutputFile = resolveNormalizedOutputFile(requestedOutputFile, containerSpec.extension)
          Log.i(
            TAG,
            "Adjusted container .webm -> .mp4 for codecs (v=$vMime, a=$aMime) to use C++20 faststart muxer",
          )
        }
      }

      val safeTaskId =
        taskId.trim().replace(unsafeFileCharsRegex, "_").take(80).ifBlank {
          "mux_${System.nanoTime()}"
        }
      val isWebm = containerSpec.outputFormat == MediaMuxer.OutputFormat.MUXER_OUTPUT_WEBM
      val cppLoaded = NativeCppBridge.ensureLoaded()
      var usedCppMuxer = false
      var usedDirectZeroCopy = false
      var modeLabel = "staged-copy"
      var nativeRc = -1
      var muxElapsedMs = 0L
      var copyElapsedMs = 0L
      var committedOutputPath = finalOutputFile.absolutePath
      var committedBytes = 0L
      var needsMediaScan = true

      // Fast path: mux via C++20 directly into `<finalParentDir>/.oneforall_<taskId>.mux.tmp`
      // and atomically rename on completion (`copy=0ms`, eliminating double flash writes).
      if (cppLoaded) {
        val candidateDirectTmp = tryPrepareDirectMuxTemp(finalOutputFile.parentFile, safeTaskId)
        if (candidateDirectTmp != null) {
          directMuxOut = candidateDirectTmp
          Log.i(
            TAG,
            "Muxing adaptive tracks via C++20 libmediandk direct-zero-copy (container=$effectiveContainer) -> ${candidateDirectTmp.absolutePath}",
          )
          nativeRc =
            NativeCppBridge.safeMuxAdaptiveFiles(
              videoPath = videoFile.absolutePath,
              audioPath = audioFile.absolutePath,
              outputPath = candidateDirectTmp.absolutePath,
              isWebm = isWebm,
            )
          muxElapsedMs = (SystemClock.elapsedRealtime() - muxStartMs).coerceAtLeast(0L)
          if (nativeRc == 0 && candidateDirectTmp.isFile && candidateDirectTmp.length() > 0L) {
            usedCppMuxer = true
            val renameStartMs = SystemClock.elapsedRealtime()
            val committedFile = commitDirectTempToFinal(candidateDirectTmp, finalOutputFile)
            copyElapsedMs = (SystemClock.elapsedRealtime() - renameStartMs).coerceAtLeast(0L)
            if (committedFile != null) {
              directMuxOut = null
              usedDirectZeroCopy = true
              modeLabel = "direct-zero-copy"
              muxCommittedSuccessfully = true
              committedOutputPath = committedFile.absolutePath
              committedBytes = committedFile.length()
            } else {
              Log.w(
                TAG,
                "Atomic renameTo failed (${candidateDirectTmp.name} -> ${finalOutputFile.name}); falling back to internal staging",
              )
              usedCppMuxer = false
              runCatching { candidateDirectTmp.delete() }
              directMuxOut = null
            }
          } else {
            Log.w(
              TAG,
              "Direct-zero-copy C++20 mux returned $nativeRc (bytes=${candidateDirectTmp.length()}); falling back to internal staging",
            )
            runCatching { candidateDirectTmp.delete() }
            directMuxOut = null
          }
        }
      }

      // Fallback path: stage on app-internal ext4/f2fs storage, then copy (or MediaStore insert).
      if (!usedDirectZeroCopy) {
        val stagedStartMs = SystemClock.elapsedRealtime()
        val muxStagingDir = File(context.cacheDir, MUX_STAGING_DIR_NAME).apply { mkdirs() }
        val stagedTmp = File(muxStagingDir, "$safeTaskId.muxed.tmp")
        if (stagedTmp.exists()) {
          stagedTmp.delete()
        }
        internalMuxOut = stagedTmp

        if (cppLoaded) {
          Log.i(
            TAG,
            "Muxing adaptive tracks via C++20 libmediandk on internal storage (container=$effectiveContainer) -> ${stagedTmp.name}",
          )
          nativeRc =
            NativeCppBridge.safeMuxAdaptiveFiles(
              videoPath = videoFile.absolutePath,
              audioPath = audioFile.absolutePath,
              outputPath = stagedTmp.absolutePath,
              isWebm = isWebm,
            )
          usedCppMuxer = (nativeRc == 0 && stagedTmp.isFile && stagedTmp.length() > 0L)
        }

        if (!usedCppMuxer) {
          if (nativeRc != -1) {
            Log.w(
              TAG,
              "C++20 nativeMuxAdaptiveFiles returned $nativeRc; falling back to Kotlin MediaMuxer",
            )
            runCatching { stagedTmp.delete() }
          }
          val fbVideoExtractor =
            MediaExtractor().also { ext ->
              videoExtractor = ext
              ParcelFileDescriptor.open(videoFile, ParcelFileDescriptor.MODE_READ_ONLY).use { pfd ->
                ext.setDataSource(pfd.fileDescriptor)
              }
            }
          val fbAudioExtractor =
            MediaExtractor().also { ext ->
              audioExtractor = ext
              ParcelFileDescriptor.open(audioFile, ParcelFileDescriptor.MODE_READ_ONLY).use { pfd ->
                ext.setDataSource(pfd.fileDescriptor)
              }
            }
          val (fbVideoTrackIdx, fbVideoFormat) =
            selectFirstTrack(fbVideoExtractor, "video/")
              ?: return MuxOutcome(
                ok = false,
                outputPath = pending.outputPath,
                errorMessage = "No video track found in adaptive stream",
              )
          val (fbAudioTrackIdx, fbAudioFormat) =
            selectFirstTrack(fbAudioExtractor, "audio/")
              ?: return MuxOutcome(
                ok = false,
                outputPath = pending.outputPath,
                errorMessage = "No audio track found in adaptive stream",
              )

          val vMime = fbVideoFormat.getString(MediaFormat.KEY_MIME)?.lowercase(Locale.US).orEmpty()
          val aMime = fbAudioFormat.getString(MediaFormat.KEY_MIME)?.lowercase(Locale.US).orEmpty()
          containerSpec = resolveMuxContainerSpec(requestedOutputFile.name, vMime, aMime)
          finalOutputFile = resolveNormalizedOutputFile(requestedOutputFile, containerSpec.extension)
          Log.i(
            TAG,
            "Fallback Kotlin MediaMuxer (vMime=$vMime, aMime=$aMime, container=.${containerSpec.extension}) -> ${stagedTmp.name}",
          )

          val activeMuxer = MediaMuxer(stagedTmp.absolutePath, containerSpec.outputFormat)
          muxer = activeMuxer

          val muxVideoTrack = activeMuxer.addTrack(fbVideoFormat)
          val muxAudioTrack = activeMuxer.addTrack(fbAudioFormat)
          activeMuxer.start()
          muxerStarted = true

          val buffer = ByteBuffer.allocateDirect(SAMPLE_BUFFER_BYTES)
          copyTrackSamples(fbVideoExtractor, fbVideoTrackIdx, activeMuxer, muxVideoTrack, buffer)
          runCatching { fbVideoExtractor.release() }
          videoExtractor = null

          copyTrackSamples(fbAudioExtractor, fbAudioTrackIdx, activeMuxer, muxAudioTrack, buffer)
          runCatching { fbAudioExtractor.release() }
          audioExtractor = null

          activeMuxer.stop()
          muxerStarted = false
          activeMuxer.release()
          muxer = null
        }

        muxElapsedMs = (SystemClock.elapsedRealtime() - stagedStartMs).coerceAtLeast(0L)
        val copyStartMs = SystemClock.elapsedRealtime()

        val safeFinalTarget = ensureNonCollidingFile(finalOutputFile)
        val directCopyResult =
          runCatching {
            safeFinalTarget.parentFile?.mkdirs()
            copiedFinalTarget = safeFinalTarget
            copySequentiallyWithFsync(stagedTmp, safeFinalTarget)
            copiedFinalTarget = null
          }

        if (directCopyResult.isSuccess) {
          modeLabel = "staged-copy"
          committedOutputPath = safeFinalTarget.absolutePath
          committedBytes = safeFinalTarget.length()
          needsMediaScan = true
        } else {
          val directErr = directCopyResult.exceptionOrNull()
          runCatching { copiedFinalTarget?.delete() }
          copiedFinalTarget = null
          if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            Log.w(
              TAG,
              "Direct staged copy failed (${directErr?.message}); falling back to MediaStore Downloads",
            )
            val mediaStoreUriString =
              copyViaMediaStoreDownloads(
                context = context,
                source = stagedTmp,
                finalFile = finalOutputFile,
                mimeType = containerSpec.mimeType,
              )
            modeLabel = "mediastore-copy"
            committedOutputPath = mediaStoreUriString
            committedBytes = stagedTmp.length()
            needsMediaScan = false
          } else {
            throw directErr ?: IllegalStateException("Failed to copy muxed output file")
          }
        }

        copyElapsedMs = (SystemClock.elapsedRealtime() - copyStartMs).coerceAtLeast(0L)
        muxCommittedSuccessfully = true
      }

      if (needsMediaScan) {
        runCatching {
          MediaScannerConnection.scanFile(
            context.applicationContext,
            arrayOf(committedOutputPath),
            arrayOf(containerSpec.mimeType),
            null,
          )
        }.onFailure { scanErr ->
          Log.w(TAG, "MediaScanner scanFile warning for $committedOutputPath: ${scanErr.message}")
        }
      }

      Log.i(
        TAG,
        "Muxed adaptive tracks cleanly (engine=${if (usedCppMuxer) "cpp20_mediandk" else "kotlin_fallback"}, mode=$modeLabel, mux=${muxElapsedMs}ms, copy=${copyElapsedMs}ms, bytes=$committedBytes) -> $committedOutputPath",
      )
      MuxOutcome(ok = true, outputPath = committedOutputPath)
    } catch (err: Throwable) {
      Log.e(TAG, "Android MediaMuxer failed for ${pending.outputPath}: ${err.message}", err)
      runCatching { copiedFinalTarget?.delete() }
      MuxOutcome(
        ok = false,
        outputPath = pending.outputPath,
        errorMessage = err.message ?: "Android MediaMuxer error",
      )
    } finally {
      val remainingMuxer = muxer
      if (remainingMuxer != null) {
        if (muxerStarted) {
          runCatching { remainingMuxer.stop() }
        }
        runCatching { remainingMuxer.release() }
      }
      val remainingVideo = videoExtractor
      if (remainingVideo != null) {
        runCatching { remainingVideo.release() }
      }
      val remainingAudio = audioExtractor
      if (remainingAudio != null) {
        runCatching { remainingAudio.release() }
      }
      // Always remove any leftover direct external or internal staging temp files.
      runCatching { directMuxOut?.delete() }
      runCatching { internalMuxOut?.delete() }
      // Delete staging elementary streams ONLY after muxer.stop(), muxer.release(), and atomic
      // output commit all succeeded; preserve them on failure for diagnostics.
      if (muxCommittedSuccessfully) {
        runCatching { videoFile.delete() }
        runCatching { audioFile.delete() }
      }
    }
  }

  /**
   * Probes whether [parentDir] permits direct POSIX creation of `.oneforall_<safeTaskId>.mux.tmp`
   * so C++20 `isobmff-direct-faststart` can write directly into the destination directory without
   * an extra staging copy. Using [File.createNewFile] verifies real Scoped Storage writability
   * rather than relying solely on `canWrite()`, which can misreport on Android FUSE.
   */
  private fun tryPrepareDirectMuxTemp(parentDir: File?, safeTaskId: String): File? {
    if (parentDir == null) return null
    return runCatching {
      if (!parentDir.exists() && !parentDir.mkdirs()) {
        return null
      }
      if (!parentDir.isDirectory) {
        return null
      }
      val candidate = File(parentDir, ".oneforall_$safeTaskId.mux.tmp")
      if (candidate.exists()) {
        candidate.delete()
      }
      val created = candidate.createNewFile()
      if (created && candidate.isFile) {
        candidate
      } else {
        null
      }
    }.getOrNull()
  }

  private fun commitDirectTempToFinal(tempFile: File, finalFile: File): File? {
    val safeTarget = ensureNonCollidingFile(finalFile)
    if (tempFile.renameTo(safeTarget)) {
      return safeTarget
    }
    return null
  }

  private fun copySequentiallyWithFsync(source: File, destination: File) {
    val chunkBuffer = ByteArray(SEQUENTIAL_COPY_BUFFER_BYTES)
    FileInputStream(source).use { input ->
      FileOutputStream(destination).use { output ->
        while (true) {
          val read = input.read(chunkBuffer)
          if (read <= 0) break
          output.write(chunkBuffer, 0, read)
        }
        output.flush()
        output.fd.sync()
      }
    }
  }

  private fun copyViaMediaStoreDownloads(
    context: Context,
    source: File,
    finalFile: File,
    mimeType: String,
  ): String {
    val resolver = context.applicationContext.contentResolver
    val relativeSubdir =
      buildString {
        append(Environment.DIRECTORY_DOWNLOADS)
        val parentName = finalFile.parentFile?.name?.trim().orEmpty()
        if (parentName.isNotEmpty() && !parentName.equals(Environment.DIRECTORY_DOWNLOADS, ignoreCase = true)) {
          append('/')
          append(parentName)
        }
        append('/')
      }
    val values =
      ContentValues().apply {
        put(MediaStore.Downloads.DISPLAY_NAME, finalFile.name)
        put(MediaStore.Downloads.MIME_TYPE, mimeType)
        put(MediaStore.Downloads.RELATIVE_PATH, relativeSubdir)
        put(MediaStore.Downloads.IS_PENDING, 1)
      }
    val uri =
      resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
        ?: throw IllegalStateException("MediaStore insert returned null for ${finalFile.name}")
    try {
      val chunkBuffer = ByteArray(SEQUENTIAL_COPY_BUFFER_BYTES)
      FileInputStream(source).use { input ->
        resolver.openOutputStream(uri, "w")?.use { output ->
          while (true) {
            val read = input.read(chunkBuffer)
            if (read <= 0) break
            output.write(chunkBuffer, 0, read)
          }
          output.flush()
        } ?: throw IllegalStateException("MediaStore openOutputStream returned null for $uri")
      }
      val publishValues = ContentValues().apply { put(MediaStore.Downloads.IS_PENDING, 0) }
      resolver.update(uri, publishValues, null, null)
      return uri.toString()
    } catch (err: Throwable) {
      runCatching { resolver.delete(uri, null, null) }
      throw err
    }
  }

  /**
   * Fast (< 5ms) [MediaExtractor] MIME probe for selecting a compatible container before invoking
   * the C++20 muxer. Always releases the extractor and closes the PFD deterministically.
   */
  private fun probeTrackMime(file: File, mimePrefix: String): String {
    var extractor: MediaExtractor? = null
    return try {
      val ext = MediaExtractor()
      extractor = ext
      ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY).use { pfd ->
        ext.setDataSource(pfd.fileDescriptor)
      }
      for (i in 0 until ext.trackCount) {
        val mime = ext.getTrackFormat(i).getString(MediaFormat.KEY_MIME)?.lowercase(Locale.US).orEmpty()
        if (mime.startsWith(mimePrefix)) {
          return mime
        }
      }
      ""
    } catch (err: Throwable) {
      Log.w(TAG, "Fast codec MIME probe failed for ${file.name} ($mimePrefix): ${err.message}")
      ""
    } finally {
      runCatching { extractor?.release() }
    }
  }

  /**
   * Returns true when detected track MIME types are unsupported by Android's `WebmWriter`
   * (which strictly accepts only VP8/VP9 video and Opus/Vorbis audio).
   */
  private fun isWebmIncompatibleCodec(vMime: String, aMime: String): Boolean {
    val incompatibleVideo =
      vMime.isNotEmpty() &&
        (vMime == "video/avc" ||
          vMime == "video/hevc" ||
          vMime == "video/av01" ||
          (vMime != "video/x-vnd.on2.vp8" && vMime != "video/x-vnd.on2.vp9"))
    val incompatibleAudio =
      aMime.isNotEmpty() &&
        (aMime == "audio/mp4a-latm" ||
          (aMime != "audio/opus" && aMime != "audio/vorbis"))
    return incompatibleVideo || incompatibleAudio
  }

  private fun selectFirstTrack(
    extractor: MediaExtractor,
    mimePrefix: String,
  ): Pair<Int, MediaFormat>? {
    for (i in 0 until extractor.trackCount) {
      val fmt = extractor.getTrackFormat(i)
      val mime = fmt.getString(MediaFormat.KEY_MIME)?.lowercase(Locale.US).orEmpty()
      if (mime.startsWith(mimePrefix)) {
        extractor.selectTrack(i)
        return i to fmt
      }
    }
    return null
  }

  private fun resolveMuxContainerSpec(
    outputFileName: String,
    vMime: String,
    aMime: String,
  ): MuxContainerSpec {
    val lowerName = outputFileName.lowercase(Locale.US)
    val isWebmVideo =
      vMime == "video/x-vnd.on2.vp9" ||
        vMime == "video/x-vnd.on2.vp8" ||
        vMime.contains("vp9") ||
        vMime.contains("vp8")
    val isWebmAudio =
      aMime == "audio/opus" ||
        aMime == "audio/vorbis" ||
        aMime.contains("opus") ||
        aMime.contains("vorbis")
    val isMp4ExclusiveVideo =
      vMime == "video/avc" ||
        vMime == "video/hevc" ||
        vMime == "video/av01" ||
        vMime.contains("av01") ||
        vMime.contains("avc") ||
        vMime.contains("hevc")
    val isMp4ExclusiveAudio =
      aMime == "audio/mp4a-latm" ||
        aMime.contains("mp4a") ||
        aMime.contains("aac")

    val useWebm =
      isWebmVideo ||
        isWebmAudio ||
        (lowerName.endsWith(".webm") && !isMp4ExclusiveVideo && !isMp4ExclusiveAudio)

    return if (useWebm) {
      MuxContainerSpec(
        outputFormat = MediaMuxer.OutputFormat.MUXER_OUTPUT_WEBM,
        extension = "webm",
        mimeType = "video/webm",
      )
    } else {
      MuxContainerSpec(
        outputFormat = MediaMuxer.OutputFormat.MUXER_OUTPUT_MPEG_4,
        extension = "mp4",
        mimeType = "video/mp4",
      )
    }
  }

  private fun ensureNonCollidingFile(target: File): File {
    if (!target.exists()) {
      return target
    }
    val parent = target.parentFile
    val ext = target.extension
    val stem =
      if (ext.isNotEmpty()) {
        target.name.removeSuffix(".$ext").ifBlank { "video" }
      } else {
        target.name.ifBlank { "video" }
      }
    val suffix = if (ext.isNotEmpty()) ".$ext" else ""
    for (idx in 1..999) {
      val candidate = File(parent, "$stem ($idx)$suffix")
      if (!candidate.exists()) {
        return candidate
      }
    }
    return File(parent, "${stem}_${System.currentTimeMillis()}$suffix")
  }

  private fun resolveNormalizedOutputFile(requestedFile: File, targetExt: String): File {
    val suffix = ".$targetExt"
    if (requestedFile.name.endsWith(suffix, ignoreCase = true)) {
      return ensureNonCollidingFile(requestedFile)
    }
    val parent = requestedFile.parentFile
    val baseStem =
      requestedFile.name.substringBeforeLast('.', missingDelimiterValue = requestedFile.name)
        .ifBlank { "video" }
    return ensureNonCollidingFile(File(parent, "$baseStem$suffix"))
  }

  private fun copyTrackSamples(
    extractor: MediaExtractor,
    sourceTrackIdx: Int,
    muxer: MediaMuxer,
    destTrackIdx: Int,
    buffer: ByteBuffer,
  ) {
    extractor.seekTo(0L, MediaExtractor.SEEK_TO_CLOSEST_SYNC)
    val info = MediaCodec.BufferInfo()
    var lastPtsUs = -1L

    while (true) {
      buffer.clear()
      val sampleSize = extractor.readSampleData(buffer, 0)
      if (sampleSize < 0) break

      if (extractor.sampleTrackIndex == sourceTrackIdx) {
        val rawPts = extractor.sampleTime.coerceAtLeast(0L)
        val safePts = if (rawPts < lastPtsUs) lastPtsUs else rawPts
        lastPtsUs = safePts

        info.offset = 0
        info.size = sampleSize
        info.presentationTimeUs = safePts
        info.flags = mapExtractorFlagsToCodecFlags(extractor.sampleFlags)
        muxer.writeSampleData(destTrackIdx, buffer, info)
      }
      if (!extractor.advance()) break
    }
  }

  private fun mapExtractorFlagsToCodecFlags(sampleFlags: Int): Int {
    var codecFlags = 0
    if ((sampleFlags and MediaExtractor.SAMPLE_FLAG_SYNC) != 0) {
      codecFlags = codecFlags or MediaCodec.BUFFER_FLAG_KEY_FRAME
    }
    if ((sampleFlags and MediaExtractor.SAMPLE_FLAG_PARTIAL_FRAME) != 0) {
      codecFlags = codecFlags or MediaCodec.BUFFER_FLAG_PARTIAL_FRAME
    }
    return codecFlags
  }
}
