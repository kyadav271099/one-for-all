package com.oneforall.oneforall.bridge

import android.content.Context
import android.net.Uri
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
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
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
 *   live in Kotlin — raw JSON stdout and raw progress byte counts are forwarded directly into the
 *   native Rust core.
 * - Uses a persistent on-disk `--cache-dir <noBackupFilesDir>/ytdlp_cache` so `yt-dlp` + `yt-dlp-ejs`
 *   reuse YouTube's `base.js` and solved JS challenge functions across runs instead of
 *   re-downloading/re-solving (~22s) on every fetch. Cache is NOT cleared on startup; it is cleared
 *   ONLY on player URL or signature extraction errors (or Strategy 2 recovery).
 * - Thin single-strategy runner controlled by Rust's 3-strategy extraction ladder:
 *   - Strategy 0: Uses `youtube:player_client=tv,web_safari,mweb,web;skip=translated_subs;player_skip=configs,initial_data`
 *     (adding `po_token=mweb.gvs+<pot>` when a live WebView PO token is present), plus slim JSON
 *     projection via `--skip-download --print "%(.{id,title,duration,thumbnail,webpage_url,uploader,channel,formats})j"`
 *     (with automatic one-shot fallback to `--dump-single-json` if `--print` produces empty/non-JSON
 *     output), `--no-playlist`, `--no-write-subs`, `--no-write-auto-subs`, `--no-write-thumbnail`,
 *     `--no-write-comments`, `--no-check-formats`, `--socket-timeout 10`, `--retries 1`,
 *     persistent `--cache-dir <noBackupFilesDir>/ytdlp_cache`, QuickJS
 *     (`--js-runtimes quickjs:<libqjs.so>`), and `--remote-components ejs:github`.
 *   - Strategy 1: HLS-enabled `youtube:player_client=web_safari,ios,tv,web` with unrestricted
 *     `--dump-single-json` + persistent `--cache-dir` + QuickJS + `--remote-components ejs:github`.
 *   - Strategy 2: Clears `ytdlp_cache`, attaches WebView cookies if present, and runs unrestricted
 *     default `yt-dlp` clients (`--dump-single-json`) + QuickJS.
 * - Keeps zero `--no-call-home` flags, preserves direct clearnet routing for clearnet YouTube, and
 *   updates outdated or `unknown` bundled `yt-dlp` once per session on startup or on HTTP 403.
 */
object YtDlpEngineBridge {
  private const val TAG = "YtDlpEngineBridge"
  private const val UPDATE_STAMP_FILE = "yt_dlp_last_update_ts"
  private const val COOKIES_CACHE_FILE = "yt_cookies.txt"
  private const val YTDLP_CACHE_DIR_NAME = "ytdlp_cache"
  private const val MIN_YTDLP_VERSION = "2026.01.01"
  private const val UPDATE_INTERVAL_MS = 12L * 60L * 60L * 1000L
  private const val BACKGROUND_UPDATE_DELAY_MS = 30_000L
  private const val PROGRESS_EMIT_INTERVAL_MS = 200L
  private const val STRATEGY0_EXTRACTOR_SKIP_SUFFIX =
    "skip=translated_subs;player_skip=configs,initial_data"
  private const val DEFAULT_CLIENTS_EXTRACTOR_ARGS =
    "youtube:player_client=tv,web_safari,mweb,web;$STRATEGY0_EXTRACTOR_SKIP_SUFFIX"
  private const val STRATEGY1_EXTRACTOR_ARGS =
    "youtube:player_client=web_safari,ios,tv,web"
  private const val TRACK_FALLBACK_ATTEMPT1_EXTRACTOR_ARGS =
    "youtube:player_client=tv,web_safari,web,mweb;skip=translated_subs"
  private const val TRACK_FALLBACK_ATTEMPT2_EXTRACTOR_ARGS =
    "youtube:player_client=web_safari,ios,tv;skip=translated_subs"
  private const val TRACK_FALLBACK_ATTEMPT3_EXTRACTOR_ARGS =
    "youtube:player_client=web_safari,ios,web"
  private const val SLIM_JSON_PRINT_TEMPLATE =
    "%(.{id,title,duration,thumbnail,webpage_url,uploader,channel,formats})j"
  private val ALLOWED_FORWARD_HEADERS = setOf("referer", "user-agent", "origin")

  private val LOGIN_COOKIE_NAMES =
    setOf("SID", "HSID", "SSID", "SAPISID", "__Secure-3PSID")
  private val VIDEO_4K_ITAGS = setOf("401", "313", "315", "337", "571")
  private val VIDEO_2K_ITAGS = setOf("400", "271", "308", "336")
  private const val MAX_ERROR_SUMMARY_CHARS = 400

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
    val seq: Long,
    val videoId: String?,
    @Volatile var processId: String,
    val isDownloadPinned: Boolean,
    val exitedLatch: CountDownLatch = CountDownLatch(1),
  )

  private data class TrackAttemptResult(
    val succeeded: Boolean,
    val cancelled: Boolean = false,
    val errorText: String = "",
  )

  private val bgScope by lazy(LazyThreadSafetyMode.PUBLICATION) {
    CoroutineScope(SupervisorJob() + Dispatchers.IO)
  }
  private val initMutex by lazy(LazyThreadSafetyMode.PUBLICATION) { Mutex() }
  private val fetchSlotLock = Any()
  private val updateLock = Any()
  private val updateScheduled = AtomicBoolean(false)
  private val sessionUpdateAttempted = AtomicBoolean(false)
  private val sessionUpdateUpdated = AtomicBoolean(false)
  private val updateInProgress = AtomicBoolean(false)
  private val remoteComponentsSupported = AtomicBoolean(true)
  private val procSeq = AtomicLong(0L)
  private val activeFetchSeq = AtomicLong(0L)
  private val activeFetchVideoId = AtomicReference<String?>(null)
  private val activeFetchState = AtomicReference<ActiveFetchState?>(null)
  private val activeDownloadProcs = ConcurrentHashMap<String, String>()
  private val cancelledProcessIds = ConcurrentHashMap.newKeySet<String>()
  private val pinnedVideoIds: ConcurrentHashMap.KeySetView<String, Boolean> =
    ConcurrentHashMap.newKeySet<String>()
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

  /**
   * Synchronizes Rust's ref-counted download-pinned YouTube video IDs so speculative browse/preview
   * probes or tab switches never destroy an active download's `yt-dlp` metadata resolve process.
   */
  fun setVideoPinned(videoId: String, pinned: Boolean) {
    val cleanVid = videoId.trim()
    if (cleanVid.isEmpty()) return
    if (pinned) {
      pinnedVideoIds.add(cleanVid)
    } else {
      pinnedVideoIds.remove(cleanVid)
    }
  }

  private fun isStatePinned(state: ActiveFetchState): Boolean =
    state.isDownloadPinned || (state.videoId != null && pinnedVideoIds.contains(state.videoId))

  private fun resolveQuickJsBinary(ctx: Context): File? {
    val nativeDir = ctx.applicationInfo?.nativeLibraryDir ?: return null
    val qjsFile = File(nativeDir, "libqjs.so")
    return qjsFile.takeIf { it.exists() && it.canExecute() }
  }

  private fun resolveYtDlpCacheDir(ctx: Context): File =
    File(ctx.noBackupFilesDir, YTDLP_CACHE_DIR_NAME).apply {
      if (!exists()) {
        mkdirs()
      }
    }

  private fun clearYtDlpCacheDir(ctx: Context) {
    runCatching {
      val dir = File(ctx.noBackupFilesDir, YTDLP_CACHE_DIR_NAME)
      if (dir.exists()) {
        dir.listFiles()?.forEach { child -> child.deleteRecursively() }
      } else {
        dir.mkdirs()
      }
      Log.i(TAG, "Cleared yt-dlp persistent cache dir (${dir.absolutePath})")
    }.onFailure { err ->
      Log.w(TAG, "Failed to clear yt-dlp cache dir: ${err.message}")
    }
  }

  /**
   * Thread-safe lazy background initialization of embedded CPython + `yt-dlp` + QuickJS (`libqjs.so`).
   * Never blocks the main thread; logs the exact `yt-dlp` version and `libqjs.so` path. If the
   * bundled binary reports `unknown` or is older than [MIN_YTDLP_VERSION], starts a single
   * immediate non-blocking STABLE update; otherwise schedules a 12h background check.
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
        var initVersion: String? = null
        val ok =
          runCatching {
            YoutubeDL.getInstance().init(ctx)
            resolveYtDlpCacheDir(ctx)
            initialized = true
            val version = runCatching { YoutubeDL.getInstance().version(ctx) }.getOrNull().orEmpty()
            initVersion = version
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
          if (isYtDlpVersionOutdated(initVersion)) {
            triggerImmediateStartupUpdate(ctx, initVersion)
          } else {
            scheduleBackgroundUpdate(ctx)
          }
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

  /**
   * Returns `true` when the bundled `yt-dlp` version is missing, `unknown`, unparseable, or older
   * than [MIN_YTDLP_VERSION] (`2026.01.01`).
   */
  private fun isYtDlpVersionOutdated(version: String?): Boolean {
    val clean = version?.trim().orEmpty()
    if (clean.isEmpty() || clean.equals("unknown", ignoreCase = true)) {
      return true
    }
    val parts = clean.split('.').mapNotNull { segment -> segment.takeWhile { it.isDigit() }.toIntOrNull() }
    if (parts.size < 3) {
      return true
    }
    val minParts = MIN_YTDLP_VERSION.split('.').map { it.toInt() }
    for (i in 0 until 3) {
      if (parts[i] != minParts[i]) {
        return parts[i] < minParts[i]
      }
    }
    return false
  }

  private fun triggerImmediateStartupUpdate(ctx: Context, currentVersion: String?) {
    if (!sessionUpdateAttempted.compareAndSet(false, true)) return
    updateScheduled.set(true)
    bgScope.launch {
      runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND) }
      Log.i(
        TAG,
        "Bundled yt-dlp version '${currentVersion.orEmpty().ifBlank { "unknown" }}' is outdated (< $MIN_YTDLP_VERSION); updating immediately",
      )
      if (runYoutubeDlSelfUpdate(ctx, reason = "outdated_or_unknown_init")) {
        recordUpdateSuccessTimestamp(File(ctx.noBackupFilesDir, UPDATE_STAMP_FILE), System.currentTimeMillis())
      }
    }
  }

  /**
   * Once-per-session on-demand self-update triggered when a YouTube extraction or single-track
   * fallback hits `HTTP Error 403` or `Requested format is not available`.
   * Returns `true` if `yt-dlp` was updated in this call (or by an in-flight startup update we
   * awaited), indicating the caller should retry with the freshly updated binary.
   */
  internal fun ensureUpToDateOn403(context: Context): Boolean {
    val ctx = context.applicationContext
    if (sessionUpdateAttempted.compareAndSet(false, true)) {
      Log.i(TAG, "Triggering once-per-session yt-dlp STABLE update after HTTP 403 / format error")
      val updated = runYoutubeDlSelfUpdate(ctx, reason = "on_demand_403")
      if (updated) {
        recordUpdateSuccessTimestamp(File(ctx.noBackupFilesDir, UPDATE_STAMP_FILE), System.currentTimeMillis())
      }
      return updated && sessionUpdateUpdated.get()
    }
    if (updateInProgress.get()) {
      Log.i(TAG, "Waiting for in-flight yt-dlp startup update before retrying after HTTP 403 / format error")
      synchronized(updateLock) {
        return sessionUpdateUpdated.get()
      }
    }
    return false
  }

  private fun scheduleBackgroundUpdate(ctx: Context) {
    if (sessionUpdateAttempted.get() || !updateScheduled.compareAndSet(false, true)) return
    bgScope.launch {
      delay(BACKGROUND_UPDATE_DELAY_MS)
      runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND) }
      runCatching {
        if (sessionUpdateAttempted.get()) {
          return@launch
        }
        val rustActiveDownloads =
          if (NativeRustBridge.isLoaded) {
            runCatching { NativeRustBridge.safeGetSnapshot().activeDownloads }.getOrDefault(0)
          } else {
            0
          }
        if (
          activeDownloadProcs.isNotEmpty() ||
            activeFetchState.get() != null ||
            rustActiveDownloads > 0
        ) {
          Log.i(TAG, "Skipping background yt-dlp update while download/fetch is active")
          return@launch
        }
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
        if (!sessionUpdateAttempted.compareAndSet(false, true)) {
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
      updateInProgress.set(true)
      try {
        val beforeVer = runCatching { YoutubeDL.getInstance().version(ctx) }.getOrNull().orEmpty()
        val stableResult =
          runCatching {
            YoutubeDL.getInstance().updateYoutubeDL(ctx, YoutubeDL.UpdateChannel.STABLE)
          }
        if (stableResult.isSuccess) {
          val status = stableResult.getOrNull()
          val ver = runCatching { YoutubeDL.getInstance().version(ctx) }.getOrNull().orEmpty()
          val binaryChanged =
            status?.name?.equals("DONE", ignoreCase = true) == true ||
              (ver.isNotBlank() && ver != beforeVer)
          if (binaryChanged) {
            sessionUpdateUpdated.set(true)
            remoteComponentsSupported.set(true)
          }
          Log.i(
            TAG,
            "yt-dlp STABLE update ($reason) completed: status=$status, version=${ver.ifBlank { "unknown" }} (prev=${beforeVer.ifBlank { "unknown" }})",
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
          val binaryChanged =
            status?.name?.equals("DONE", ignoreCase = true) == true ||
              (ver.isNotBlank() && ver != beforeVer)
          if (binaryChanged) {
            sessionUpdateUpdated.set(true)
            remoteComponentsSupported.set(true)
          }
          Log.i(
            TAG,
            "yt-dlp NIGHTLY update ($reason) completed: status=$status, version=${ver.ifBlank { "unknown" }} (prev=${beforeVer.ifBlank { "unknown" }})",
          )
          return@synchronized true
        }

        Log.w(
          TAG,
          "yt-dlp NIGHTLY update ($reason) failed: ${nightlyResult.exceptionOrNull()?.message}",
        )
        false
      } finally {
        updateInProgress.set(false)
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
   * Cancels any currently running speculative metadata `--dump-single-json` probe unconditionally
   * (e.g. when leaving YouTube, closing the tab, or tapping manual Refresh).
   * Pinned download resolves (`yt_dl_` or IDs in [pinnedVideoIds]) are preserved unless explicitly
   * cancelled via task ID.
   */
  fun cancelActiveFetch() {
    val prev =
      synchronized(fetchSlotLock) {
        val current = activeFetchState.get() ?: return
        if (isStatePinned(current)) return
        activeFetchSeq.incrementAndGet()
        activeFetchVideoId.set(null)
        activeFetchState.set(null)
        current
      }
    destroyProcessSafe(prev.processId)
  }

  /**
   * Cancels an active speculative metadata probe ONLY if it is for a DIFFERENT YouTube [videoId].
   * Never kills an already in-flight fetch for the same video or a pinned download resolve.
   */
  fun cancelActiveFetchIfDifferent(videoId: String?) {
    val cleanVid = videoId?.trim()?.takeIf { it.isNotEmpty() }
    if (cleanVid == null) {
      cancelActiveFetch()
      return
    }
    val prev =
      synchronized(fetchSlotLock) {
        val current = activeFetchState.get() ?: return
        if (isStatePinned(current) || current.videoId == cleanVid) return
        activeFetchSeq.incrementAndGet()
        activeFetchVideoId.set(null)
        activeFetchState.set(null)
        current
      }
    destroyProcessSafe(prev.processId)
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
    if (cancelledProcessIds.size > 128) {
      cancelledProcessIds.clear()
    }
    cancelledProcessIds.add(processId)
    runCatching { YoutubeDL.getInstance().destroyProcessById(processId) }
  }

  private fun isCancellationThrowable(processId: String, err: Throwable): Boolean {
    if (cancelledProcessIds.remove(processId)) {
      return true
    }
    var cur: Throwable? = err
    var depth = 0
    while (cur != null && depth < 8) {
      if (
        cur is YoutubeDL.CanceledException ||
          cur is InterruptedException ||
          cur is java.io.InterruptedIOException ||
          cur is kotlinx.coroutines.CancellationException
      ) {
        return true
      }
      val msg = cur.message?.lowercase(Locale.US).orEmpty()
      if (msg.contains("canceled") || msg.contains("cancelled") || msg.contains("interrupted")) {
        return true
      }
      cur = cur.cause
      depth += 1
    }
    return false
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
   * Canonicalizes YouTube `watch?v=<id>&list=...` radio/mix URLs down to the single video watch
   * URL so `yt-dlp` never wastes time inspecting mix/radio playlist parameters.
   */
  private fun stripYouTubePlaylistParamIfWatchUrl(cleanUrl: String, videoId: String?): String {
    if (videoId == null) return cleanUrl
    if (
      cleanUrl.contains("/watch?", ignoreCase = true) &&
        cleanUrl.contains("list=", ignoreCase = true)
    ) {
      return "https://www.youtube.com/watch?v=$videoId"
    }
    return cleanUrl
  }

  /**
   * Pure strategy-mapped single-invocation runner controlled strictly by Rust's 3-strategy
   * extraction ladder (`media_fetcher.rs`):
   * - `strategy == 0` (Fast Path): `youtube:player_client=tv,web_safari,mweb,web;skip=translated_subs;player_skip=configs,initial_data`
   *   (with `po_token=mweb.gvs+<pot>` when a live WebView PO token is available), slim JSON
   *   projection via `--skip-download --print "%(.{id,title,duration,thumbnail,webpage_url,uploader,channel,formats})j"`
   *   (with safe one-shot fallback to `--dump-single-json`), `--no-playlist`, `--no-write-subs`,
   *   `--no-write-auto-subs`, `--no-write-thumbnail`, `--no-write-comments`, `--no-check-formats`,
   *   `--socket-timeout 10`, `--retries 1`, persistent `--cache-dir`, QuickJS `libqjs.so`, and
   *   `--remote-components ejs:github`.
   * - `strategy == 1` (HLS-Enabled Multi-Client Fallback):
   *   `youtube:player_client=web_safari,ios,tv,web` + unrestricted `--dump-single-json` + persistent
   *   `--cache-dir` + QuickJS + `--remote-components ejs:github` + authenticated cookies if present.
   * - `strategy == 2` (Clean-Cache + Full WebView Cookies Recovery):
   *   Clears `ytdlp_cache`, passes `--no-cache-dir` + NO `--extractor-args` override + QuickJS +
   *   WebView cookies if ANY `youtube.com` cookies exist.
   *
   * ZERO JSON parsing and ZERO ad-hoc retry loops live in Kotlin.
   */
  fun fetchInfoJson(
    url: String,
    processId: String = "yt_fetch",
    strategy: Int = 0,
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
    val effectiveUrl = stripYouTubePlaylistParamIfWatchUrl(cleanUrl, incomingVideoId)
    val qjsFile = resolveQuickJsBinary(ctx)
    val isDownloadPinned =
      processId.trim().startsWith("yt_dl_") ||
        (incomingVideoId != null && pinnedVideoIds.contains(incomingVideoId))
    val uniqueProcId = nextUniqueFetchProcessId(processId)

    var mySeq: Long
    var currentState: ActiveFetchState
    var supersededState: ActiveFetchState?
    while (true) {
      var waitForPinned: ActiveFetchState? = null
      var slotAcquired = false
      mySeq = 0L
      supersededState = null
      currentState =
        ActiveFetchState(
          seq = 0L,
          videoId = incomingVideoId,
          processId = uniqueProcId,
          isDownloadPinned = isDownloadPinned,
        )
      synchronized(fetchSlotLock) {
        val existing = activeFetchState.get()
        val existingPinned = existing != null && isStatePinned(existing)
        // Never allow a speculative browse/preview probe to kill an active user-initiated download resolve.
        if (existingPinned && !isDownloadPinned) {
          Log.i(TAG, "Ignoring speculative yt-dlp fetch ($uniqueProcId) while pinned download resolve runs")
          return "__YTDLP_CANCELLED__"
        }
        // Do not kill another pinned download's active yt-dlp resolve; serialize briefly instead.
        if (existingPinned && isDownloadPinned && existing.processId != uniqueProcId) {
          waitForPinned = existing
        } else {
          mySeq = activeFetchSeq.incrementAndGet()
          activeFetchVideoId.set(incomingVideoId)
          currentState =
            ActiveFetchState(
              seq = mySeq,
              videoId = incomingVideoId,
              processId = uniqueProcId,
              isDownloadPinned = isDownloadPinned,
            )
          supersededState =
            if (existing != null && !existingPinned && existing.processId != uniqueProcId) {
              existing
            } else {
              null
            }
          activeFetchState.set(currentState)
          slotAcquired = true
        }
      }
      if (slotAcquired) break
      val target = waitForPinned ?: continue
      val finished = runCatching { target.exitedLatch.await(15_000L, TimeUnit.MILLISECONDS) }.getOrDefault(false)
      if (!finished) {
        return "__ERR__:Timed out waiting for active download resolve"
      }
    }

    if (supersededState != null) {
      destroyProcessSafe(supersededState.processId)
      // Give the killed yt-dlp/CPython process up to 250ms to exit cleanly before spawning the next one.
      runCatching { supersededState.exitedLatch.await(250L, TimeUnit.MILLISECONDS) }
    }

    return try {
      if (mySeq != activeFetchSeq.get()) {
        return "__YTDLP_CANCELLED__"
      }
      if (strategy == 2) {
        if (mySeq != activeFetchSeq.get()) {
          return "__YTDLP_CANCELLED__"
        }
        clearYtDlpCacheDir(ctx)
      }
      val cacheDir = resolveYtDlpCacheDir(ctx)
      val useNoCacheDir = strategy == 2
      val cookiesFile =
        when (strategy) {
          0 -> exportYouTubeCookiesIfLoggedIn(ctx)
          1 -> exportYouTubeCookiesIfLoggedIn(ctx)
          else -> exportYouTubeCookiesInternal(ctx, requireLoginCookies = false)
        }
      val isYouTubeTarget = incomingVideoId != null || isYouTubeUrl(effectiveUrl)
      val (extractorArgs, clientLabel) =
        if (!isYouTubeTarget) {
          null to "non_yt"
        } else if (strategy == 0) {
          val livePot = BrowserTabManager.latestYoutubePoToken.trim()
          if (livePot.isNotBlank()) {
            "youtube:player_client=tv,web_safari,mweb,web;po_token=mweb.gvs+$livePot;$STRATEGY0_EXTRACTOR_SKIP_SUFFIX" to
              "tv,web_safari,mweb,web(pot,$STRATEGY0_EXTRACTOR_SKIP_SUFFIX)"
          } else {
            DEFAULT_CLIENTS_EXTRACTOR_ARGS to "tv,web_safari,mweb,web($STRATEGY0_EXTRACTOR_SKIP_SUFFIX)"
          }
        } else if (strategy == 1) {
          STRATEGY1_EXTRACTOR_ARGS to "web_safari,ios,tv,web"
        } else {
          null to "default(clean_cache,cookies)"
        }
      if (mySeq != activeFetchSeq.get()) {
        return "__YTDLP_CANCELLED__"
      }

      executeDumpSingleJson(
        ctx = ctx,
        cleanUrl = effectiveUrl,
        fetchState = currentState,
        processId = uniqueProcId,
        mySeq = mySeq,
        strategy = strategy,
        clientLabel = clientLabel,
        cacheDir = cacheDir,
        useNoCacheDir = useNoCacheDir,
        qjsFile = qjsFile,
        cookiesFile = cookiesFile,
        extractorArgs = extractorArgs,
        isYouTubeTarget = isYouTubeTarget,
      )
    } finally {
      currentState.exitedLatch.countDown()
      synchronized(fetchSlotLock) {
        activeFetchState.compareAndSet(currentState, null)
        if (activeFetchSeq.get() == mySeq) {
          activeFetchVideoId.compareAndSet(incomingVideoId, null)
        }
      }
      cancelledProcessIds.remove(currentState.processId)
      cancelledProcessIds.remove(uniqueProcId)
    }
  }

  private fun extractJsonObjectLine(rawStdout: String): String? {
    if (rawStdout.isBlank()) return null
    rawStdout
      .lineSequence()
      .map { it.trim() }
      .firstOrNull { it.startsWith("{") && it.endsWith("}") }
      ?.let { return it }
    val trimmed = rawStdout.trim()
    return trimmed.takeIf { it.startsWith("{") && it.endsWith("}") }
  }

  private fun isPrintTemplateSyntaxError(errorText: String): Boolean {
    val lower = errorText.lowercase(Locale.US)
    return lower.contains("--print") ||
      lower.contains("unrecognized") ||
      lower.contains("no such option") ||
      lower.contains("output template") ||
      lower.contains("invalid syntax")
  }

  private fun isRemoteComponentsUnsupportedError(errorText: String): Boolean {
    val lower = errorText.lowercase(Locale.US)
    return lower.contains("remote-components") &&
      (lower.contains("no such option") ||
        lower.contains("unrecognized") ||
        lower.contains("invalid option") ||
        lower.contains("unknown option"))
  }

  private fun is403OrFormatUnavailableError(errorText: String): Boolean {
    val lower = errorText.lowercase(Locale.US)
    return lower.contains("403") ||
      lower.contains("forbidden") ||
      lower.contains("requested format is not available") ||
      lower.contains("format is not available") ||
      lower.contains("no video formats")
  }

  private fun executeMetadataInvocation(
    cleanUrl: String,
    fetchState: ActiveFetchState,
    processId: String,
    mySeq: Long,
    strategy: Int,
    clientLabel: String,
    cacheDir: File,
    useNoCacheDir: Boolean,
    qjsFile: File?,
    cookiesFile: File?,
    extractorArgs: String?,
    activeProxy: String?,
    useSlimPrint: Boolean,
    modeLabel: String,
    allowRemoteComponentsRetry: Boolean = true,
  ): Pair<String, Boolean> {
    val useRemoteComponents = remoteComponentsSupported.get()
    val startMs = SystemClock.elapsedRealtime()
    val result =
      runCatching {
        val request =
          YoutubeDLRequest(cleanUrl).apply {
            if (useSlimPrint) {
              addOption("--skip-download")
              addOption("--print", SLIM_JSON_PRINT_TEMPLATE)
            } else {
              addOption("--dump-single-json")
              addOption("--skip-download")
            }
            addOption("--no-playlist")
            addOption("--ignore-config")
            addOption("--no-check-formats")
            addOption("--no-warnings")
            addOption("--no-check-certificates")
            addOption("--no-write-subs")
            addOption("--no-write-auto-subs")
            addOption("--no-write-thumbnail")
            addOption("--no-write-comments")
            addOption("--socket-timeout", "10")
            addOption("--retries", "1")
            if (useNoCacheDir) {
              addOption("--no-cache-dir")
            } else {
              addOption("--cache-dir", cacheDir.absolutePath)
            }
            if (qjsFile != null) {
              addOption("--js-runtimes", "quickjs:${qjsFile.absolutePath}")
            }
            if (useRemoteComponents) {
              addOption("--remote-components", "ejs:github")
            }
            if (!extractorArgs.isNullOrBlank()) {
              addOption("--extractor-args", extractorArgs)
            }
            if (!activeProxy.isNullOrBlank()) {
              addOption("--proxy", activeProxy)
            }
            if (cookiesFile != null && cookiesFile.isFile) {
              addOption("--cookies", cookiesFile.absolutePath)
            }
          }
        if (mySeq != activeFetchSeq.get()) {
          return "__YTDLP_CANCELLED__" to false
        }
        val response = YoutubeDL.getInstance().execute(request, processId)
        val rawOut = response.out.orEmpty()
        val elapsedMs = (SystemClock.elapsedRealtime() - startMs).coerceAtLeast(0L)
        val superseded = mySeq != activeFetchSeq.get()
        if (superseded) {
          cancelledProcessIds.remove(processId)
          Log.i(TAG, "yt-dlp strategy=$strategy ($modeLabel) superseded in ${elapsedMs}ms for $cleanUrl")
          return "__YTDLP_CANCELLED__" to false
        }
        val jsonLine = extractJsonObjectLine(rawOut)
        if (!jsonLine.isNullOrEmpty()) {
          Log.i(
            TAG,
            "yt-dlp strategy=$strategy finished in ${elapsedMs}ms (mode=$modeLabel, client=$clientLabel, bytes=${jsonLine.length}) for $cleanUrl",
          )
          jsonLine to false
        } else {
          val rawErr = response.err.orEmpty()
          val lowerErr = rawErr.lowercase(Locale.US)
          if (
            cancelledProcessIds.remove(processId) ||
              lowerErr.contains("canceled") ||
              lowerErr.contains("cancelled") ||
              lowerErr.contains("interrupted")
          ) {
            Log.i(TAG, "yt-dlp strategy=$strategy ($modeLabel) cancelled in ${elapsedMs}ms for $cleanUrl")
            "__YTDLP_CANCELLED__" to false
          } else {
            val errDetail = extractYtDlpErrorSummary(rawErr)
            val shouldRetryWithDumpJson =
              useSlimPrint &&
                (rawOut.isBlank() || !rawOut.trim().startsWith("{")) &&
                (errDetail.isEmpty() || isPrintTemplateSyntaxError(rawErr))
            val fallbackReason =
              when {
                errDetail.isNotEmpty() -> errDetail
                rawOut.isBlank() -> "yt-dlp returned empty JSON output"
                else -> "yt-dlp returned non-JSON stdout"
              }
            Log.w(
              TAG,
              "yt-dlp strategy=$strategy ($modeLabel) produced no JSON in ${elapsedMs}ms " +
                "(proxy=${activeProxy ?: "direct"}, retryDumpJson=$shouldRetryWithDumpJson, stdoutLen=${rawOut.length}) for $cleanUrl: $fallbackReason",
            )
            "__ERR__:$fallbackReason" to shouldRetryWithDumpJson
          }
        }
      }.getOrElse { err ->
        val elapsedMs = (SystemClock.elapsedRealtime() - startMs).coerceAtLeast(0L)
        val superseded = mySeq != activeFetchSeq.get()
        if (superseded || isCancellationThrowable(processId, err)) {
          cancelledProcessIds.remove(processId)
          Log.i(TAG, "yt-dlp strategy=$strategy ($modeLabel) cancelled in ${elapsedMs}ms for $cleanUrl")
          "__YTDLP_CANCELLED__" to false
        } else {
          val shortErr = extractYtDlpErrorSummary(err.message)
          val shouldRetryWithDumpJson = useSlimPrint && isPrintTemplateSyntaxError(err.message.orEmpty())
          Log.w(
            TAG,
            "yt-dlp strategy=$strategy ($modeLabel) failed in ${elapsedMs}ms " +
              "(proxy=${activeProxy ?: "direct"}, retryDumpJson=$shouldRetryWithDumpJson) for $cleanUrl: $shortErr",
          )
          "__ERR__:${shortErr.ifEmpty { "yt-dlp metadata extraction failed" }}" to shouldRetryWithDumpJson
        }
      }

    if (
      useRemoteComponents &&
      allowRemoteComponentsRetry &&
      result.first.startsWith("__ERR__:") &&
      isRemoteComponentsUnsupportedError(result.first) &&
      mySeq == activeFetchSeq.get()
    ) {
      remoteComponentsSupported.set(false)
      val retryProcId = "${processId}_no_rc"
      synchronized(fetchSlotLock) {
        if (mySeq != activeFetchSeq.get()) {
          return "__YTDLP_CANCELLED__" to false
        }
        fetchState.processId = retryProcId
      }
      Log.w(TAG, "Disabling --remote-components (unsupported by current yt-dlp binary) and retrying $modeLabel")
      return executeMetadataInvocation(
        cleanUrl = cleanUrl,
        fetchState = fetchState,
        processId = retryProcId,
        mySeq = mySeq,
        strategy = strategy,
        clientLabel = clientLabel,
        cacheDir = cacheDir,
        useNoCacheDir = useNoCacheDir,
        qjsFile = qjsFile,
        cookiesFile = cookiesFile,
        extractorArgs = extractorArgs,
        activeProxy = activeProxy,
        useSlimPrint = useSlimPrint,
        modeLabel = "${modeLabel}_no_rc",
        allowRemoteComponentsRetry = false,
      )
    }
    return result
  }

  private fun executeDumpSingleJson(
    ctx: Context,
    cleanUrl: String,
    fetchState: ActiveFetchState,
    processId: String,
    mySeq: Long,
    strategy: Int,
    clientLabel: String,
    cacheDir: File,
    useNoCacheDir: Boolean,
    qjsFile: File?,
    cookiesFile: File?,
    extractorArgs: String?,
    isYouTubeTarget: Boolean,
  ): String {
    val activeProxy = resolveProxyForUrl(cleanUrl = cleanUrl, forceDirect = false)

    val useSlimPrint = strategy == 0
    var (firstResult, shouldRetryWithDumpJson) =
      executeMetadataInvocation(
        cleanUrl = cleanUrl,
        fetchState = fetchState,
        processId = processId,
        mySeq = mySeq,
        strategy = strategy,
        clientLabel = clientLabel,
        cacheDir = cacheDir,
        useNoCacheDir = useNoCacheDir,
        qjsFile = qjsFile,
        cookiesFile = cookiesFile,
        extractorArgs = extractorArgs,
        activeProxy = activeProxy,
        useSlimPrint = useSlimPrint,
        modeLabel = if (useSlimPrint) "print_slim" else "dump_single_json",
      )

    if (
      isYouTubeTarget &&
      firstResult.startsWith("__ERR__:") &&
      is403OrFormatUnavailableError(firstResult) &&
      mySeq == activeFetchSeq.get() &&
      ensureUpToDateOn403(ctx) &&
      mySeq == activeFetchSeq.get()
    ) {
      val updatedProcId = "${processId}_upd"
      synchronized(fetchSlotLock) {
        if (mySeq != activeFetchSeq.get()) {
          return "__YTDLP_CANCELLED__"
        }
        fetchState.processId = updatedProcId
      }
      Log.i(TAG, "Retrying yt-dlp strategy=$strategy after on-demand STABLE update for $cleanUrl")
      val updatedPair =
        executeMetadataInvocation(
          cleanUrl = cleanUrl,
          fetchState = fetchState,
          processId = updatedProcId,
          mySeq = mySeq,
          strategy = strategy,
          clientLabel = clientLabel,
          cacheDir = cacheDir,
          useNoCacheDir = useNoCacheDir,
          qjsFile = qjsFile,
          cookiesFile = cookiesFile,
          extractorArgs = extractorArgs,
          activeProxy = activeProxy,
          useSlimPrint = useSlimPrint,
          modeLabel = if (useSlimPrint) "print_slim_updated" else "dump_single_json_updated",
        )
      firstResult = updatedPair.first
      shouldRetryWithDumpJson = updatedPair.second
    }

    if (
      activeProxy != null &&
      !isOnionUrl(cleanUrl) &&
      firstResult.startsWith("__ERR__:") &&
      isProxyOrBotBlockError(firstResult) &&
      mySeq == activeFetchSeq.get()
    ) {
      val directProcId = "${processId}_direct"
      synchronized(fetchSlotLock) {
        if (mySeq != activeFetchSeq.get()) {
          return "__YTDLP_CANCELLED__"
        }
        fetchState.processId = directProcId
      }
      Log.i(
        TAG,
        "Retrying yt-dlp strategy=$strategy directly without --proxy after Tor/proxy block for $cleanUrl",
      )
      val (directResult, directRetryDump) =
        executeMetadataInvocation(
          cleanUrl = cleanUrl,
          fetchState = fetchState,
          processId = directProcId,
          mySeq = mySeq,
          strategy = strategy,
          clientLabel = clientLabel,
          cacheDir = cacheDir,
          useNoCacheDir = useNoCacheDir,
          qjsFile = qjsFile,
          cookiesFile = cookiesFile,
          extractorArgs = extractorArgs,
          activeProxy = null,
          useSlimPrint = useSlimPrint,
          modeLabel = if (useSlimPrint) "print_slim_direct" else "dump_single_json_direct",
        )
      if (!directRetryDump || mySeq != activeFetchSeq.get()) {
        return directResult
      }
      val directDumpProcId = "${directProcId}_j"
      synchronized(fetchSlotLock) {
        if (mySeq != activeFetchSeq.get()) {
          return "__YTDLP_CANCELLED__"
        }
        fetchState.processId = directDumpProcId
      }
      val (directDumpResult, _) =
        executeMetadataInvocation(
          cleanUrl = cleanUrl,
          fetchState = fetchState,
          processId = directDumpProcId,
          mySeq = mySeq,
          strategy = strategy,
          clientLabel = clientLabel,
          cacheDir = cacheDir,
          useNoCacheDir = useNoCacheDir,
          qjsFile = qjsFile,
          cookiesFile = cookiesFile,
          extractorArgs = extractorArgs,
          activeProxy = null,
          useSlimPrint = false,
          modeLabel = "dump_single_json_direct_fallback",
        )
      return directDumpResult
    }
    if (!shouldRetryWithDumpJson || mySeq != activeFetchSeq.get()) {
      return firstResult
    }

    val fallbackProcId = "${processId}_j"
    synchronized(fetchSlotLock) {
      if (mySeq != activeFetchSeq.get()) {
        return "__YTDLP_CANCELLED__"
      }
      fetchState.processId = fallbackProcId
    }
    Log.i(TAG, "Retrying yt-dlp strategy=$strategy with --dump-single-json fallback for $cleanUrl")
    val (retryResult, _) =
      executeMetadataInvocation(
        cleanUrl = cleanUrl,
        fetchState = fetchState,
        processId = fallbackProcId,
        mySeq = mySeq,
        strategy = strategy,
        clientLabel = clientLabel,
        cacheDir = cacheDir,
        useNoCacheDir = useNoCacheDir,
        qjsFile = qjsFile,
        cookiesFile = cookiesFile,
        extractorArgs = extractorArgs,
        activeProxy = activeProxy,
        useSlimPrint = false,
        modeLabel = "dump_single_json_fallback",
      )
    return retryResult
  }

  /**
   * Bulletproof multi-client, HLS-capable single-track fallback downloader invoked by Rust ONLY if
   * Rust's fast direct 16-conn HTTP engine encounters HTTP 403/410 or HLS/SABR on a specific track.
   *
   * - Attempt 1: Exact requested `formatId` with non-ANDROID clients (`tv,web_safari,web,mweb`),
   *   `--js-runtimes quickjs:<libqjs.so>`, `--remote-components ejs:github`, `--retries 3`,
   *   `--fragment-retries 5`, and `--concurrent-fragments 4`.
   * - Attempt 2: On HTTP 403 / format-not-available, runs once-per-session `ensureUpToDateOn403`,
   *   then retries with HLS-capable `web_safari,ios,tv;skip=translated_subs` (never `skip=hls`) and
   *   a resolution-preserving video/audio selector.
   * - Attempt 3 (video only): Ultimate fallback using `web_safari,ios,web` with
   *   `best[height<=2160]/bestvideo+bestaudio/best`.
   * - Clearnet YouTube always bypasses Tor/Orbot `--proxy`; `.onion` URLs keep Tor routing enabled.
   * - Assigns a strictly unique monotonic process ID (`dl_<taskKey>_<seq>`) to every attempt so
   *   `Process ID already exists` can never occur on retries or resumes.
   */
  fun downloadTrackFallback(
    taskId: String,
    webpageUrl: String,
    formatId: String,
    outputPartPath: String,
    isAudio: Boolean,
    headers: Map<String, String> = emptyMap(),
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
    val sanitizedHeaders = sanitizeForwardHeaders(headers)
    val clientSwitchHeaders =
      if (BrowserTabManager.extractYouTubeVideoId(cleanUrl) != null || isYouTubeUrl(cleanUrl)) {
        sanitizedHeaders.filterKeys { !it.equals("User-Agent", ignoreCase = true) }
      } else {
        sanitizedHeaders
      }

    val incomingVideoId = BrowserTabManager.extractYouTubeVideoId(cleanUrl)
    val effectiveUrl = stripYouTubePlaylistParamIfWatchUrl(cleanUrl, incomingVideoId)
    val isYouTubeTarget = incomingVideoId != null || isYouTubeUrl(effectiveUrl)
    // Clearnet YouTube NEVER traps behind Orbot's `.onion` Tor exit node; `.onion` URLs keep
    // Tor `--proxy` strictly enabled.
    val initialForceDirect = isYouTubeTarget && !isOnionUrl(effectiveUrl)
    val initialProxy = resolveProxyForUrl(cleanUrl = effectiveUrl, forceDirect = initialForceDirect)

    // Attempt 1: exact requested format ID with non-ANDROID clients (`tv,web_safari,web,mweb`)
    val attempt1ProcId = allocateDownloadProcessId(taskKey)
    var lastAttempt =
      executeDownloadTrackAttempt(
        cleanTaskId = cleanTaskId,
        taskKey = taskKey,
        processId = attempt1ProcId,
        cleanUrl = effectiveUrl,
        formatSelector = cleanFormat,
        outFile = outFile,
        cacheDir = cacheDir,
        qjsFile = qjsFile,
        cookiesFile = exportYouTubeCookiesIfLoggedIn(ctx),
        extractorArgs = if (isYouTubeTarget) TRACK_FALLBACK_ATTEMPT1_EXTRACTOR_ARGS else null,
        activeProxy = initialProxy,
        isAudio = isAudio,
        headers = sanitizedHeaders,
      )
    if (lastAttempt.succeeded) {
      return true
    }
    if (lastAttempt.cancelled) {
      return false
    }
    if (lastAttempt.errorText.contains("unsupported url", ignoreCase = true)) {
      Log.w(
        TAG,
        "Aborting yt-dlp track fallback immediately for unsupported URL (task=$cleanTaskId): ${lastAttempt.errorText}",
      )
      return false
    }

    // If a non-YouTube clearnet URL used Orbot and hit a 403/bot/proxy block, retry directly.
    if (
      initialProxy != null &&
      !isOnionUrl(effectiveUrl) &&
      isProxyOrBotBlockError(lastAttempt.errorText)
    ) {
      val directProcId = allocateDownloadProcessId(taskKey)
      Log.i(
        TAG,
        "Retrying yt-dlp single-track fallback directly without --proxy " +
          "(task=$cleanTaskId, proc=$directProcId, origFormat=$cleanFormat)",
      )
      lastAttempt =
        executeDownloadTrackAttempt(
          cleanTaskId = cleanTaskId,
          taskKey = taskKey,
          processId = directProcId,
          cleanUrl = effectiveUrl,
          formatSelector = cleanFormat,
          outFile = outFile,
          cacheDir = cacheDir,
          qjsFile = qjsFile,
          cookiesFile = exportYouTubeCookiesIfLoggedIn(ctx),
          extractorArgs = if (isYouTubeTarget) TRACK_FALLBACK_ATTEMPT1_EXTRACTOR_ARGS else null,
          activeProxy = null,
          isAudio = isAudio,
          headers = sanitizedHeaders,
        )
      if (lastAttempt.succeeded) {
        return true
      }
      if (lastAttempt.cancelled) {
        return false
      }
    }

    if (isYouTubeTarget && is403OrFormatUnavailableError(lastAttempt.errorText)) {
      ensureUpToDateOn403(ctx)
    }

    if (isCacheInvalidationError(lastAttempt.errorText)) {
      clearYtDlpCacheDir(ctx)
    }

    val retryProxy = resolveProxyForUrl(cleanUrl = effectiveUrl, forceDirect = !isOnionUrl(effectiveUrl))
    // Attempt 2: HLS-capable `web_safari,ios,tv` clients (NO `skip=hls`) with resolution-preserving selector
    val retrySelector =
      if (isAudio) {
        "bestaudio[ext=m4a]/bestaudio[protocol^=m3u8]/bestaudio"
      } else {
        buildRetryVideoSelector(cleanFormat)
      }
    val retryCookies =
      exportYouTubeCookiesIfLoggedIn(ctx)
        ?: if (isAuthOrBotError(lastAttempt.errorText)) {
          exportYouTubeCookiesInternal(ctx, requireLoginCookies = false)
        } else {
          null
        }
    val attempt2ProcId = allocateDownloadProcessId(taskKey)
    Log.i(
      TAG,
      "Retrying yt-dlp track fallback with HLS-capable clients and selector='$retrySelector' " +
        "(task=$cleanTaskId, proc=$attempt2ProcId, origFormat=$cleanFormat, proxy=${retryProxy ?: "direct"})",
    )
    val attempt2 =
      executeDownloadTrackAttempt(
        cleanTaskId = cleanTaskId,
        taskKey = taskKey,
        processId = attempt2ProcId,
        cleanUrl = effectiveUrl,
        formatSelector = retrySelector,
        outFile = outFile,
        cacheDir = resolveYtDlpCacheDir(ctx),
        qjsFile = qjsFile,
        cookiesFile = retryCookies,
        extractorArgs = if (isYouTubeTarget) TRACK_FALLBACK_ATTEMPT2_EXTRACTOR_ARGS else null,
        activeProxy = retryProxy,
        isAudio = isAudio,
        headers = clientSwitchHeaders,
      )
    if (attempt2.succeeded) {
      return true
    }
    if (attempt2.cancelled || isAudio) {
      return false
    }
    if (attempt2.errorText.contains("unsupported url", ignoreCase = true)) {
      return false
    }

    if (isYouTubeTarget && is403OrFormatUnavailableError(attempt2.errorText)) {
      ensureUpToDateOn403(ctx)
    }

    // Attempt 3 (video only): ultimate fallback allowing HLS/m3u8 muxed or merged streams
    val attempt3ProcId = allocateDownloadProcessId(taskKey)
    val attempt3Selector = "best[height<=2160]/bestvideo+bestaudio/best"
    Log.i(
      TAG,
      "Retrying yt-dlp track fallback with ultimate selector='$attempt3Selector' " +
        "(task=$cleanTaskId, proc=$attempt3ProcId, origFormat=$cleanFormat, proxy=${retryProxy ?: "direct"})",
    )
    return executeDownloadTrackAttempt(
      cleanTaskId = cleanTaskId,
      taskKey = taskKey,
      processId = attempt3ProcId,
      cleanUrl = effectiveUrl,
      formatSelector = attempt3Selector,
      outFile = outFile,
      cacheDir = resolveYtDlpCacheDir(ctx),
      qjsFile = qjsFile,
      cookiesFile = retryCookies,
      extractorArgs = if (isYouTubeTarget) TRACK_FALLBACK_ATTEMPT3_EXTRACTOR_ARGS else null,
      activeProxy = retryProxy,
      isAudio = false,
      headers = clientSwitchHeaders,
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
    activeProxy: String?,
    isAudio: Boolean,
    headers: Map<String, String>,
    allowRemoteComponentsRetry: Boolean = true,
  ): TrackAttemptResult {
    val useRemoteComponents = remoteComponentsSupported.get()
    val result =
      try {
        runCatching {
          outFile.parentFile?.mkdirs()
          if (outFile.exists()) {
            outFile.delete()
          }

          val request =
            YoutubeDLRequest(cleanUrl).apply {
              addOption("-f", formatSelector)
              addOption("-o", outFile.absolutePath)
              addOption("--no-playlist")
              addOption("--ignore-config")
              addOption("--no-part")
              addOption("--force-overwrites")
              addOption("--no-mtime")
              addOption("--no-warnings")
              addOption("--no-check-certificates")
              addOption("--no-write-subs")
              addOption("--no-write-auto-subs")
              addOption("--no-write-thumbnail")
              addOption("--no-write-comments")
              addOption("--socket-timeout", "15")
              addOption("--retries", "3")
              addOption("--fragment-retries", "5")
              addOption("--cache-dir", cacheDir.absolutePath)
              addOption("--newline")
              addOption("--concurrent-fragments", "4")
              headers.forEach { (name, value) ->
                addOption("--add-header", "$name:$value")
              }
              if (qjsFile != null) {
                addOption("--js-runtimes", "quickjs:${qjsFile.absolutePath}")
              }
              if (useRemoteComponents) {
                addOption("--remote-components", "ejs:github")
              }
              if (!extractorArgs.isNullOrBlank()) {
                addOption("--extractor-args", extractorArgs)
              }
              if (!activeProxy.isNullOrBlank()) {
                addOption("--proxy", activeProxy)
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
          val rawErr = response.err.orEmpty()
          val lowerErr = rawErr.lowercase(Locale.US)
          val wasCancelled =
            cancelledProcessIds.remove(processId) ||
              lowerErr.contains("canceled") ||
              lowerErr.contains("cancelled") ||
              lowerErr.contains("interrupted")
          if (wasCancelled) {
            Log.i(
              TAG,
              "yt-dlp track fallback cancelled (task=$cleanTaskId, format=$formatSelector)",
            )
            TrackAttemptResult(succeeded = false, cancelled = true)
          } else {
            val errDetail = extractYtDlpErrorSummary(rawErr)
            Log.w(
              TAG,
              "yt-dlp track fallback exited code=${response.exitCode} (task=$cleanTaskId, format=$formatSelector, proxy=${activeProxy ?: "direct"}): $errDetail",
            )
            TrackAttemptResult(succeeded = false, errorText = errDetail)
          }
        }
      }.getOrElse { err ->
        if (isCancellationThrowable(processId, err)) {
          cancelledProcessIds.remove(processId)
          Log.i(
            TAG,
            "yt-dlp track fallback cancelled (task=$cleanTaskId, format=$formatSelector)",
          )
          TrackAttemptResult(succeeded = false, cancelled = true)
        } else {
          val errMsg = extractYtDlpErrorSummary(err.message)
          Log.w(
            TAG,
            "yt-dlp track fallback failed (task=$cleanTaskId, format=$formatSelector, proxy=${activeProxy ?: "direct"}): $errMsg",
          )
          TrackAttemptResult(succeeded = false, errorText = errMsg)
        }
      }
      } finally {
        activeDownloadProcs.remove(taskKey, processId)
        cancelledProcessIds.remove(processId)
      }

    if (
      useRemoteComponents &&
      allowRemoteComponentsRetry &&
      !result.succeeded &&
      !result.cancelled &&
      isRemoteComponentsUnsupportedError(result.errorText)
    ) {
      remoteComponentsSupported.set(false)
      val retryProcId = allocateDownloadProcessId(taskKey)
      Log.w(
        TAG,
        "Disabling --remote-components (unsupported by current yt-dlp binary) and retrying track fallback (task=$cleanTaskId, proc=$retryProcId)",
      )
      return executeDownloadTrackAttempt(
        cleanTaskId = cleanTaskId,
        taskKey = taskKey,
        processId = retryProcId,
        cleanUrl = cleanUrl,
        formatSelector = formatSelector,
        outFile = outFile,
        cacheDir = cacheDir,
        qjsFile = qjsFile,
        cookiesFile = cookiesFile,
        extractorArgs = extractorArgs,
        activeProxy = activeProxy,
        isAudio = isAudio,
        headers = headers,
        allowRemoteComponentsRetry = false,
      )
    }
    return result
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
      lower.contains("nsig extraction failed") ||
      lower.contains("page needs to be reloaded")
  }

  private fun isProxyOrBotBlockError(errorText: String): Boolean {
    val lower = errorText.lowercase(Locale.US)
    return isAuthOrBotError(errorText) ||
      lower.contains("403") ||
      lower.contains("forbidden") ||
      lower.contains("proxy") ||
      lower.contains("socks") ||
      lower.contains("connection refused") ||
      lower.contains("timed out")
  }

  private fun buildRetryVideoSelector(origFormat: String): String {
    val normalized = origFormat.trim().lowercase(Locale.US)
    return when {
      normalized in VIDEO_4K_ITAGS ->
        "bestvideo[height<=2160][ext=mp4]/bestvideo[height<=2160]/bestvideo"
      normalized in VIDEO_2K_ITAGS ->
        "bestvideo[height<=1440][ext=mp4]/bestvideo[height<=1440]/bestvideo"
      else ->
        "bestvideo[height<=1080][ext=mp4]/bestvideo[height<=1080]/bestvideo"
    }
  }

  private fun resolveProxyForUrl(cleanUrl: String, forceDirect: Boolean): String? {
    if (forceDirect) return null
    val isOnion = isOnionUrl(cleanUrl)
    // Never trap clearnet YouTube behind a bot-blocked Tor exit node enabled for `.onion` tasks.
    if (!isOnion && isYouTubeUrl(cleanUrl)) {
      return null
    }
    val configuredProxy = orbotProxyUrl.get()
    if (configuredProxy.isNullOrBlank()) {
      return null
    }
    return if (NativeRustBridge.safeIsOrbotReachable()) {
      configuredProxy
    } else {
      orbotProxyUrl.compareAndSet(configuredProxy, null)
      Log.i(TAG, "Skipping yt-dlp --proxy because Orbot is not reachable")
      null
    }
  }

  private fun isOnionUrl(raw: String): Boolean {
    val host =
      runCatching { Uri.parse(raw.trim()).host?.trimEnd('.')?.lowercase(Locale.US) }
        .getOrNull()
        .orEmpty()
    return host == "onion" || host.endsWith(".onion")
  }

  private fun extractYtDlpErrorSummary(rawErr: String?): String {
    if (rawErr.isNullOrBlank()) return ""
    val lines =
      rawErr
        .lineSequence()
        .map { it.trim() }
        .filter { it.isNotEmpty() }
        .toList()
    if (lines.isEmpty()) return ""
    val errorLines =
      lines
        .filter { it.contains("ERROR:", ignoreCase = true) }
        .map { it.substringBefore("; please report this issue").trim() }
        .filter { it.isNotEmpty() }
        .take(3)
    val chosen =
      if (errorLines.isNotEmpty()) {
        errorLines
      } else {
        val nonDeprecated =
          lines.filterNot { it.contains("Deprecated Feature", ignoreCase = true) }
        val pool = if (nonDeprecated.isNotEmpty()) nonDeprecated else lines
        pool.takeLast(3).map { it.substringBefore("; please report this issue").trim() }
      }
    return chosen.joinToString(" | ").take(MAX_ERROR_SUMMARY_CHARS)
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

  private fun isYouTubeUrl(raw: String): Boolean {
    if (BrowserTabManager.extractYouTubeVideoId(raw) != null) return true
    val host =
      runCatching { Uri.parse(raw.trim()).host?.trimEnd('.')?.lowercase(Locale.US) }
        .getOrNull()
        .orEmpty()
    return host == "youtube.com" ||
      host.endsWith(".youtube.com") ||
      host == "youtu.be" ||
      host.endsWith(".youtu.be") ||
      host == "youtube-nocookie.com" ||
      host.endsWith(".youtube-nocookie.com")
  }

  private fun sanitizeForwardHeaders(rawHeaders: Map<String, String>): Map<String, String> {
    if (rawHeaders.isEmpty()) return emptyMap()
    val out = LinkedHashMap<String, String>(3)
    rawHeaders.forEach { (rawKey, rawVal) ->
      val keyLower = rawKey.trim().lowercase(Locale.US)
      if (keyLower !in ALLOWED_FORWARD_HEADERS) return@forEach
      val cleanVal = rawVal.trim()
      if (
        cleanVal.isEmpty() ||
          cleanVal.length > 2048 ||
          cleanVal.any { it == '\r' || it == '\n' || it.isISOControl() }
      ) {
        return@forEach
      }
      val canonicalName =
        when (keyLower) {
          "referer" -> "Referer"
          "user-agent" -> "User-Agent"
          "origin" -> "Origin"
          else -> return@forEach
        }
      out[canonicalName] = cleanVal
    }
    return out
  }

  private fun isSafeHttpUrl(raw: String): Boolean {
    val trimmed = raw.trim()
    if (trimmed.isEmpty() || trimmed.startsWith("-")) return false
    if (trimmed.any { it.isISOControl() || it.isWhitespace() }) return false
    val lower = trimmed.lowercase(Locale.US)
    return lower.startsWith("https://") || lower.startsWith("http://")
  }
}
