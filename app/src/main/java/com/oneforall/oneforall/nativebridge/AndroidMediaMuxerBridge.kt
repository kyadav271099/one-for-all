package com.oneforall.oneforall.nativebridge

import android.media.MediaCodec
import android.media.MediaExtractor
import android.media.MediaFormat
import android.media.MediaMuxer
import android.os.ParcelFileDescriptor
import android.util.Log
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.nio.ByteBuffer
import java.util.Locale

/**
 * Minimal Android framework [MediaExtractor] + [MediaMuxer] bridge for lossless stream-copy
 * muxing of adaptive YouTube video + audio tracks when Rust marks a task `pending_mux`
 * (and no standalone `ffmpeg` binary is bundled).
 *
 * Resource-safety invariant:
 * - Every [ParcelFileDescriptor], [MediaExtractor], and [MediaMuxer] is deterministically closed /
 *   released inside `.use {}` and `try/finally` blocks so Android `CloseGuard` never logs
 *   `W System: A resource failed to call release.`.
 * - Must always be invoked from `Dispatchers.IO`, never on the main thread.
 */
object AndroidMediaMuxerBridge {
  private const val TAG = "AndroidMediaMuxerBridge"
  private const val SAMPLE_BUFFER_BYTES = 1024 * 1024 // 1 MiB reusable direct copy buffer

  data class MuxOutcome(
    val ok: Boolean,
    val outputPath: String,
    val errorMessage: String? = null,
  )

  fun muxPendingTask(pending: PendingMuxDto): MuxOutcome {
    val videoFile = File(pending.videoPath)
    val audioFile = File(pending.audioPath)
    val outputFile = File(pending.outputPath)

    if (!videoFile.isFile || !audioFile.isFile) {
      return MuxOutcome(
        ok = false,
        outputPath = pending.outputPath,
        errorMessage = "Missing adaptive track files for muxing",
      )
    }

    outputFile.parentFile?.mkdirs()
    val tmpOutput = File(outputFile.parentFile, "${outputFile.name}.muxing.tmp")
    if (tmpOutput.exists()) {
      tmpOutput.delete()
    }

    var videoExtractor: MediaExtractor? = null
    var audioExtractor: MediaExtractor? = null
    var muxer: MediaMuxer? = null
    var muxerStarted = false

    return try {
      val vExtractor = MediaExtractor()
      videoExtractor = vExtractor
      ParcelFileDescriptor.open(videoFile, ParcelFileDescriptor.MODE_READ_ONLY).use { pfd ->
        vExtractor.setDataSource(pfd.fileDescriptor)
      }

      val aExtractor = MediaExtractor()
      audioExtractor = aExtractor
      ParcelFileDescriptor.open(audioFile, ParcelFileDescriptor.MODE_READ_ONLY).use { pfd ->
        aExtractor.setDataSource(pfd.fileDescriptor)
      }

      val (videoTrackIdx, videoFormat) =
        selectFirstTrack(vExtractor, "video/")
          ?: return MuxOutcome(
            ok = false,
            outputPath = pending.outputPath,
            errorMessage = "No video track found in adaptive stream",
          )
      val (audioTrackIdx, audioFormat) =
        selectFirstTrack(aExtractor, "audio/")
          ?: return MuxOutcome(
            ok = false,
            outputPath = pending.outputPath,
            errorMessage = "No audio track found in adaptive stream",
          )

      val outputFormat = resolveMuxerOutputFormat(outputFile.name, videoFormat, audioFormat)
      val activeMuxer =
        ParcelFileDescriptor.open(
            tmpOutput,
            ParcelFileDescriptor.MODE_READ_WRITE or
              ParcelFileDescriptor.MODE_CREATE or
              ParcelFileDescriptor.MODE_TRUNCATE,
          )
          .use { outPfd -> MediaMuxer(outPfd.fileDescriptor, outputFormat) }
      muxer = activeMuxer

      val muxVideoTrack = activeMuxer.addTrack(videoFormat)
      val muxAudioTrack = activeMuxer.addTrack(audioFormat)
      activeMuxer.start()
      muxerStarted = true

      val buffer = ByteBuffer.allocateDirect(SAMPLE_BUFFER_BYTES)
      copyTrackSamples(vExtractor, videoTrackIdx, activeMuxer, muxVideoTrack, buffer)
      runCatching { vExtractor.release() }
      videoExtractor = null

      copyTrackSamples(aExtractor, audioTrackIdx, activeMuxer, muxAudioTrack, buffer)
      runCatching { aExtractor.release() }
      audioExtractor = null

      activeMuxer.stop()
      muxerStarted = false
      activeMuxer.release()
      muxer = null

      if (outputFile.exists()) {
        outputFile.delete()
      }
      if (!tmpOutput.renameTo(outputFile)) {
        FileInputStream(tmpOutput).use { input ->
          FileOutputStream(outputFile).use { output ->
            input.copyTo(output, bufferSize = 256 * 1024)
            output.fd.sync()
          }
        }
        tmpOutput.delete()
      }

      // Clean up temporary elementary streams after atomic output commit
      runCatching { videoFile.delete() }
      runCatching { audioFile.delete() }

      Log.i(TAG, "Muxed adaptive tracks cleanly -> ${outputFile.absolutePath}")
      MuxOutcome(ok = true, outputPath = outputFile.absolutePath)
    } catch (err: Throwable) {
      Log.e(TAG, "Android MediaMuxer failed for ${pending.outputPath}: ${err.message}", err)
      runCatching { tmpOutput.delete() }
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
    }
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

  private fun resolveMuxerOutputFormat(
    outputFileName: String,
    videoFormat: MediaFormat,
    audioFormat: MediaFormat,
  ): Int {
    val lowerName = outputFileName.lowercase(Locale.US)
    val vMime = videoFormat.getString(MediaFormat.KEY_MIME)?.lowercase(Locale.US).orEmpty()
    val aMime = audioFormat.getString(MediaFormat.KEY_MIME)?.lowercase(Locale.US).orEmpty()
    val isWebm =
      lowerName.endsWith(".webm") ||
        vMime.contains("vp8") ||
        vMime.contains("vp9") ||
        aMime.contains("opus") ||
        aMime.contains("vorbis")
    return if (isWebm) {
      MediaMuxer.OutputFormat.MUXER_OUTPUT_WEBM
    } else {
      MediaMuxer.OutputFormat.MUXER_OUTPUT_MPEG_4
    }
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
