package com.oneforall.oneforall.bridge

import android.content.Context
import android.os.Process
import android.os.SystemClock
import android.util.Log
import android.webkit.CookieManager
import com.oneforall.oneforall.nativebridge.NativeRustBridge
import com.oneforall.oneforall.ui.browser.BrowserTabManager
import com.yausername.youtubedl_android.YoutubeDL
import com.yausername.youtubedl_android.YoutubeDLRequest
import java.io.File
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap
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
 * - Uses a persistent on-disk `--cache-dir <cacheDir>/ytdlp_cache` so `yt-dlp` + `yt-dlp-ejs`
 *   reuse YouTube's `base.js` and solved JS challenge functions across videos instead of
 *   re-downloading/re-solving (~22s) on every fetch. Cache is cleared ONLY on player URL or
 *   signature extraction errors.
 * - Uses the fast `tv` client profile (`youtube:player_client=tv;skip=translated_subs`) with
 *   QuickJS (`--js-runtimes quickjs:<nativeLibraryDir>/libqjs.so`) as the primary path (NEVER
 *   passing `player_skip=webpage,configs`), falling back cleanly to cookies on auth gates or
 *   default `yt-dlp` clients (`youtube:skip=translated_subs`) on player/empty-format errors.
 * - Uses ONLY `:library:0.18.1` (zero `FFmpeg` AAR calls; never passes `+` merge selectors).
 */
object YtDlpEngineBridge {
  private const val TAG = "YtDlpEngineBridge"
  private const val UPDATE_STAMP_FILE = "yt_dlp_last_update_ts"
  private const val COOKIES_CACHE_FILE = "yt_cookies.txt"
  private const val YTDLP_CACHE_DIR_NAME = "ytdlp_cache"
  private const val UPDATE_INTERVAL_MS = 12L * 60L * 60L * 1000L
  private const val PROGRESS_EMIT_INTERVAL_MS = 200L
  private const val PRIMARY_EXTRACTOR_ARGS = "youtube:player_client=tv;skip=translated_subs"
  private const val DEFAULT_CLIENTS_EXTRACTOR_ARGS = "youtube:skip=translated_subs"

  private val LOGIN_COOKIE_NAMES =
    setOf("SID", "HSID", "SSID", "SAPISID", "__Secure-3PSID")

  // Lazily compiled so attachApplicationContext() during Application.onCreate() does zero regex work
  private val validFormatIdRegex by lazy(LazyThreadSafetyMode.PUBLICATION) {
    Regex("^[A-Za-z0-9_+.-]{1,64}$")
  }
  private val safeHostRegex by lazy(LazyThreadSafetyMode.PUBLICATION) {
    Regex("^[A-Za-z0-9._:\\[\\]-]{1,128}$")
  }
  private val totalSizeRegex by lazy(LazyThreadSafetyMode.PUBLICATION) {
    Regex(
      """of\s+~?\s*([0-9]+(?:\.[0-9]+)?)\s*(KiB|MiB|GiB|TiB|KB|MB|GB|TB|B)\b""",
      RegexOption.IGNORE_CASE,
    )
  }

  private data class ActiveFetchState(
    val videoId: String?,
    val processId: String,
  )

  private data class TrackAttemptResult(
    val succeeded: Boolean,
    val errorText: String = "",
  )

  private val bgScope by lazy(LazyThreadSafetyMode.PUBLICATION) {
    CoroutineScope(SupervisorJob() + Dispatchers.IO)
  }
  private val initMutex by lazy(LazyThreadSafetyMode.PUBLICATION) { Mutex() }
  private val updateLock = Any()
  private val updateScheduled = AtomicBoolean(false)
  private val emergencyUpdateAttempted = AtomicBoolean(false)
  private val procSeq = AtomicLong(0L)
  private val activeFetchState = AtomicReference<ActiveFetchState?>(null)
  private val activeDownloadProcs = ConcurrentHashMap<String, String>()
  private val orbotProxyUrl = AtomicReference<String?>(null)

  @Volatile private var appContext: Context? = null
  @Volatile private var initialized: Boolean = false

  fun attachApplicationContext(context: Context) {
    appContext = context.applicationContext
  }

  /**
   * Synchronizes the user's explicit Orbot Tor SOCKS5h toggle into `yt-dlp`.
   * `--proxy` is passed ONLY when [enabled] is `true`; clearnet YouTube fetches never route
   * over Tor when Orbot is OFF.
   */
  fun setOrbotProxy(enabled: Boolean, host: String = "127.0.0.1", socksPort: Int = 9050) {
    if (!enabled) {
      orbotProxyUrl.set(null)
      return
    }
    val cleanHost = host.trim().ifEmpty { "127.0.0.1" }
    val safeHost = if (safeHostRegex.matches(cleanHost)) cleanHost else "127.0.0.1"
    val safePort = socksPort.coerceIn(1, 65535)
    orbotProxyUrl.set("socks5h://$safeHost:$safePort")
  }

  private fun resolveQuickJsBinary(ctx: Context): File? {
    val nativeDir = ctx.applicationInfo?.nativeLibraryDir ?: return null
    val qjsFile = File(nativeDir, "libqjs.so")
    return qjsFile.takeIf { it.exists() && it.canExecute() }
  }

  private fun resolveYtDlpCacheDir(ctx: Context): File =
    File(ctx.cacheDir, YTDLP_CACHE_DIR_NAME).apply {
      if (!exists()) {
        mkdirs()
      }
    }

  private fun clearYtDlpCacheDir(ctx: Context) {
    runCatching {
      val dir = File(ctx.cacheDir, YTDLP_CACHE_DIR_NAME)
      if (dir.exists()) {
        dir.deleteRecursively()
      }
      dir.mkdirs()
      Log.i(TAG, "Cleared yt-dlp persistent cache dir after player/signature error")
    }.onFailure { err ->
      Log.w(TAG, "Failed to clear yt-dlp cache dir: ${err.message}")
    }
  }

  /**
   * Thread-safe lazy background initialization of embedded CPython + `yt-dlp` + QuickJS (`libqjs.so`).
   * Never blocks the main thread; logs the exact `yt-dlp` version and `libqjs.so` path, then
   * schedules a non-blocking STABLE (fallback NIGHTLY) auto-update check at most once every 12h.
   */
  suspend fun ensureInitialized(context: Context): Boolean {
    val ctx = context.applicationContext
    appContext = ctx
    if (initialized) {
      scheduleBackgroundUpdate(ctx)
      return true
    }
    return withContext(Dispatchers.IO) {
      initMutex.withLock {
        if (initialized) {
          scheduleBackgroundUpdate(ctx)
          return@withLock true
        }
        val ok =
          runCatching {
            YoutubeDL.getInstance().init(ctx)
            resolveYtDlpCacheDir(ctx)
            initialized = true
            val version = runCatching { YoutubeDL.getInstance().version(ctx) }.getOrNull().orEmpty()
            val qjsFile = File(ctx.applicationInfo.nativeLibraryDir, "libqjs.so")
            Log.i(
              TAG,
              "Embedded youtubedl-android initialized (yt-dlp=${version.ifBlank { "unknown" }}, " +
                "qjsExists=${qjsFile.exists()}, qjsExec=${qjsFile.canExecute()}, qjsPath=${qjsFile.absolutePath})",
            )
            true
          }.onFailure { err ->
            Log.e(TAG, "Failed to initialize embedded youtubedl-android: ${err.message}", err)
          }.getOrDefault(false)
        if (ok) {
          scheduleBackgroundUpdate(ctx)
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

  private fun scheduleBackgroundUpdate(ctx: Context) {
    if (!updateScheduled.compareAndSet(false, true)) return
    bgScope.launch {
      runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND) }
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
        if (runYoutubeDlSelfUpdate(ctx, reason = "background_12h")) {
          recordUpdateSuccessTimestamp(stampFile, nowMs)
        }
      }.onFailure { err ->
        Log.w(TAG, "Background yt-dlp update skipped: ${err.message}")
      }
    }
  }

  private fun recordUpdateSuccessTimestamp(stampFile: File, nowMs: Long) {
    runCatching {
      stampFile.parentFile?.mkdirs()
      stampFile.writeText(nowMs.toString())
    }
  }

  /**
   * Updates the bundled `yt-dlp` binary via `UpdateChannel.STABLE` (falling back to
   * `UpdateChannel.NIGHTLY` if `STABLE` fails) and logs the exact [YoutubeDL.UpdateStatus] and
   * resulting `yt-dlp` version. Returns `true` if either channel completed without throwing.
   */
  private fun runYoutubeDlSelfUpdate(ctx: Context, reason: String): Boolean =
    synchronized(updateLock) {
      val stableResult =
        runCatching {
          YoutubeDL.getInstance().updateYoutubeDL(ctx, YoutubeDL.UpdateChannel.STABLE)
        }
      if (stableResult.isSuccess) {
        val status = stableResult.getOrNull()
        val ver = runCatching { YoutubeDL.getInstance().version(ctx) }.getOrNull().orEmpty()
        Log.i(
          TAG,
          "yt-dlp STABLE update ($reason) completed: status=$status, version=${ver.ifBlank { "unknown" }}",
        )
        return@synchronized true
      }

      Log.w(
        TAG,
        "yt-dlp STABLE update ($reason) failed (${stableResult.exceptionOrNull()?.message}); trying NIGHTLY",
      )
      val nightlyResult =
        runCatching {
          YoutubeDL.getInstance().updateYoutubeDL(ctx, YoutubeDL.UpdateChannel.NIGHTLY)
        }
      if (nightlyResult.isSuccess) {
        val status = nightlyResult.getOrNull()
        val ver = runCatching { YoutubeDL.getInstance().version(ctx) }.getOrNull().orEmpty()
        Log.i(
          TAG,
          "yt-dlp NIGHTLY update ($reason) completed: status=$status, version=${ver.ifBlank { "unknown" }}",
        )
        return@synchronized true
      }

      Log.w(
        TAG,
        "yt-dlp NIGHTLY update ($reason) failed: ${nightlyResult.exceptionOrNull()?.message}",
      )
      false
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
        val secure =
          if (name.startsWith("__Secure-") || name.startsWith("__Host-")) "TRUE" else "FALSE"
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
   * Cancels any currently running metadata `--dump-single-json` probe unconditionally (e.g. when
   * leaving YouTube, closing the tab, or tapping manual Refresh).
   */
  fun cancelActiveFetch() {
    val prev = activeFetchState.getAndSet(null) ?: return
    destroyProcessSafe(prev.processId)
  }

  /**
   * Cancels an active metadata probe ONLY if it is for a DIFFERENT YouTube [videoId].
   * Never kills an already in-flight fetch for the same video.
   */
  fun cancelActiveFetchIfDifferent(videoId: String?) {
    val cleanVid = videoId?.trim()?.takeIf { it.isNotEmpty() }
    if (cleanVid == null) {
      cancelActiveFetch()
      return
    }
    val current = activeFetchState.get() ?: return
    if (current.videoId != cleanVid && activeFetchState.compareAndSet(current, null)) {
      destroyProcessSafe(current.processId)
    }
  }

  /**
   * Terminates an active `yt-dlp` subprocess by process ID or Rust task ID.
   * Resolves the exact monotonic `dl_<taskId>_<seq>` ID from [activeDownloadProcs] first so
   * task cancellations/deletions always hit the live subprocess.
   */
  fun cancelProcess(processId: String) {
    val cleanId = processId.trim()
    if (cleanId.isEmpty() || !initialized) return
    val taskKey = cleanId.removePrefix("dl_")
    val candidates = linkedSetOf(cleanId)
    if (taskKey.isNotEmpty()) {
      activeDownloadProcs.remove(taskKey)?.let { candidates.add(it) }
      candidates.add(taskKey)
      candidates.add("dl_$taskKey")
    }
    candidates.forEach(::destroyProcessSafe)
  }

  private fun destroyProcessSafe(processId: String) {
    if (processId.isBlank() || !initialized) return
    runCatching { YoutubeDL.getInstance().destroyProcessById(processId) }
  }

  private fun nextUniqueFetchProcessId(requestedId: String?): String {
    val seq = procSeq.incrementAndGet()
    val base = requestedId?.trim().orEmpty().ifEmpty { "yt_fetch" }
    return "${base}_$seq"
  }

  private fun allocateDownloadProcessId(taskKey: String): String {
    val nextId = "dl_${taskKey}_${procSeq.incrementAndGet()}"
    val previousId = activeDownloadProcs.put(taskKey, nextId)
    if (previousId != null && previousId != nextId) {
      destroyProcessSafe(previousId)
    }
    return nextId
  }

  /**
   * Runs `yt-dlp --dump-single-json` with persistent `--cache-dir <cacheDir>/ytdlp_cache`,
   * QuickJS (`--js-runtimes quickjs:<nativeLibraryDir>/libqjs.so`), and the fast `tv` client
   * profile (`youtube:player_client=tv;skip=translated_subs`) on the primary path.
   *
   * Targeted fallbacks run ONLY when primary fails or yields an empty formats array:
   * - Auth / bot / age gate: retries ONCE with WebView cookies (if not already sent).
   * - Player URL / signature error / extraction error / empty formats: clears `ytdlp_cache` ONLY
   *   when error indicates player/signature failure, then retries ONCE with default `yt-dlp`
   *   clients (`youtube:skip=translated_subs`) + QuickJS, and runs a one-time session self-update
   *   if player/extractor error still persists.
   */
  fun fetchInfoJson(
    url: String,
    processId: String = "yt_fetch",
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

    val incomingVideoId = BrowserTabManager.extractYouTubeVideoId(cleanUrl)
    val qjsFile = resolveQuickJsBinary(ctx)
    val cacheDir = resolveYtDlpCacheDir(ctx)
    val primaryProcId = nextUniqueFetchProcessId(processId)
    val primaryState = ActiveFetchState(videoId = incomingVideoId, processId = primaryProcId)
    val previousState = activeFetchState.getAndSet(primaryState)
    if (
      previousState != null &&
        previousState.processId != primaryProcId &&
        (incomingVideoId == null || previousState.videoId != incomingVideoId)
    ) {
      destroyProcessSafe(previousState.processId)
    }

    var trackedState = primaryState
    fun advanceTrackedProcess(): String {
      val nextId = nextUniqueFetchProcessId(processId)
      val nextState = ActiveFetchState(videoId = incomingVideoId, processId = nextId)
      activeFetchState.compareAndSet(trackedState, nextState)
      trackedState = nextState
      return nextId
    }

    return try {
      val explicitCookies =
        cookiesPathOverride
          ?.trim()
          ?.takeIf { it.isNotEmpty() && !it.startsWith("-") && File(it).isFile }
          ?.let(::File)
      var activeCookies = explicitCookies ?: exportYouTubeCookiesIfLoggedIn(ctx)

      // 1. Fast Primary Path: TV client + persistent disk cache + QuickJS (no player_skip)
      var lastResult =
        executeDumpSingleJson(
          cleanUrl = cleanUrl,
          processId = primaryProcId,
          cacheDir = cacheDir,
          qjsFile = qjsFile,
          cookiesFile = activeCookies,
          extractorArgs = PRIMARY_EXTRACTOR_ARGS,
        )
      if (hasValidNonEmptyFormats(lastResult)) {
        return lastResult
      }

      val primaryReturnedEmptyFormats = !lastResult.startsWith("__ERR__:")

      // 2. Targeted Auth / Bot / Age-Gate fallback: retry ONCE with WebView cookies if not sent
      if (!primaryReturnedEmptyFormats && isAuthOrBotError(lastResult) && activeCookies == null) {
        val webCookies = exportYouTubeCookiesInternal(ctx, requireLoginCookies = false)
        if (webCookies != null) {
          activeCookies = webCookies
          val retryProcId = advanceTrackedProcess()
          Log.i(TAG, "Retrying yt-dlp fetch with WebView cookies after auth/bot gate (proc=$retryProcId)")
          val cookieAttempt =
            executeDumpSingleJson(
              cleanUrl = cleanUrl,
              processId = retryProcId,
              cacheDir = cacheDir,
              qjsFile = qjsFile,
              cookiesFile = webCookies,
              extractorArgs = PRIMARY_EXTRACTOR_ARGS,
            )
          if (hasValidNonEmptyFormats(cookieAttempt)) {
            return cookieAttempt
          }
          lastResult = cookieAttempt
        }
      }

      // 3. Targeted Default-Clients Fallback: run ONCE if TV client returned empty formats or
      //    failed with player/signature/extraction error (clearing cache ONLY on player/sig errors)
      val shouldTryDefaultClients =
        primaryReturnedEmptyFormats ||
          !lastResult.startsWith("__ERR__:") ||
          isExtractorOrPlayerError(lastResult) ||
          isAuthOrBotError(lastResult)

      if (shouldTryDefaultClients) {
        if (isCacheInvalidationError(lastResult)) {
          clearYtDlpCacheDir(ctx)
        }
        val defaultProcId = advanceTrackedProcess()
        Log.i(
          TAG,
          "TV client fallback -> retrying with default yt-dlp clients '$DEFAULT_CLIENTS_EXTRACTOR_ARGS' (proc=$defaultProcId)",
        )
        val defaultAttempt =
          executeDumpSingleJson(
            cleanUrl = cleanUrl,
            processId = defaultProcId,
            cacheDir = resolveYtDlpCacheDir(ctx),
            qjsFile = qjsFile,
            cookiesFile = activeCookies,
            extractorArgs = DEFAULT_CLIENTS_EXTRACTOR_ARGS,
          )
        if (hasValidNonEmptyFormats(defaultAttempt)) {
          return defaultAttempt
        }
        lastResult = defaultAttempt

        // 4. One-time session self-update recovery ONLY if player/extractor failure persists
        if (isExtractorOrPlayerError(lastResult) && emergencyUpdateAttempted.compareAndSet(false, true)) {
          if (isCacheInvalidationError(lastResult)) {
            clearYtDlpCacheDir(ctx)
          }
          Log.i(TAG, "Persistent player/extractor error; running one-time session yt-dlp update")
          if (runYoutubeDlSelfUpdate(ctx, reason = "player_url_recovery")) {
            recordUpdateSuccessTimestamp(
              File(ctx.noBackupFilesDir, UPDATE_STAMP_FILE),
              System.currentTimeMillis(),
            )
            val postUpdateProcId = advanceTrackedProcess()
            val postUpdateAttempt =
              executeDumpSingleJson(
                cleanUrl = cleanUrl,
                processId = postUpdateProcId,
                cacheDir = resolveYtDlpCacheDir(ctx),
                qjsFile = qjsFile,
                cookiesFile = activeCookies,
                extractorArgs = DEFAULT_CLIENTS_EXTRACTOR_ARGS,
              )
            if (hasValidNonEmptyFormats(postUpdateAttempt)) {
              return postUpdateAttempt
            }
            lastResult = postUpdateAttempt
          }
        }
      }

      if (!lastResult.startsWith("__ERR__:")) {
        "__ERR__:No downloadable formats returned by yt-dlp"
      } else {
        lastResult
      }
    } finally {
      activeFetchState.compareAndSet(trackedState, null)
    }
  }

  private fun executeDumpSingleJson(
    cleanUrl: String,
    processId: String,
    cacheDir: File,
    qjsFile: File?,
    cookiesFile: File?,
    extractorArgs: String?,
  ): String {
    return runCatching {
      val proxy = orbotProxyUrl.get()
      val request =
        YoutubeDLRequest(cleanUrl).apply {
          addOption("--dump-single-json")
          addOption("--no-playlist")
          addOption("--no-warnings")
          addOption("--no-check-certificates")
          addOption("--skip-download")
          addOption("--no-write-subs")
          addOption("--no-write-auto-subs")
          addOption("--no-write-thumbnail")
          addOption("--cache-dir", cacheDir.absolutePath)
          addOption("--socket-timeout", "12")
          if (qjsFile != null) {
            addOption("--js-runtimes", "quickjs:${qjsFile.absolutePath}")
          }
          if (!extractorArgs.isNullOrBlank()) {
            addOption("--extractor-args", extractorArgs)
          }
          if (!proxy.isNullOrBlank()) {
            addOption("--proxy", proxy)
          }
          if (cookiesFile != null && cookiesFile.isFile) {
            addOption("--cookies", cookiesFile.absolutePath)
          }
        }
      val response = YoutubeDL.getInstance().execute(request, processId)
      val out = response.out.orEmpty().trim()
      if (out.isNotEmpty()) {
        out
      } else {
        val errDetail = sanitizeShortError(response.err.orEmpty())
        "__ERR__:${errDetail.ifEmpty { "yt-dlp returned empty JSON output" }}"
      }
    }.getOrElse { err ->
      val shortErr = sanitizeShortError(err.message.orEmpty())
      Log.w(TAG, "yt-dlp --dump-single-json failed for $cleanUrl: $shortErr")
      "__ERR__:${shortErr.ifEmpty { "yt-dlp metadata extraction failed" }}"
    }
  }

  /**
   * Bulletproof single-track fallback downloader invoked by Rust ONLY if Rust's fast direct 16-conn
   * HTTP engine encounters HTTP 403/410 or HLS/SABR on a specific YouTube track.
   *
   * - Always downloads a SINGLE video or audio track (NEVER passes a `+` merge selector requiring
   *   `ffmpeg`) so `AndroidMediaMuxerBridge` performs zero-reencode MP4/WebM muxing cleanly.
   * - Uses persistent `--cache-dir <cacheDir>/ytdlp_cache`, QuickJS `libqjs.so`, and
   *   `--concurrent-fragments 8`.
   * - Assigns a strictly unique monotonic process ID (`dl_<taskKey>_<seq>`) to every attempt so
   *   `Process ID already exists` can never occur on retries or resumes.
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
    if (
      cleanTaskId.isEmpty() ||
        !isSafeHttpUrl(cleanUrl) ||
        cleanOutput.isEmpty() ||
        cleanOutput.startsWith("-")
    ) {
      Log.w(TAG, "Rejected invalid yt-dlp fallback arguments for task=$cleanTaskId")
      return false
    }
    if (!validFormatIdRegex.matches(cleanFormat) || cleanFormat.startsWith("-") || cleanFormat.contains('+')) {
      Log.w(TAG, "Rejected invalid single-track yt-dlp formatId='$cleanFormat' for task=$cleanTaskId")
      return false
    }
    val ctx = appContext ?: return false
    if (!ensureInitializedBlocking(ctx)) {
      return false
    }

    val taskKey = cleanTaskId.removePrefix("dl_").ifEmpty { cleanTaskId }
    val outFile = File(cleanOutput)
    val qjsFile = resolveQuickJsBinary(ctx)
    val cacheDir = resolveYtDlpCacheDir(ctx)
    val initialCookies = exportYouTubeCookiesIfLoggedIn(ctx)

    // Attempt 1: exact requested single-track format ID using fast TV client + persistent cache
    val attempt1ProcId = allocateDownloadProcessId(taskKey)
    val attempt1 =
      executeDownloadTrackAttempt(
        cleanTaskId = cleanTaskId,
        taskKey = taskKey,
        processId = attempt1ProcId,
        cleanUrl = cleanUrl,
        formatSelector = cleanFormat,
        outFile = outFile,
        cacheDir = cacheDir,
        qjsFile = qjsFile,
        cookiesFile = initialCookies,
        extractorArgs = PRIMARY_EXTRACTOR_ARGS,
        isAudio = isAudio,
      )
    if (attempt1.succeeded) {
      return true
    }

    if (isCacheInvalidationError(attempt1.errorText)) {
      clearYtDlpCacheDir(ctx)
    }

    // Attempt 2: single-track safe selector with default yt-dlp clients (strictly NO '+' merge)
    val retrySelector =
      if (isAudio) {
        "bestaudio[ext=m4a]/bestaudio"
      } else {
        "bestvideo[height<=1080][ext=mp4]/best[height<=1080]/best"
      }
    val retryCookies =
      if (initialCookies != null) {
        initialCookies
      } else if (isAuthOrBotError(attempt1.errorText)) {
        exportYouTubeCookiesInternal(ctx, requireLoginCookies = false)
      } else {
        null
      }
    val attempt2ProcId = allocateDownloadProcessId(taskKey)
    Log.i(
      TAG,
      "Retrying yt-dlp single-track fallback with selector='$retrySelector' " +
        "(task=$cleanTaskId, proc=$attempt2ProcId, origFormat=$cleanFormat)",
    )
    return executeDownloadTrackAttempt(
      cleanTaskId = cleanTaskId,
      taskKey = taskKey,
      processId = attempt2ProcId,
      cleanUrl = cleanUrl,
      formatSelector = retrySelector,
      outFile = outFile,
      cacheDir = resolveYtDlpCacheDir(ctx),
      qjsFile = qjsFile,
      cookiesFile = retryCookies,
      extractorArgs = DEFAULT_CLIENTS_EXTRACTOR_ARGS,
      isAudio = isAudio,
    ).succeeded
  }

  private fun executeDownloadTrackAttempt(
    cleanTaskId: String,
    taskKey: String,
    processId: String,
    cleanUrl: String,
    formatSelector: String,
    outFile: File,
    cacheDir: File,
    qjsFile: File?,
    cookiesFile: File?,
    extractorArgs: String?,
    isAudio: Boolean,
  ): TrackAttemptResult {
    return try {
      runCatching {
        outFile.parentFile?.mkdirs()
        if (outFile.exists()) {
          outFile.delete()
        }

        val proxy = orbotProxyUrl.get()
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
            addOption("--cache-dir", cacheDir.absolutePath)
            addOption("--newline")
            addOption("--concurrent-fragments", "8")
            if (qjsFile != null) {
              addOption("--js-runtimes", "quickjs:${qjsFile.absolutePath}")
            }
            if (!extractorArgs.isNullOrBlank()) {
              addOption("--extractor-args", extractorArgs)
            }
            if (!proxy.isNullOrBlank()) {
              addOption("--proxy", proxy)
            }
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
          TrackAttemptResult(succeeded = true)
        } else {
          val errDetail = sanitizeShortError(response.err.orEmpty())
          Log.w(
            TAG,
            "yt-dlp track fallback exited code=${response.exitCode} (task=$cleanTaskId, format=$formatSelector): $errDetail",
          )
          TrackAttemptResult(succeeded = false, errorText = errDetail)
        }
      }.getOrElse { err ->
        val errMsg = sanitizeShortError(err.message.orEmpty())
        Log.w(TAG, "yt-dlp track fallback failed (task=$cleanTaskId, format=$formatSelector): $errMsg")
        TrackAttemptResult(succeeded = false, errorText = errMsg)
      }
    } finally {
      activeDownloadProcs.remove(taskKey, processId)
    }
  }

  /**
   * Lightweight non-parsing sanity check verifying `yt-dlp --dump-single-json` returned a JSON
   * payload with a non-empty `formats` list (all real JSON parsing stays strictly in Rust).
   */
  private fun hasValidNonEmptyFormats(rawOutput: String): Boolean {
    if (rawOutput.isBlank() || rawOutput.startsWith("__ERR__:")) return false
    if (!rawOutput.startsWith("{")) return false
    val formatsIdx = rawOutput.indexOf("\"formats\"")
    if (formatsIdx < 0) return false
    val bracketIdx = rawOutput.indexOf('[', formatsIdx + 9)
    if (bracketIdx < 0) return false
    var cursor = bracketIdx + 1
    while (cursor < rawOutput.length && rawOutput[cursor].isWhitespace()) {
      cursor++
    }
    return cursor < rawOutput.length && rawOutput[cursor] != ']'
  }

  private fun isAuthOrBotError(errorText: String): Boolean {
    val lower = errorText.lowercase(Locale.US)
    return lower.contains("sign in to confirm") ||
      lower.contains("confirm you") ||
      lower.contains("cookies") ||
      lower.contains("age-restricted") ||
      lower.contains("confirm your age") ||
      lower.contains("login_required") ||
      lower.contains("not a bot")
  }

  private fun isCacheInvalidationError(errorText: String): Boolean {
    val lower = errorText.lowercase(Locale.US)
    return lower.contains("no player url available") ||
      lower.contains("signature extraction failed") ||
      lower.contains("nsig extraction failed")
  }

  private fun isExtractorOrPlayerError(errorText: String): Boolean {
    val lower = errorText.lowercase(Locale.US)
    return lower.contains("no player url available") ||
      lower.contains("unable to extract") ||
      lower.contains("failed to extract") ||
      lower.contains("signature extraction") ||
      lower.contains("nsig extraction") ||
      lower.contains("requested format is not available")
  }

  private fun sanitizeShortError(raw: String): String {
    val firstLine =
      raw.lineSequence()
        .map { it.trim() }
        .firstOrNull { it.startsWith("ERROR:", ignoreCase = true) || it.isNotEmpty() }
        .orEmpty()
    val cleaned = firstLine.substringBefore("; please report this issue").trim()
    return cleaned.take(240)
  }

  private fun parseTotalBytesFromProgressLine(line: String?): Long {
    if (line.isNullOrBlank()) return 0L
    val match = totalSizeRegex.find(line) ?: return 0L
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

  private fun isSafeHttpUrl(raw: String): Boolean {
    val trimmed = raw.trim()
    if (trimmed.isEmpty() || trimmed.startsWith("-")) return false
    if (trimmed.any { it.isISOControl() || it.isWhitespace() }) return false
    val lower = trimmed.lowercase(Locale.US)
    return lower.startsWith("https://") || lower.startsWith("http://")
  }
}
