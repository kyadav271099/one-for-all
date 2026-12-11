package com.oneforall.oneforall.bridge

import android.content.Context
import android.os.SystemClock
import android.util.Log
import android.webkit.CookieManager
import com.oneforall.oneforall.nativebridge.NativeRustBridge
import com.yausername.youtubedl_android.YoutubeDL
import com.yausername.youtubedl_android.YoutubeDLRequest
import java.io.File
import java.util.Locale
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

/**
 * Thin YTDLnis-style process runner wrapping `io.github.junkfood02.youtubedl-android:library:0.18.1`
 * (embedded CPython + `yt-dlp` + QuickJS `libqjs.so`).
 *
 * Architectural invariants:
 * - ZERO JSON parsing, ZERO format ranking/sorting, ZERO metadata caching, and ZERO speed math
 *   live in Kotlin — raw `--dump-single-json` stdout and raw progress byte counts are forwarded
 *   directly into the native Rust core.
 * - Strictly lazy off-main-thread initialization guarded by a Kotlin [Mutex] on [Dispatchers.IO].
 * - Background nightly `yt-dlp` self-update runs non-blocking at most once every 24 hours.
 * - Uses ONLY `YoutubeDL` / `YoutubeDLRequest` from `:library:0.18.1` (zero `FFmpeg` AAR calls).
 */
object YtDlpEngineBridge {
  private const val TAG = "YtDlpEngineBridge"
  private const val UPDATE_STAMP_FILE = "yt_dlp_last_update_ts"
  private const val COOKIES_CACHE_FILE = "yt_cookies.txt"
  private const val UPDATE_INTERVAL_MS = 12L * 60L * 60L * 1000L
  private const val PROGRESS_EMIT_INTERVAL_MS = 200L
  private const val FETCH_EXTRACTOR_ARGS = "youtube:player_client=tv_simply,web,mweb,android_vr"
  private const val DOWNLOAD_EXTRACTOR_ARGS = "youtube:player_client=tv_simply,web,mweb"

  private val LOGIN_COOKIE_NAMES =
    setOf("SID", "HSID", "SSID", "SAPISID", "__Secure-3PSID")

  private val VALID_FORMAT_ID_REGEX = Regex("^[A-Za-z0-9_+.-]{1,64}$")
  private val TOTAL_SIZE_REGEX =
    Regex("""of\s+~?\s*([0-9]+(?:\.[0-9]+)?)\s*(KiB|MiB|GiB|TiB|KB|MB|GB|TB|B)\b""", RegexOption.IGNORE_CASE)

  private val bgScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
  private val initMutex = Mutex()
  private val updateScheduled = AtomicBoolean(false)
  private val fetchSeq = AtomicLong(0L)
  private val activeFetchProcessId = AtomicReference<String?>(null)

  @Volatile private var appContext: Context? = null
  @Volatile private var initialized: Boolean = false

  fun attachApplicationContext(context: Context) {
    appContext = context.applicationContext
  }

  /**
   * Thread-safe lazy background initialization of embedded CPython + `yt-dlp` + QuickJS (`libqjs.so`).
   * Never blocks the main thread; schedules a silent non-blocking nightly `yt-dlp` auto-update
   * check at most once every 24 hours.
   */
  suspend fun ensureInitialized(context: Context): Boolean {
    val ctx = context.applicationContext
    appContext = ctx
    if (initialized) {
      scheduleBackgroundNightlyUpdate(ctx)
      return true
    }
    return withContext(Dispatchers.IO) {
      initMutex.withLock {
        if (initialized) {
          scheduleBackgroundNightlyUpdate(ctx)
          return@withLock true
        }
        val ok =
          runCatching {
            YoutubeDL.getInstance().init(ctx)
            initialized = true
            Log.i(TAG, "Embedded youtubedl-android (CPython + yt-dlp + QuickJS) initialized")
            true
          }.onFailure { err ->
            Log.e(TAG, "Failed to initialize embedded youtubedl-android: ${err.message}", err)
          }.getOrDefault(false)
        if (ok) {
          scheduleBackgroundNightlyUpdate(ctx)
        }
        ok
      }
    }
  }

  /**
   * Blocking helper strictly for Rust JNI background worker threads (`tokio::task::spawn_blocking`).
   */
  fun ensureInitializedBlocking(context: Context? = appContext): Boolean {
    if (initialized) return true
    val ctx = context ?: appContext ?: return false
    return runBlocking(Dispatchers.IO) { ensureInitialized(ctx) }
  }

  private fun scheduleBackgroundNightlyUpdate(ctx: Context) {
    if (!updateScheduled.compareAndSet(false, true)) return
    bgScope.launch {
      runCatching {
        val stampFile = File(ctx.noBackupFilesDir, UPDATE_STAMP_FILE)
        val nowMs = System.currentTimeMillis()
        val lastMs =
          if (stampFile.isFile) {
            stampFile.readText().trim().toLongOrNull() ?: 0L
          } else {
            0L
          }
        if (nowMs - lastMs < UPDATE_INTERVAL_MS) {
          return@launch
        }
        // Record check timestamp before network attempt so offline/error startups do not retry in a tight loop
        runCatching {
          stampFile.parentFile?.mkdirs()
          stampFile.writeText(nowMs.toString())
        }
        val status = YoutubeDL.getInstance().updateYoutubeDL(ctx, YoutubeDL.UpdateChannel.NIGHTLY)
        Log.i(TAG, "Background yt-dlp NIGHTLY update check completed (status=$status)")
      }.onFailure { err ->
        Log.w(TAG, "Background yt-dlp NIGHTLY update skipped: ${err.message}")
      }
    }
  }

  /**
   * Reads live YouTube WebView cookies off the main thread and writes a Netscape `cookies.txt`
   * file ONLY when authenticated login cookies (`SID`, `HSID`, `SSID`, `SAPISID`, or
   * `__Secure-3PSID`) are present; otherwise returns `null` so anonymous fetches stay maximally fast.
   */
  fun exportYouTubeCookiesIfLoggedIn(context: Context): File? =
    exportYouTubeCookiesInternal(context = context, requireLoginCookies = true)

  private fun exportYouTubeCookiesInternal(
    context: Context,
    requireLoginCookies: Boolean,
  ): File? {
    return runCatching {
      val cm = CookieManager.getInstance()
      val merged = LinkedHashMap<String, String>()
      listOf("https://www.youtube.com", "https://m.youtube.com").forEach { origin ->
        val raw = cm.getCookie(origin).orEmpty()
        if (raw.isNotBlank()) {
          raw.split(';').forEach { pair ->
            val idx = pair.indexOf('=')
            if (idx > 0) {
              val name = pair.substring(0, idx).trim()
              val value = pair.substring(idx + 1).trim()
              if (name.isNotEmpty() && !name.contains('\n') && !value.contains('\n')) {
                merged[name] = value
              }
            }
          }
        }
      }

      val target = File(context.cacheDir, COOKIES_CACHE_FILE)
      if (merged.isEmpty()) {
        if (target.exists()) target.delete()
        return null
      }
      if (requireLoginCookies && merged.keys.none { it in LOGIN_COOKIE_NAMES }) {
        if (target.exists()) target.delete()
        return null
      }

      val expiresEpoch = (System.currentTimeMillis() / 1000L) + 30L * 24L * 60L * 60L
      val sb = StringBuilder("# Netscape HTTP Cookie File\n")
      merged.forEach { (name, value) ->
        val secure = if (name.startsWith("__Secure-") || name.startsWith("__Host-")) "TRUE" else "FALSE"
        sb.append(".youtube.com\tTRUE\t/\t")
          .append(secure)
          .append('\t')
          .append(expiresEpoch)
          .append('\t')
          .append(name)
          .append('\t')
          .append(value)
          .append('\n')
      }
      target.parentFile?.mkdirs()
      target.writeText(sb.toString())
      runCatching {
        target.setReadable(false, false)
        target.setReadable(true, true)
        target.setWritable(false, false)
        target.setWritable(true, true)
      }
      target
    }.onFailure { err ->
      Log.w(TAG, "exportYouTubeCookies skipped: ${err.message}")
    }.getOrNull()
  }

  /**
   * Cancels any currently running metadata `--dump-single-json` probe immediately (e.g. when the
   * user navigates to a new YouTube video or closes the Browser tab).
   */
  fun cancelActiveFetch() {
    val prev = activeFetchProcessId.getAndSet(null) ?: return
    cancelProcess(prev)
  }

  /**
   * Terminates an active `yt-dlp` subprocess by process ID. Also checks the `"dl_"` prefixed
   * companion ID so Rust task cancellations always hit the exact running process.
   */
  fun cancelProcess(processId: String) {
    val cleanId = processId.trim()
    if (cleanId.isEmpty() || !initialized) return
    val candidates = linkedSetOf(cleanId)
    if (cleanId.startsWith("dl_")) {
      val stripped = cleanId.removePrefix("dl_")
      if (stripped.isNotEmpty()) {
        candidates.add(stripped)
      }
    } else {
      candidates.add("dl_$cleanId")
    }
    candidates.forEach { id ->
      runCatching { YoutubeDL.getInstance().destroyProcessById(id) }
    }
  }

  /**
   * Runs `yt-dlp --dump-single-json --js-runtimes quickjs` using YTDLnis's proven speed flags and
   * returns the raw stdout JSON string directly to Rust (zero JSON parsing in Kotlin).
   *
   * Automatically cancels any previous in-flight fetch process, attaches login cookies only when
   * logged in, and retries once with WebView cookies if YouTube returns an age/login/bot gate.
   */
  fun fetchInfoJson(
    url: String,
    processId: String = "yt_fetch_${fetchSeq.incrementAndGet()}",
    cookiesPathOverride: String? = null,
  ): String {
    val cleanUrl = url.trim()
    if (!isSafeHttpUrl(cleanUrl)) {
      return "__ERR__:Invalid or unsupported YouTube URL"
    }
    val ctx = appContext ?: return "__ERR__:Application context unavailable"
    if (!ensureInitializedBlocking(ctx)) {
      return "__ERR__:Embedded yt-dlp engine unavailable"
    }

    val cleanProcessId = processId.trim().ifEmpty { "yt_fetch_${fetchSeq.incrementAndGet()}" }
    val previousId = activeFetchProcessId.getAndSet(cleanProcessId)
    if (previousId != null && previousId != cleanProcessId) {
      cancelProcess(previousId)
    }

    return try {
      val explicitCookies =
        cookiesPathOverride
          ?.trim()
          ?.takeIf { it.isNotEmpty() && !it.startsWith("-") && File(it).isFile }
          ?.let(::File)
      val initialCookies = explicitCookies ?: exportYouTubeCookiesIfLoggedIn(ctx)

      val firstAttempt = executeDumpSingleJson(cleanUrl, cleanProcessId, initialCookies)
      if (!firstAttempt.startsWith("__ERR__:")) {
        return firstAttempt
      }

      // Retry once with WebView cookies if anonymous fetch failed and WebView has YouTube cookies
      if (initialCookies == null) {
        val retryCookies = exportYouTubeCookiesInternal(ctx, requireLoginCookies = false)
        if (retryCookies != null) {
          Log.i(TAG, "Retrying yt-dlp metadata fetch with WebView cookies after anonymous failure")
          return executeDumpSingleJson(cleanUrl, cleanProcessId, retryCookies)
        }
      }
      firstAttempt
    } finally {
      activeFetchProcessId.compareAndSet(cleanProcessId, null)
    }
  }

  private fun executeDumpSingleJson(
    cleanUrl: String,
    processId: String,
    cookiesFile: File?,
  ): String {
    return runCatching {
      val request =
        YoutubeDLRequest(cleanUrl).apply {
          addOption("--dump-single-json")
          addOption("--no-playlist")
          addOption("--no-warnings")
          addOption("--no-check-certificates")
          addOption("--socket-timeout", "15")
          addOption("--js-runtimes", "quickjs")
          addOption("--extractor-args", FETCH_EXTRACTOR_ARGS)
          if (cookiesFile != null && cookiesFile.isFile) {
            addOption("--cookies", cookiesFile.absolutePath)
          }
        }
      val response = YoutubeDL.getInstance().execute(request, processId)
      val out = response.out.orEmpty().trim()
      if (out.isNotEmpty()) {
        out
      } else {
        val errDetail = response.err.orEmpty().trim().take(280)
        "__ERR__:${errDetail.ifEmpty { "yt-dlp returned empty JSON output" }}"
      }
    }.getOrElse { err ->
      Log.w(TAG, "yt-dlp --dump-single-json failed for $cleanUrl: ${err.message}")
      "__ERR__:${err.message ?: "yt-dlp metadata extraction failed"}"
    }
  }

  /**
   * Bulletproof fallback track downloader invoked by Rust ONLY if Rust's fast direct HTTP engine
   * encounters HTTP 403/410 or HLS/SABR on a specific YouTube track.
   *
   * Streams raw byte progress into `NativeRustBridge.safeUpdateExternalTaskProgress` so Rust's
   * 2-second rolling window + EWMA (`alpha = 0.35`) speed estimator drives the UI card smoothly.
   */
  fun downloadTrackFallback(
    taskId: String,
    webpageUrl: String,
    formatId: String,
    outputPartPath: String,
    isAudio: Boolean,
  ): Boolean {
    val cleanTaskId = taskId.trim()
    val cleanUrl = webpageUrl.trim()
    val cleanFormat = formatId.trim()
    val cleanOutput = outputPartPath.trim()
    if (cleanTaskId.isEmpty() || !isSafeHttpUrl(cleanUrl) || cleanOutput.isEmpty() || cleanOutput.startsWith("-")) {
      Log.w(TAG, "Rejected invalid yt-dlp fallback arguments for task=$cleanTaskId")
      return false
    }
    if (!VALID_FORMAT_ID_REGEX.matches(cleanFormat) || cleanFormat.startsWith("-")) {
      Log.w(TAG, "Rejected invalid yt-dlp formatId='$cleanFormat' for task=$cleanTaskId")
      return false
    }
    val ctx = appContext ?: return false
    if (!ensureInitializedBlocking(ctx)) {
      return false
    }

    val processId = if (cleanTaskId.startsWith("dl_")) cleanTaskId else "dl_$cleanTaskId"
    val outFile = File(cleanOutput)
    val initialCookies = exportYouTubeCookiesIfLoggedIn(ctx)

    // Attempt 1: requested exact format ID using tv_simply,web,mweb (never android_vr first)
    if (
      executeDownloadTrackAttempt(
        cleanTaskId = cleanTaskId,
        processId = processId,
        cleanUrl = cleanUrl,
        formatSelector = cleanFormat,
        outFile = outFile,
        cookiesFile = initialCookies,
        isAudio = isAudio,
      )
    ) {
      return true
    }

    // Attempt 2: generic height/audio selector fallback (+ any available WebView cookies)
    // recovers cleanly from 403/410 on client-specific itags
    val retrySelector =
      when {
        isAudio -> "bestaudio[ext=m4a]/bestaudio"
        cleanOutput.endsWith(".video.part", ignoreCase = true) ->
          "bestvideo[height<=1080][ext=mp4]/bestvideo[height<=1080]/bestvideo/best"
        else -> "bestvideo[height<=1080]+bestaudio/best[height<=1080]/best"
      }
    val retryCookies = initialCookies ?: exportYouTubeCookiesInternal(ctx, requireLoginCookies = false)
    Log.i(
      TAG,
      "Retrying yt-dlp fallback with generic selector='$retrySelector' (task=$cleanTaskId, origFormat=$cleanFormat)",
    )
    return executeDownloadTrackAttempt(
      cleanTaskId = cleanTaskId,
      processId = processId,
      cleanUrl = cleanUrl,
      formatSelector = retrySelector,
      outFile = outFile,
      cookiesFile = retryCookies,
      isAudio = isAudio,
    )
  }

  private fun executeDownloadTrackAttempt(
    cleanTaskId: String,
    processId: String,
    cleanUrl: String,
    formatSelector: String,
    outFile: File,
    cookiesFile: File?,
    isAudio: Boolean,
  ): Boolean {
    return runCatching {
      outFile.parentFile?.mkdirs()
      if (outFile.exists()) {
        outFile.delete()
      }

      val request =
        YoutubeDLRequest(cleanUrl).apply {
          addOption("-f", formatSelector)
          addOption("-o", outFile.absolutePath)
          addOption("--no-playlist")
          addOption("--no-part")
          addOption("--force-overwrites")
          addOption("--no-mtime")
          addOption("--no-warnings")
          addOption("--no-check-certificates")
          addOption("--newline")
          addOption("--concurrent-fragments", "4")
          addOption("--js-runtimes", "quickjs")
          addOption("--extractor-args", DOWNLOAD_EXTRACTOR_ARGS)
          if (cookiesFile != null && cookiesFile.isFile) {
            addOption("--cookies", cookiesFile.absolutePath)
          }
        }

      var lastEmitMs = 0L
      var lastDownloadedBytes = 0L
      var knownTotalBytes = 0L

      val response =
        YoutubeDL.getInstance().execute(request, processId) { progress, _, line ->
          val parsedLineTotal = parseTotalBytesFromProgressLine(line)
          if (parsedLineTotal > knownTotalBytes) {
            knownTotalBytes = parsedLineTotal
          }

          val now = SystemClock.elapsedRealtime()
          if (now - lastEmitMs >= PROGRESS_EMIT_INTERVAL_MS) {
            lastEmitMs = now
            val diskBytes = if (outFile.exists()) outFile.length() else 0L
            val pctBytes =
              if (progress > 0f && progress <= 100f && knownTotalBytes > 0L) {
                ((knownTotalBytes.toDouble() * (progress.toDouble() / 100.0)).toLong())
                  .coerceIn(0L, knownTotalBytes)
              } else {
                0L
              }
            val currentBytes = maxOf(lastDownloadedBytes, diskBytes, pctBytes)
            lastDownloadedBytes = currentBytes

            val totalEstimate =
              when {
                knownTotalBytes > 0L -> maxOf(knownTotalBytes, currentBytes)
                progress > 0.5f && progress <= 100f && currentBytes > 0L ->
                  ((currentBytes.toDouble() / (progress.toDouble() / 100.0)).toLong())
                    .coerceAtLeast(currentBytes)
                else -> 0L
              }
            NativeRustBridge.safeUpdateExternalTaskProgress(
              taskId = cleanTaskId,
              downloadedBytes = currentBytes,
              totalBytes = totalEstimate,
            )
          }
        }

      if (response.exitCode == 0 && outFile.exists() && outFile.length() > 0L) {
        val finalSize = outFile.length()
        NativeRustBridge.safeUpdateExternalTaskProgress(
          taskId = cleanTaskId,
          downloadedBytes = finalSize,
          totalBytes = finalSize,
        )
        Log.i(
          TAG,
          "yt-dlp track fallback succeeded (task=$cleanTaskId, format=$formatSelector, audio=$isAudio, bytes=$finalSize)",
        )
        true
      } else {
        val errDetail = response.err.orEmpty().trim().take(240)
        Log.w(
          TAG,
          "yt-dlp track fallback exited code=${response.exitCode} (task=$cleanTaskId, format=$formatSelector): $errDetail",
        )
        false
      }
    }.getOrElse { err ->
      Log.w(TAG, "yt-dlp track fallback failed (task=$cleanTaskId, format=$formatSelector): ${err.message}")
      false
    }
  }

  private fun parseTotalBytesFromProgressLine(line: String?): Long {
    if (line.isNullOrBlank()) return 0L
    val match = TOTAL_SIZE_REGEX.find(line) ?: return 0L
    val value = match.groupValues.getOrNull(1)?.toDoubleOrNull() ?: return 0L
    val unit = match.groupValues.getOrNull(2)?.lowercase(Locale.US) ?: return 0L
    val multiplier =
      when (unit) {
        "b" -> 1.0
        "kb" -> 1_000.0
        "kib" -> 1_024.0
        "mb" -> 1_000_000.0
        "mib" -> 1_048_576.0
        "gb" -> 1_000_000_000.0
        "gib" -> 1_073_741_824.0
        "tb" -> 1_000_000_000_000.0
        "tib" -> 1_099_511_627_776.0
        else -> return 0L
      }
    return (value * multiplier).toLong().coerceAtLeast(0L)
  }

  private fun isAuthOrBotGateError(errorText: String): Boolean {
    val lower = errorText.lowercase(Locale.US)
    return lower.contains("sign in to confirm") ||
      lower.contains("login_required") ||
      lower.contains("age-restricted") ||
      lower.contains("confirm your age") ||
      lower.contains("not a bot") ||
      lower.contains("sign in")
  }

  private fun isSafeHttpUrl(raw: String): Boolean {
    val trimmed = raw.trim()
    if (trimmed.isEmpty() || trimmed.startsWith("-")) return false
    if (trimmed.any { it.isISOControl() || it.isWhitespace() }) return false
    val lower = trimmed.lowercase(Locale.US)
    return lower.startsWith("https://") || lower.startsWith("http://")
  }
}
