package com.oneforall.oneforall

import android.app.Application
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Looper
import android.os.MessageQueue
import android.os.Process
import android.util.Log
import android.webkit.WebSettings
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewOutcomeReceiver
import androidx.webkit.WebViewStartUpConfig
import androidx.webkit.WebViewStartUpResult
import androidx.webkit.WebViewStartupException
import com.oneforall.oneforall.bridge.YtDlpEngineBridge
import com.oneforall.oneforall.nativebridge.NativeRustBridge
import com.oneforall.oneforall.ui.browser.BrowserTabManager
import com.oneforall.oneforall.ui.browser.BrowserThumbnailCache
import com.oneforall.oneforall.ui.browser.OneForAllWebView
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.asExecutor
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/**
 * Minimal Android [Application] glue for One for all.
 *
 * Cold-start invariants:
 * - ZERO synchronous JNI calls, ZERO `System.loadLibrary`, ZERO disk I/O, ZERO `SharedPreferences`,
 *   ZERO `WebView` initialization, ZERO `CookieManager` access, and ZERO `YoutubeDL.init` execute
 *   on the main thread in [onCreate].
 * - Native `.so` loading and Rust SQLite WAL + Tokio + QUIC initialization are deferred until
 *   after the first Compose frames draw (`MainActivity` -> `OneForAllViewModel.startEngineAfterFirstFrame`)
 *   at background thread priority so cold launch never skips Choreographer frames.
 * - Embedded `yt-dlp` + QuickJS (`libqjs.so`) warmup runs strictly after Rust init settles on
 *   [Dispatchers.IO] at background priority (or lazily on first YouTube fetch).
 */
class OneForAllApp : Application() {
  @OptIn(ExperimentalCoroutinesApi::class)
  val appScope: CoroutineScope by lazy(LazyThreadSafetyMode.PUBLICATION) {
    CoroutineScope(SupervisorJob() + Dispatchers.IO.limitedParallelism(4))
  }

  private val rustInitStarted = AtomicBoolean(false)
  private val ytDlpWarmupStarted = AtomicBoolean(false)
  private val webViewPrewarmStarted = AtomicBoolean(false)
  private val idleWebViewScheduled = AtomicBoolean(false)
  private val prewarmedWebView = AtomicReference<OneForAllWebView?>(null)
  private val activeTabManagerRef = AtomicReference<BrowserTabManager?>(null)
  private val networkCallbackRegistered = AtomicBoolean(false)
  private val nativeReadyDeferred = CompletableDeferred<Boolean>()

  @Volatile private var connectivityManager: ConnectivityManager? = null
  @Volatile private var networkCallback: ConnectivityManager.NetworkCallback? = null

  fun attachTabManagerForTrim(manager: BrowserTabManager?) {
    activeTabManagerRef.set(manager)
  }

  override fun onCreate() {
    super.onCreate()
    // Strictly zero blocking/disk/JNI/serialization/YoutubeDL work on cold launch.
    // MainActivity defers ensureNativeCoreInitialized() past initial drawn frames onto Dispatchers.IO.
    YtDlpEngineBridge.attachApplicationContext(applicationContext)
  }

  fun ensureNativeCoreInitialized() {
    if (rustInitStarted.compareAndSet(false, true)) {
      appScope.launch {
        var loaded = false
        val originalPriority =
          runCatching { Process.getThreadPriority(Process.myTid()) }
            .getOrDefault(Process.THREAD_PRIORITY_DEFAULT)
        try {
          runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND) }
          loaded = NativeRustBridge.ensureLoaded()
          NativeRustBridge.initApplicationContext(applicationContext)
          if (loaded) {
            val dbFile = File(filesDir, "oneforall_state.sqlite")
            val cacheRoot = File(cacheDir, "oneforall_rust").apply { mkdirs() }
            val toolsRoot = File(applicationInfo.nativeLibraryDir)
            val rc =
              NativeRustBridge.safeInit(
                dbPath = dbFile.absolutePath,
                cacheDir = cacheRoot.absolutePath,
                toolsDir = toolsRoot.absolutePath,
              )
            Log.i(TAG, "Rust core background init finished (rc=$rc)")
            registerQuicNetworkMigrationCallback()
          } else {
            Log.w(TAG, "Native Rust core not bundled; running in thin UI fallback mode")
          }
        } catch (t: Throwable) {
          Log.e(TAG, "Background native init error: ${t.message}", t)
        } finally {
          runCatching { Process.setThreadPriority(originalPriority) }
          if (!nativeReadyDeferred.isCompleted) {
            nativeReadyDeferred.complete(loaded)
          }
        }
      }
    }

    // Warm up embedded CPython + yt-dlp + QuickJS strictly after Rust init settles so launch frames
    // never contend with asset extraction or network update checks.
    if (ytDlpWarmupStarted.compareAndSet(false, true)) {
      appScope.launch {
        nativeReadyDeferred.await()
        delay(YTDLP_WARMUP_SETTLE_DELAY_MS)
        runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND) }
        YtDlpEngineBridge.ensureInitialized(applicationContext)
      }
    }
  }

  /**
   * Suspends on [Dispatchers.IO] until background native `.so` loading and `nativeInit()` finish.
   */
  suspend fun awaitNativeCoreReady(): Boolean {
    ensureNativeCoreInitialized()
    return nativeReadyDeferred.await()
  }

  /**
   * One-shot post-first-frame idle prewarm of Chromium's `WebViewFactory` via
   * `androidx.webkit` [WebViewCompat.startUpWebView] on a background executor, followed by
   * constructing one lightweight idle offscreen [OneForAllWebView] during a main-looper idle
   * window so tapping the Browser tab attaches instantly with 0 skipped frames.
   *
   * Never invoked from [onCreate], and never constructs a `BrowserTabManager` or loads a page
   * until the user explicitly opens the Browser.
   */
  fun prewarmWebViewAsync() {
    if (!webViewPrewarmStarted.compareAndSet(false, true)) return
    val appCtx = applicationContext
    runCatching {
      val config =
        WebViewStartUpConfig.Builder(Dispatchers.IO.asExecutor())
          .setShouldRunUiThreadStartUpTasks(false)
          .build()
      WebViewCompat.startUpWebView(
        appCtx,
        config,
        object : WebViewOutcomeReceiver<WebViewStartUpResult, WebViewStartupException> {
          override fun onResult(result: WebViewStartUpResult) {
            Log.i(
              TAG,
              "WebView async prewarm ready (uiBlockingMs=${result.totalTimeInUiThreadMillis ?: 0})",
            )
            scheduleIdleWebViewCreation()
          }

          override fun onError(error: WebViewStartupException) {
            Log.w(TAG, "WebView async prewarm error: ${error.message}")
            scheduleIdleWebViewCreation()
          }
        },
      )
    }.onFailure { err ->
      Log.w(TAG, "WebViewCompat.startUpWebView unavailable, falling back to IO UA warmup: ${err.message}")
      appScope.launch {
        runCatching {
          Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND)
          WebSettings.getDefaultUserAgent(appCtx)
        }.onFailure { uaErr ->
          Log.w(TAG, "Fallback WebView warmup skipped: ${uaErr.message}")
        }
        scheduleIdleWebViewCreation()
      }
    }
  }

  /**
   * Constructs a single idle offscreen [OneForAllWebView] strictly on main-looper idle time so
   * Choreographer never stalls during cold start OR on the first tap of the Browser icon.
   */
  private fun scheduleIdleWebViewCreation() {
    if (!idleWebViewScheduled.compareAndSet(false, true)) return
    val mainLooper = Looper.getMainLooper()
    android.os.Handler(mainLooper).post {
      mainLooper.queue.addIdleHandler(
        object : MessageQueue.IdleHandler {
          override fun queueIdle(): Boolean {
            if (prewarmedWebView.get() == null) {
              runCatching {
                val wv = OneForAllWebView(applicationContext)
                if (!prewarmedWebView.compareAndSet(null, wv)) {
                  wv.destroy()
                }
              }.onFailure { err ->
                Log.w(TAG, "Idle OneForAllWebView prewarm skipped: ${err.message}")
              }
            }
            return false
          }
        }
      )
    }
  }

  /**
   * Atomically claims and returns the idle prewarmed [OneForAllWebView], if ready.
   */
  fun consumePrewarmedWebView(): OneForAllWebView? = prewarmedWebView.getAndSet(null)

  private fun registerQuicNetworkMigrationCallback() {
    if (!networkCallbackRegistered.compareAndSet(false, true)) return
    val cm = getSystemService(ConnectivityManager::class.java) ?: return
    connectivityManager = cm
    val callback =
      object : ConnectivityManager.NetworkCallback() {
        private var lastNotifiedType: Int = -1

        override fun onAvailable(network: Network) {
          val caps = cm.getNetworkCapabilities(network)
          notifyRustNetworkType(classifyNetwork(caps))
          appScope.launch {
            NativeRustBridge.safeOnNetworkAvailable()
          }
        }

        override fun onCapabilitiesChanged(
          network: Network,
          networkCapabilities: NetworkCapabilities,
        ) {
          notifyRustNetworkType(classifyNetwork(networkCapabilities))
        }

        private fun notifyRustNetworkType(networkType: Int) {
          if (networkType == lastNotifiedType) return
          lastNotifiedType = networkType
          appScope.launch {
            NativeRustBridge.safeOnNetworkChanged(networkType)
          }
        }
      }
    networkCallback = callback
    runCatching { cm.registerDefaultNetworkCallback(callback) }
      .onFailure {
        networkCallbackRegistered.set(false)
        Log.w(TAG, "registerDefaultNetworkCallback failed: ${it.message}")
      }
  }

  private fun classifyNetwork(caps: NetworkCapabilities?): Int {
    if (caps == null) return NativeRustBridge.NETWORK_UNKNOWN
    return when {
      caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN) -> NativeRustBridge.NETWORK_VPN
      caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> NativeRustBridge.NETWORK_WIFI
      caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> NativeRustBridge.NETWORK_CELLULAR
      caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> NativeRustBridge.NETWORK_ETHERNET
      else -> NativeRustBridge.NETWORK_UNKNOWN
    }
  }

  override fun onTrimMemory(level: Int) {
    super.onTrimMemory(level)
    BrowserThumbnailCache.evictAll()
    activeTabManagerRef.get()?.trimInactiveTabs(level)
    if (level >= TRIM_MEMORY_UI_HIDDEN) {
      prewarmedWebView.getAndSet(null)?.let { wv ->
        if (Looper.myLooper() == Looper.getMainLooper()) {
          runCatching { wv.destroy() }
        } else {
          android.os.Handler(Looper.getMainLooper()).post {
            runCatching { wv.destroy() }
          }
        }
      }
    }
    if (NativeRustBridge.isLoaded) {
      appScope.launch {
        runCatching { NativeRustBridge.safeTrimMemory(level) }
      }
    }
  }

  override fun onTerminate() {
    networkCallback?.let { cb ->
      runCatching { connectivityManager?.unregisterNetworkCallback(cb) }
    }
    networkCallback = null
    connectivityManager = null
    prewarmedWebView.getAndSet(null)?.let { wv ->
      runCatching { wv.destroy() }
    }
    if (NativeRustBridge.isLoaded) {
      appScope.launch { NativeRustBridge.safeShutdown() }
    }
    super.onTerminate()
  }

  companion object {
    private const val TAG = "OneForAllApp"
    private const val YTDLP_WARMUP_SETTLE_DELAY_MS = 2500L
  }
}
