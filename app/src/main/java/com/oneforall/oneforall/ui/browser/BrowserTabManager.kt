package com.oneforall.oneforall.ui.browser

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Bitmap
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.os.Message
import android.os.SystemClock
import android.util.Base64
import android.util.Log
import android.view.ViewGroup
import android.webkit.CookieManager
import android.webkit.JavascriptInterface
import android.webkit.PermissionRequest
import android.webkit.URLUtil
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.webkit.ProxyConfig
import androidx.webkit.ProxyController
import androidx.webkit.WebSettingsCompat
import androidx.webkit.WebViewFeature
import com.oneforall.oneforall.nativebridge.AppSettingsDto
import com.oneforall.oneforall.nativebridge.NativeRustBridge
import com.oneforall.oneforall.nativebridge.SniffedMediaInputDto
import java.io.ByteArrayInputStream
import java.io.File
import java.io.FileOutputStream
import java.util.Locale
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicLong
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import org.json.JSONObject

data class BrowserTabState(
  val id: String,
  val title: String = "New Tab",
  val url: String = "",
  val isHomePage: Boolean = true,
  val isLoading: Boolean = false,
  val progress: Int = 0,
  val canGoBack: Boolean = false,
  val canGoForward: Boolean = false,
  val isAtTop: Boolean = true,
  val blockedCount: Int = 0,
  val sniffedMediaCount: Int = 0,
  val sniffedRevision: Int = 0,
  val ytSessionRevision: Int = 0,
)

data class BrowserTabsUiState(
  val initialized: Boolean = false,
  val tabs: List<BrowserTabState> = emptyList(),
  val activeTabId: String? = null,
) {
  val activeTab: BrowserTabState?
    get() = tabs.firstOrNull { it.id == activeTabId } ?: tabs.firstOrNull()
}

interface BrowserHostCallbacks {
  fun onDownloadRequested(url: String, fileName: String?, headers: Map<String, String>)
  fun onBlobSaved(fileName: String, fullPath: String)
  fun onOnionBlockedNeedsOrbot()
  fun onFileChooserRequested(
    callback: ValueCallback<Array<Uri>>,
    params: WebChromeClient.FileChooserParams,
  )
}

/**
 * Lazy-initialized multi-tab Blink + V8 WebView manager.
 *
 * Cold-start, resource-hygiene & main-thread invariants:
 * - ZERO `WebView`, `CookieManager`, or `ProxyController` calls happen during object construction.
 * - All browser internals initialize strictly on the first call to [ensureInitialized] when the
 *   user taps the top-right Browser icon.
 * - Blocks unprompted JS popup windows (`javaScriptCanOpenWindowsAutomatically = false` and
 *   `if (!isUserGesture) return false` in `onCreateWindow`) so ad-heavy streaming pages cannot
 *   spawn orphaned WebViews or unreleased GPU Surfaces (`W System: A resource failed to call release.`).
 * - Every file stream uses `.use {}`, every blocked [WebResourceResponse] returns clean HTTP 204
 *   with `Cache-Control: no-store`, and every [WebView] detaches clients/bridges inside `try/finally`
 *   before `destroy()`.
 * - [applyOrbotProxy] tracks applied proxy state to skip redundant `clearProxyOverride` IPCs.
 * - [flushCookiesAsync] runs strictly on [Dispatchers.IO] and only after initialization.
 */
class BrowserTabManager {
  private val mainHandler by lazy { Handler(Looper.getMainLooper()) }
  private val ioScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

  private val proxyLock = Any()
  private var proxyExecutor: ExecutorService? = null
  private var lastAppliedOrbotEnabled: Boolean? = null
  private var lastAppliedHost: String = ""
  private var lastAppliedPort: Int = 0
  private var lastAppliedHttpPort: Int = 0

  private val _state = MutableStateFlow(BrowserTabsUiState())
  val state: StateFlow<BrowserTabsUiState> = _state.asStateFlow()

  private val webViews = LinkedHashMap<String, WebView>()
  private val sniffedEntriesByTab =
    LinkedHashMap<String, ConcurrentHashMap<String, SniffedMediaInputDto>>()
  private val loggedItagsByTab =
    LinkedHashMap<String, MutableSet<String>>()
  private val visitorDataByTab = ConcurrentHashMap<String, String>()
  private val capturedPotByTab = ConcurrentHashMap<String, String>()
  private val capturedHlsByTab = ConcurrentHashMap<String, String>()
  private val capturedStsByTab = ConcurrentHashMap<String, Long>()
  private val capturedClientVerByTab = ConcurrentHashMap<String, String>()
  private val lastSessionSigByTab = ConcurrentHashMap<String, Triple<String, String, String>>()
  private val sessionDebounceJobs = ConcurrentHashMap<String, Job>()
  private val lastPageUrlByTab = LinkedHashMap<String, String>()
  private val lastCookieFlushMs = AtomicLong(0L)
  private var pendingPauseTimersRunnable: Runnable? = null

  @Volatile private var currentSettings: AppSettingsDto = AppSettingsDto()
  @Volatile private var hostCallbacks: BrowserHostCallbacks? = null
  @Volatile private var isPausedState: Boolean = true

  fun attachCallbacks(callbacks: BrowserHostCallbacks?) {
    hostCallbacks = callbacks
  }

  /**
   * Initializes the browser engine lazily on the first tap of the Browser icon.
   */
  fun ensureInitialized(context: Context, settings: AppSettingsDto) {
    currentSettings = settings
    applyOrbotProxy(
      enabled = settings.orbotEnabled,
      host = settings.orbotSocksHost,
      socksPort = settings.orbotSocksPort,
      httpPort = settings.orbotHttpPort,
    )
    if (!_state.value.initialized) {
      createNewTab(context = context, initialUrl = null, select = true)
      _state.value = _state.value.copy(initialized = true)
    }
    resumeActive()
  }

  fun syncSettings(settings: AppSettingsDto) {
    val prev = currentSettings
    currentSettings = settings
    if (!_state.value.initialized) return

    applyOrbotProxy(
      enabled = settings.orbotEnabled,
      host = settings.orbotSocksHost,
      socksPort = settings.orbotSocksPort,
      httpPort = settings.orbotHttpPort,
    )

    val uaChanged =
      prev.activeHttpUa != settings.activeHttpUa ||
        prev.activeHttpsUa != settings.activeHttpsUa ||
        prev.customUserAgents != settings.customUserAgents
    if (uaChanged) {
      webViews.forEach { (tabId, webView) ->
        val tabUrl = lastPageUrlByTab[tabId].orEmpty()
        webView.settings.userAgentString = resolveCleanChromeUserAgent(tabUrl, settings)
      }
    }
  }

  fun getActiveWebView(): WebView? {
    val activeId = _state.value.activeTab?.id ?: return null
    return webViews[activeId]
  }

  fun getSniffedEntries(tabId: String): List<SniffedMediaInputDto> =
    sniffedEntriesByTab[tabId]?.values?.toList().orEmpty()

  fun resolveUserAgentForUrl(url: String): String =
    resolveCleanChromeUserAgent(url, currentSettings)

  /**
   * Reads live WebView cookies strictly for background [Dispatchers.IO] callers (never on Main).
   */
  fun readLiveCookies(url: String): String? =
    runCatching {
      val cm = CookieManager.getInstance()
      cm.getCookie(url)?.takeIf { it.isNotBlank() }
        ?: if (isYouTubeUrl(url)) {
          cm.getCookie("https://www.youtube.com")?.takeIf { it.isNotBlank() }
            ?: cm.getCookie("https://m.youtube.com")?.takeIf { it.isNotBlank() }
        } else {
          null
        }
    }.getOrNull()

  fun createNewTab(
    context: Context,
    initialUrl: String? = null,
    select: Boolean = true,
  ): String {
    val tabId = "tab_${UUID.randomUUID().toString().take(8)}"
    val appContext = context.applicationContext
    val webView = createConfiguredWebView(appContext, tabId)
    webViews[tabId] = webView
    sniffedEntriesByTab[tabId] = ConcurrentHashMap()
    loggedItagsByTab[tabId] = ConcurrentHashMap.newKeySet()
    lastPageUrlByTab[tabId] = initialUrl.orEmpty()

    val isHome = initialUrl.isNullOrBlank()
    val newTab =
      BrowserTabState(
        id = tabId,
        title = if (isHome) "New Tab" else initialUrl!!,
        url = initialUrl.orEmpty(),
        isHomePage = isHome,
      )

    val updatedTabs = _state.value.tabs + newTab
    _state.value =
      _state.value.copy(
        initialized = true,
        tabs = updatedTabs,
        activeTabId =
          if (select || _state.value.activeTabId == null) tabId else _state.value.activeTabId,
      )

    if (!isHome && initialUrl != null) {
      loadUrlInTab(tabId, initialUrl)
    }
    if (select) {
      resumeActive()
    }
    return tabId
  }

  fun selectTab(tabId: String) {
    if (_state.value.tabs.none { it.id == tabId }) return
    val prevId = _state.value.activeTabId
    if (prevId != null && prevId != tabId) {
      webViews[prevId]?.onPause()
    }
    _state.value = _state.value.copy(activeTabId = tabId)
    if (!isPausedState) {
      webViews[tabId]?.let { wv ->
        wv.onResume()
        wv.resumeTimers()
      }
    }
  }

  fun closeTab(context: Context, tabId: String) {
    val currentTabs = _state.value.tabs
    val idx = currentTabs.indexOfFirst { it.id == tabId }
    if (idx < 0) return

    webViews.remove(tabId)?.let { destroyWebViewSafely(it) }
    sniffedEntriesByTab.remove(tabId)
    loggedItagsByTab.remove(tabId)
    clearYouTubeSessionCachesForTab(tabId)
    lastPageUrlByTab.remove(tabId)

    val remaining = currentTabs.filterNot { it.id == tabId }
    if (remaining.isEmpty()) {
      _state.value = _state.value.copy(tabs = emptyList(), activeTabId = null)
      createNewTab(context = context, initialUrl = null, select = true)
    } else {
      val nextActive =
        if (_state.value.activeTabId == tabId) {
          remaining[(idx - 1).coerceAtLeast(0)].id
        } else {
          _state.value.activeTabId
        }
      _state.value = _state.value.copy(tabs = remaining, activeTabId = nextActive)
      if (!isPausedState && nextActive != null) {
        webViews[nextActive]?.onResume()
      }
    }
  }

  fun loadUrlOrSearch(rawInput: String) {
    val activeId = _state.value.activeTab?.id ?: return
    val normalized = normalizeUrlOrSearch(rawInput)
    if (normalized.isEmpty()) return
    loadUrlInTab(activeId, normalized)
  }

  fun loadUrlInTab(tabId: String, url: String) {
    if (isOnionHost(url) && !currentSettings.orbotEnabled) {
      hostCallbacks?.onOnionBlockedNeedsOrbot()
      return
    }
    val wv = webViews[tabId] ?: return
    if (!isSameLogicalPage(lastPageUrlByTab[tabId].orEmpty(), url)) {
      clearSniffedStateForTab(tabId)
    }
    lastPageUrlByTab[tabId] = url
    wv.settings.userAgentString = resolveCleanChromeUserAgent(url, currentSettings)
    val retainedCount = sniffedEntriesByTab[tabId]?.size ?: 0
    updateTab(tabId) {
      it.copy(
        url = url,
        isHomePage = false,
        isLoading = true,
        progress = 10,
        blockedCount = 0,
        sniffedMediaCount = retainedCount,
        sniffedRevision = if (retainedCount == 0) 0 else it.sniffedRevision,
        ytSessionRevision = if (retainedCount == 0) 0 else it.ytSessionRevision,
      )
    }
    wv.loadUrl(url)
  }

  fun goHome() {
    val activeId = _state.value.activeTab?.id ?: return
    val wv = webViews[activeId]
    wv?.stopLoading()
    clearSniffedStateForTab(activeId)
    lastPageUrlByTab[activeId] = ""
    updateTab(activeId) {
      it.copy(
        title = "New Tab",
        url = "",
        isHomePage = true,
        isLoading = false,
        progress = 0,
        isAtTop = true,
        sniffedMediaCount = 0,
        sniffedRevision = 0,
        ytSessionRevision = 0,
      )
    }
  }

  fun reloadActive() {
    val active = _state.value.activeTab ?: return
    if (active.isHomePage) return
    val wv = webViews[active.id] ?: return
    if (isOnionHost(active.url) && !currentSettings.orbotEnabled) {
      hostCallbacks?.onOnionBlockedNeedsOrbot()
      return
    }
    wv.settings.userAgentString = resolveCleanChromeUserAgent(active.url, currentSettings)
    updateTab(active.id) { it.copy(isLoading = true, progress = 10) }
    wv.reload()
  }

  fun stopLoadingActive() {
    val active = _state.value.activeTab ?: return
    webViews[active.id]?.stopLoading()
    updateTab(active.id) { it.copy(isLoading = false) }
  }

  fun goBackActive(): Boolean {
    val active = _state.value.activeTab ?: return false
    if (active.isHomePage) return false
    val wv = webViews[active.id] ?: return false
    return if (wv.canGoBack()) {
      wv.goBack()
      true
    } else {
      goHome()
      true
    }
  }

  fun goForwardActive() {
    val active = _state.value.activeTab ?: return
    val wv = webViews[active.id] ?: return
    if (wv.canGoForward()) {
      wv.goForward()
    }
  }

  /**
   * Lightweight, non-blocking background pause called from Activity `onPause`/`onStop` and
   * `BrowserScreen` `ON_PAUSE`.
   */
  fun pauseForBackground() {
    if (!_state.value.initialized) return
    cancelPendingTimerPause()
    if (isPausedState) return
    isPausedState = true
    webViews.values.forEach { wv ->
      runCatching {
        wv.evaluateJavascript(PAUSE_MEDIA_JS, null)
        wv.onPause()
      }
    }
  }

  /**
   * Pauses all WebViews when navigating out of the browser screen back to Downloads/Settings.
   * Defers `webView.pauseTimers()` past the transition frame so UI animations stay at 120 FPS.
   */
  fun pauseAll() {
    if (!_state.value.initialized) return
    cancelPendingTimerPause()
    if (!isPausedState) {
      isPausedState = true
      webViews.values.forEach { wv ->
        runCatching {
          wv.evaluateJavascript(PAUSE_MEDIA_JS, null)
          wv.onPause()
        }
      }
    }
    val runnable = Runnable {
      pendingPauseTimersRunnable = null
      if (!isPausedState || !_state.value.initialized) return@Runnable
      webViews.values.forEach { wv ->
        runCatching { wv.pauseTimers() }
      }
    }
    pendingPauseTimersRunnable = runnable
    mainHandler.postDelayed(runnable, DEFERRED_PAUSE_TIMERS_MS)
  }

  /**
   * Flushes WebView cookies strictly off the main thread on [Dispatchers.IO], debounced so
   * overlapping `ON_STOP` and `Activity.onStop()` callbacks never issue duplicate disk syncs.
   */
  fun flushCookiesAsync() {
    if (!_state.value.initialized) return
    val now = SystemClock.uptimeMillis()
    val prev = lastCookieFlushMs.get()
    if (now - prev < COOKIE_FLUSH_DEBOUNCE_MS) return
    if (!lastCookieFlushMs.compareAndSet(prev, now)) return
    ioScope.launch {
      runCatching { CookieManager.getInstance().flush() }
        .onFailure { Log.w(TAG, "Async CookieManager.flush skipped: ${it.message}") }
    }
  }

  fun resumeActive() {
    if (!_state.value.initialized) return
    cancelPendingTimerPause()
    isPausedState = false
    val activeId = _state.value.activeTab?.id ?: return
    webViews[activeId]?.let { wv ->
      runCatching {
        wv.onResume()
        wv.resumeTimers()
      }
    }
  }

  fun destroyAll() {
    try {
      cancelPendingTimerPause()
      mainHandler.removeCallbacksAndMessages(null)
      isPausedState = true
      webViews.values.forEach { destroyWebViewSafely(it) }
      webViews.clear()
      sniffedEntriesByTab.clear()
      loggedItagsByTab.clear()
      visitorDataByTab.clear()
      capturedPotByTab.clear()
      capturedHlsByTab.clear()
      capturedStsByTab.clear()
      capturedClientVerByTab.clear()
      lastSessionSigByTab.clear()
      sessionDebounceJobs.values.forEach { it.cancel() }
      sessionDebounceJobs.clear()
      lastPageUrlByTab.clear()
      _state.value = BrowserTabsUiState()
    } finally {
      ioScope.cancel()
      synchronized(proxyLock) {
        proxyExecutor?.shutdown()
        proxyExecutor = null
        lastAppliedOrbotEnabled = null
        lastAppliedHost = ""
        lastAppliedPort = 0
        lastAppliedHttpPort = 0
      }
    }
  }

  fun rescanActiveYouTubeStreams() {
    val activeId = _state.value.activeTab?.id ?: return
    val wv = webViews[activeId] ?: return
    mainHandler.post {
      runCatching {
        wv.evaluateJavascript(SPA_AND_BLOB_HOOK_JS, null)
        wv.evaluateJavascript(RESCAN_YOUTUBE_STREAMS_JS, null)
      }
    }
  }

  private fun clearYouTubeSessionCachesForTab(tabId: String) {
    sessionDebounceJobs.remove(tabId)?.cancel()
    visitorDataByTab.remove(tabId)
    capturedPotByTab.remove(tabId)
    capturedHlsByTab.remove(tabId)
    capturedStsByTab.remove(tabId)
    capturedClientVerByTab.remove(tabId)
    lastSessionSigByTab.remove(tabId)
  }

  private fun clearSniffedStateForTab(tabId: String) {
    sniffedEntriesByTab[tabId]?.clear()
    loggedItagsByTab[tabId]?.clear()
    clearYouTubeSessionCachesForTab(tabId)
  }

  private fun cancelPendingTimerPause() {
    pendingPauseTimersRunnable?.let { mainHandler.removeCallbacks(it) }
    pendingPauseTimersRunnable = null
  }

  /**
   * Applies or clears the WebView [ProxyController] override using synchronized state tracking
   * so back-to-back calls never emit duplicate IPCs or duplicate `Cleared Orbot proxy override`
   * logs, and `clearProxyOverride` is skipped when no override was ever applied.
   */
  fun applyOrbotProxy(
    enabled: Boolean,
    host: String,
    socksPort: Int,
    httpPort: Int,
  ) {
    val cleanHost = host.trim().ifEmpty { "127.0.0.1" }
    val cleanSocksPort = socksPort.coerceIn(1, 65535)
    val cleanHttpPort = httpPort.coerceIn(1, 65535)

    val executor: ExecutorService =
      synchronized(proxyLock) {
        // Never call clearProxyOverride if no override was ever applied
        if (lastAppliedOrbotEnabled == null && !enabled) {
          lastAppliedOrbotEnabled = false
          return
        }
        val unchanged =
          lastAppliedOrbotEnabled == enabled &&
            (!enabled ||
              (lastAppliedHost == cleanHost &&
                lastAppliedPort == cleanSocksPort &&
                lastAppliedHttpPort == cleanHttpPort))
        if (unchanged) return

        if (!WebViewFeature.isFeatureSupported(WebViewFeature.PROXY_OVERRIDE)) {
          Log.w(TAG, "PROXY_OVERRIDE unsupported by system WebView")
          return
        }

        lastAppliedOrbotEnabled = enabled
        lastAppliedHost = if (enabled) cleanHost else ""
        lastAppliedPort = if (enabled) cleanSocksPort else 0
        lastAppliedHttpPort = if (enabled) cleanHttpPort else 0

        proxyExecutor ?: Executors.newSingleThreadExecutor().also { proxyExecutor = it }
      }

    val controller = ProxyController.getInstance()
    if (enabled) {
      // Route all browser traffic (including .onion) exclusively through Orbot without clearnet fallback
      val config =
        ProxyConfig.Builder()
          .addProxyRule("socks5://$cleanHost:$cleanSocksPort")
          .addProxyRule("http://$cleanHost:$cleanHttpPort")
          .build()
      runCatching {
        controller.setProxyOverride(config, executor) {
          Log.i(
            TAG,
            "Applied Orbot proxy override (socks5://$cleanHost:$cleanSocksPort, http://$cleanHost:$cleanHttpPort)",
          )
        }
      }.onFailure { err ->
        synchronized(proxyLock) { lastAppliedOrbotEnabled = null }
        Log.w(TAG, "setProxyOverride failed: ${err.message}")
      }
    } else {
      runCatching {
        controller.clearProxyOverride(executor) {
          Log.i(TAG, "Cleared Orbot proxy override")
        }
      }.onFailure { err ->
        synchronized(proxyLock) { lastAppliedOrbotEnabled = null }
        Log.w(TAG, "clearProxyOverride failed: ${err.message}")
      }
    }
  }

  @SuppressLint("SetJavaScriptEnabled")
  private fun createConfiguredWebView(context: Context, tabId: String): WebView {
    val webView = WebView(context)
    val s = webView.settings
    s.javaScriptEnabled = true
    s.domStorageEnabled = true
    @Suppress("DEPRECATION")
    s.databaseEnabled = true
    // Block unprompted JS popups/popunders so ad scripts cannot spawn orphaned WebViews/Surfaces
    s.javaScriptCanOpenWindowsAutomatically = false
    s.setSupportMultipleWindows(true)
    s.allowFileAccess = true
    s.allowContentAccess = true
    s.mediaPlaybackRequiresUserGesture = false
    s.useWideViewPort = true
    s.loadWithOverviewMode = true
    s.builtInZoomControls = true
    s.displayZoomControls = false
    s.mixedContentMode = WebSettings.MIXED_CONTENT_COMPATIBILITY_MODE
    s.userAgentString = resolveCleanChromeUserAgent("https://", currentSettings)

    if (WebViewFeature.isFeatureSupported(WebViewFeature.ALGORITHMIC_DARKENING)) {
      WebSettingsCompat.setAlgorithmicDarkeningAllowed(s, true)
    }

    val cookieManager = CookieManager.getInstance()
    cookieManager.setAcceptCookie(true)
    cookieManager.setAcceptThirdPartyCookies(webView, true)

    webView.addJavascriptInterface(BrowserJsBridge(tabId), JS_BRIDGE_NAME)

    webView.setOnScrollChangeListener { _, _, scrollY, _, _ ->
      val atTop = scrollY <= 0
      val cur = _state.value.tabs.firstOrNull { it.id == tabId }
      if (cur != null && cur.isAtTop != atTop) {
        updateTab(tabId) { it.copy(isAtTop = atTop) }
      }
    }

    webView.setDownloadListener { url, userAgent, contentDisposition, mimetype, _ ->
      val lower = url.lowercase(Locale.US)
      if (lower.startsWith("blob:") || lower.startsWith("data:")) {
        val suggested = sanitizeFileName(URLUtil.guessFileName(url, contentDisposition, mimetype))
        triggerJsBlobCapture(webView, url, suggested, mimetype.orEmpty())
      } else {
        val suggested = URLUtil.guessFileName(url, contentDisposition, mimetype)
        val referer = lastPageUrlByTab[tabId]?.takeIf { it.isNotBlank() }
        // Read cookies off the main thread before enqueuing in Rust
        ioScope.launch {
          val cookie = runCatching { CookieManager.getInstance().getCookie(url) }.getOrNull()
          val headers = buildMap {
            if (!cookie.isNullOrBlank()) put("Cookie", cookie)
            if (!userAgent.isNullOrBlank()) put("User-Agent", userAgent)
            if (referer != null) put("Referer", referer)
          }
          hostCallbacks?.onDownloadRequested(url, suggested, headers)
        }
      }
    }

    webView.webViewClient =
      object : WebViewClient() {
        override fun shouldOverrideUrlLoading(
          view: WebView,
          request: WebResourceRequest,
        ): Boolean {
          val targetUrl = request.url?.toString().orEmpty()
          if (targetUrl.isEmpty()) return false
          val lower = targetUrl.lowercase(Locale.US)

          // Hand off torrent/magnet/ed2k links directly into Rust download engine
          if (
            lower.startsWith("magnet:?") ||
              lower.startsWith("ed2k://") ||
              lower.endsWith(".torrent")
          ) {
            hostCallbacks?.onDownloadRequested(targetUrl, null, emptyMap())
            return true
          }

          if (lower.startsWith("blob:") || lower.startsWith("data:")) {
            triggerJsBlobCapture(view, targetUrl, "download.bin", "application/octet-stream")
            return true
          }

          if (!lower.startsWith("http://") && !lower.startsWith("https://")) {
            return true
          }

          // Block .onion clearnet DNS leak if Orbot is disabled
          if (isOnionHost(targetUrl) && !currentSettings.orbotEnabled) {
            hostCallbacks?.onOnionBlockedNeedsOrbot()
            return true
          }

          // Sync HTTP vs HTTPS User-Agent & immediately update address bar
          view.settings.userAgentString = resolveCleanChromeUserAgent(targetUrl, currentSettings)
          lastPageUrlByTab[tabId] = targetUrl
          updateTab(tabId) {
            it.copy(
              url = targetUrl,
              isHomePage = false,
              canGoBack = view.canGoBack(),
              canGoForward = view.canGoForward(),
            )
          }
          return false
        }

        override fun onPageStarted(view: WebView, url: String?, favicon: Bitmap?) {
          // Never retain Chromium-owned favicon Bitmaps across navigations
          val safeUrl = url.orEmpty()
          val prevUrl = lastPageUrlByTab[tabId].orEmpty()
          val changedLogicalPage = safeUrl.isNotEmpty() && !isSameLogicalPage(prevUrl, safeUrl)
          if (changedLogicalPage) {
            clearSniffedStateForTab(tabId)
          }
          lastPageUrlByTab[tabId] = safeUrl
          if (isYouTubeUrl(safeUrl)) {
            // Early idempotent injection so fetch/XHR wrappers catch initial /youtubei/v1/player
            injectSpaAndBlobHooks(view)
          }
          val retainedCount = sniffedEntriesByTab[tabId]?.size ?: 0
          updateTab(tabId) {
            it.copy(
              url = safeUrl,
              isHomePage = safeUrl.isBlank() || safeUrl == "about:blank",
              isLoading = true,
              progress = 15,
              canGoBack = view.canGoBack(),
              canGoForward = view.canGoForward(),
              sniffedMediaCount = retainedCount,
              sniffedRevision = if (changedLogicalPage || retainedCount == 0) 0 else it.sniffedRevision,
              ytSessionRevision = if (changedLogicalPage) 0 else it.ytSessionRevision,
            )
          }
        }

        override fun doUpdateVisitedHistory(view: WebView, url: String?, isReload: Boolean) {
          val safeUrl = url.orEmpty()
          if (safeUrl.startsWith("http://") || safeUrl.startsWith("https://")) {
            val prevUrl = lastPageUrlByTab[tabId].orEmpty()
            val changedLogicalPage = !isSameLogicalPage(prevUrl, safeUrl)
            if (changedLogicalPage) {
              clearSniffedStateForTab(tabId)
            }
            lastPageUrlByTab[tabId] = safeUrl
            val retainedCount = sniffedEntriesByTab[tabId]?.size ?: 0
            updateTab(tabId) {
              it.copy(
                url = safeUrl,
                isHomePage = false,
                canGoBack = view.canGoBack(),
                canGoForward = view.canGoForward(),
                sniffedMediaCount = retainedCount,
                sniffedRevision = if (changedLogicalPage) 0 else it.sniffedRevision,
                ytSessionRevision = if (changedLogicalPage) 0 else it.ytSessionRevision,
              )
            }
            if (isYouTubeUrl(safeUrl)) {
              // Ensure SPA video switches (e.g. Mmw-PpWhKFg -> 6v_LVsOl-uo -> UOxkGD8qRB4)
              // always have active hooks and immediately rescan player state.
              injectSpaAndBlobHooks(view)
              if (changedLogicalPage) {
                view.evaluateJavascript(RESET_AND_RESCAN_YOUTUBE_JS, null)
              }
            }
          }
        }

        override fun onPageCommitVisible(view: WebView, url: String?) {
          injectSpaAndBlobHooks(view)
          if (!url.isNullOrBlank()) {
            injectAdblockCosmeticsAsync(view, url)
          }
        }

        override fun onPageFinished(view: WebView, url: String?) {
          val safeUrl = url.orEmpty()
          if (safeUrl.startsWith("http://") || safeUrl.startsWith("https://")) {
            lastPageUrlByTab[tabId] = safeUrl
          }
          injectSpaAndBlobHooks(view)
          if (safeUrl.isNotBlank()) {
            injectAdblockCosmeticsAsync(view, safeUrl)
          }
          updateTab(tabId) {
            it.copy(
              url = if (safeUrl.isNotBlank()) safeUrl else it.url,
              title = view.title?.takeIf { t -> t.isNotBlank() } ?: it.title,
              isLoading = false,
              progress = 100,
              canGoBack = view.canGoBack(),
              canGoForward = view.canGoForward(),
              isAtTop = view.scrollY <= 0,
            )
          }
        }

        override fun shouldInterceptRequest(
          view: WebView,
          request: WebResourceRequest,
        ): WebResourceResponse? {
          val reqUrl = request.url?.toString() ?: return null
          val pageUrl = lastPageUrlByTab[tabId].orEmpty()

          // Hard DNS-leak guard: never let .onion sub-requests resolve if Orbot is OFF
          if (isOnionHost(reqUrl) && !currentSettings.orbotEnabled) {
            return emptyBlockedResponse()
          }

          // Capture strictly validated YouTube visitorData header from InnerTube XHRs on Chromium IO thread
          val reqHeaders = request.requestHeaders
          val reqVisitorId =
            reqHeaders.entries.firstOrNull { it.key.equals("X-Goog-Visitor-Id", true) }?.value
              ?.let(::sanitizeVisitorData)
          if (reqVisitorId != null) {
            visitorDataByTab[tabId] = reqVisitorId
          }

          // Sniff downloadable media streams (including YouTube googlevideo.com/videoplayback + pot)
          if (isSniffableMediaUrl(reqUrl)) {
            recordSniffedMedia(
              tabId = tabId,
              reqUrl = reqUrl,
              reqHeaders = reqHeaders,
              reqVisitorId = reqVisitorId,
              mimeOverride = null,
            )
          }

          // Brave AdBlock (brave/adblock-rust) network request filter + per-site whitelist
          val resType = inferResourceType(request, reqUrl)
          if (NativeRustBridge.safeAdblockShouldBlock(reqUrl, pageUrl, resType)) {
            mainHandler.post {
              updateTab(tabId) { it.copy(blockedCount = it.blockedCount + 1) }
            }
            return emptyBlockedResponse()
          }

          return super.shouldInterceptRequest(view, request)
        }
      }

    webView.webChromeClient =
      object : WebChromeClient() {
        override fun onProgressChanged(view: WebView, newProgress: Int) {
          updateTab(tabId) {
            it.copy(
              progress = newProgress,
              isLoading = newProgress < 100,
              canGoBack = view.canGoBack(),
              canGoForward = view.canGoForward(),
            )
          }
        }

        override fun onReceivedTitle(view: WebView, title: String?) {
          if (!title.isNullOrBlank()) {
            updateTab(tabId) { it.copy(title = title) }
          }
        }

        override fun onShowFileChooser(
          webView: WebView,
          filePathCallback: ValueCallback<Array<Uri>>,
          fileChooserParams: FileChooserParams,
        ): Boolean {
          val cb = hostCallbacks ?: return false
          cb.onFileChooserRequested(filePathCallback, fileChooserParams)
          return true
        }

        override fun onPermissionRequest(request: PermissionRequest) {
          val allowed =
            request.resources.filter { res ->
              res == PermissionRequest.RESOURCE_PROTECTED_MEDIA_ID ||
                res == PermissionRequest.RESOURCE_AUDIO_CAPTURE ||
                res == PermissionRequest.RESOURCE_VIDEO_CAPTURE
            }
          if (allowed.isNotEmpty()) {
            request.grant(allowed.toTypedArray())
          } else {
            request.deny()
          }
        }

        override fun onCreateWindow(
          view: WebView,
          isDialog: Boolean,
          isUserGesture: Boolean,
          resultMsg: Message?,
        ): Boolean {
          // Reject non-user-gesture popups/popunders so ad scripts never leak WebViews or Surfaces
          if (!isUserGesture) return false
          val transport = resultMsg?.obj as? WebView.WebViewTransport ?: return false
          val newTabId = createNewTab(context = view.context, initialUrl = null, select = true)
          val childWebView = webViews[newTabId] ?: return false
          transport.webView = childWebView
          resultMsg.sendToTarget()
          return true
        }

        override fun onCloseWindow(window: WebView?) {
          val target = window ?: return
          val targetTabId = webViews.entries.firstOrNull { it.value === target }?.key ?: return
          closeTab(context = target.context, tabId = targetTabId)
        }
      }

    return webView
  }

  private fun injectSpaAndBlobHooks(webView: WebView) {
    webView.evaluateJavascript(SPA_AND_BLOB_HOOK_JS, null)
  }

  private fun injectAdblockCosmeticsAsync(webView: WebView, pageUrl: String) {
    ioScope.launch {
      val cosmetic = NativeRustBridge.safeAdblockCosmetic(pageUrl)
      if (!cosmetic.enabled) return@launch

      val cssText =
        if (cosmetic.hideSelectors.isNotEmpty()) {
          cosmetic.hideSelectors.joinToString(",") + "{display:none!important;}"
        } else {
          ""
        }
      val scriptlet = cosmetic.injectedScript

      if (cssText.isEmpty() && scriptlet.isEmpty()) return@launch

      val jsBuilder = StringBuilder("(function(){try{")
      if (cssText.isNotEmpty()) {
        val quotedCss = JSONObject.quote(cssText)
        jsBuilder.append(
          "var id='__ofa_adblock_css';var el=document.getElementById(id);" +
            "if(!el){el=document.createElement('style');el.id=id;(document.head||document.documentElement).appendChild(el);}" +
            "el.textContent=$quotedCss;"
        )
      }
      if (scriptlet.isNotEmpty()) {
        jsBuilder.append(scriptlet).append(";")
      }
      jsBuilder.append("}catch(_e){}})();")

      val finalJs = jsBuilder.toString()
      mainHandler.post {
        runCatching { webView.evaluateJavascript(finalJs, null) }
      }
    }
  }

  private fun triggerJsBlobCapture(
    webView: WebView,
    blobOrDataUrl: String,
    suggestedName: String,
    mimeType: String,
  ) {
    val qUrl = JSONObject.quote(blobOrDataUrl)
    val qName = JSONObject.quote(suggestedName)
    val qMime = JSONObject.quote(mimeType)
    val js =
      """
      (function(){
        try {
          var u = $qUrl, fn = $qName, mt = $qMime;
          if (u.indexOf('data:') === 0) {
            var comma = u.indexOf(',');
            if (comma > 0 && window.$JS_BRIDGE_NAME) {
              window.$JS_BRIDGE_NAME.onBlobDownloaded(u.slice(comma + 1), fn, mt);
            }
            return;
          }
          fetch(u).then(function(r){ return r.blob(); }).then(function(b){
            var rd = new FileReader();
            rd.onloadend = function(){
              var res = rd.result || '';
              var idx = res.indexOf(',');
              if (idx > 0 && window.$JS_BRIDGE_NAME) {
                window.$JS_BRIDGE_NAME.onBlobDownloaded(res.slice(idx + 1), fn, b.type || mt);
              }
            };
            rd.readAsDataURL(b);
          }).catch(function(){});
        } catch (_e) {}
      })();
      """.trimIndent()
    mainHandler.post {
      runCatching { webView.evaluateJavascript(js, null) }
    }
  }

  /**
   * Bounded ring-buffer media sniffer invoked off the main thread from both Chromium's
   * `shouldInterceptRequest` IO thread and `BrowserJsBridge.onMediaSniffed` (`ioScope`).
   *
   * Deduplicates `googlevideo.com/videoplayback` streams by `itag` + `mime` so both active video
   * and audio tracks are retained, always upgrades entries when a fresher `pot=`, `cookie`, or
   * `visitorData` arrives, and evicts oldest non-`googlevideo` entries if the buffer is full.
   */
  private fun recordSniffedMedia(
    tabId: String,
    reqUrl: String,
    reqHeaders: Map<String, String>,
    reqVisitorId: String?,
    mimeOverride: String?,
  ) {
    val bag = sniffedEntriesByTab[tabId] ?: return
    val pageUrl = lastPageUrlByTab[tabId].orEmpty()
    val isGoogleVideo = isGoogleVideoPlaybackUrl(reqUrl)
    val parsedUri = if (isGoogleVideo) runCatching { Uri.parse(reqUrl) }.getOrNull() else null
    val itagParsed = if (isGoogleVideo) extractGoogleVideoItag(parsedUri, reqUrl) else null
    val potParam = if (isGoogleVideo) extractGoogleVideoPot(parsedUri, reqUrl) else null
    val cachedVisitor = reqVisitorId ?: visitorDataByTab[tabId]

    if (isGoogleVideo) {
      if (potParam != null && capturedPotByTab[tabId] != potParam) {
        capturedPotByTab[tabId] = potParam
        // Push pot= token immediately (debounced & deduplicated) even if this request is sabr=1
        scheduleYouTubePotOnlyPush(tabId = tabId, pageUrl = pageUrl, poToken = potParam)
      }
      // Ignore SABR/UMP/itag-less playback URLs for individual stream listing (still captured pot= above!)
      val isSabr =
        parsedUri?.getQueryParameter("sabr") == "1" ||
          parsedUri?.getQueryParameter("ump") == "1" ||
          reqUrl.contains("sabr=1", ignoreCase = true)
      if (itagParsed == null && isSabr) {
        return
      }
      if (itagParsed == null) {
        // Without a valid itag, this googlevideo URL cannot represent a selectable quality track
        return
      }
    }

    val dedupKey =
      if (isGoogleVideo && parsedUri != null) {
        buildGoogleVideoDedupKey(parsedUri, itagParsed, reqUrl)
      } else {
        reqUrl
      }
    val existing = bag[dedupKey]
    val effectivePot = potParam ?: capturedPotByTab[tabId]

    val needsInsert = existing == null
    val needsUpgrade =
      existing != null &&
        isGoogleVideo &&
        ((effectivePot != null && existing.pot != effectivePot) ||
          (existing.visitorData == null && cachedVisitor != null) ||
          (existing.cookie.isNullOrBlank()) ||
          (!existing.url.contains("pot=", ignoreCase = true) &&
            reqUrl.contains("pot=", ignoreCase = true)))

    if (!needsInsert && !needsUpgrade) return

    // Bounded ring-buffer eviction: never drop live googlevideo.com tracks when buffer is full
    if (needsInsert && bag.size >= MAX_SNIFFED_ENTRIES_PER_TAB) {
      val evictKey =
        bag.keys.firstOrNull { !it.startsWith("gv:") }
          ?: if (isGoogleVideo) {
            bag.entries.firstOrNull { it.value.pot.isNullOrBlank() }?.key
          } else {
            null
          }
      if (evictKey != null) {
        bag.remove(evictKey)
      } else if (!isGoogleVideo) {
        return
      }
    }

    val referer =
      reqHeaders.entries.firstOrNull { it.key.equals("Referer", true) }?.value
        ?: pageUrl.takeIf { it.isNotBlank() }
    val origin =
      reqHeaders.entries.firstOrNull { it.key.equals("Origin", true) }?.value
        ?: extractOrigin(referer)
    val userAgent =
      reqHeaders.entries.firstOrNull { it.key.equals("User-Agent", true) }?.value
        ?: resolveCleanChromeUserAgent(reqUrl, currentSettings)
    val accept = reqHeaders.entries.firstOrNull { it.key.equals("Accept", true) }?.value
    val mimeHint =
      when {
        !mimeOverride.isNullOrBlank() -> mimeOverride.trim()
        isGoogleVideo ->
          parsedUri?.getQueryParameter("mime")?.trim()?.takeIf { it.isNotEmpty() }
            ?: existing?.mimeType
        reqUrl.lowercase(Locale.US).contains(".m3u8") -> "application/vnd.apple.mpegurl"
        accept?.contains("mpegurl", ignoreCase = true) == true -> "application/vnd.apple.mpegurl"
        else -> existing?.mimeType
      }
    val cookie =
      runCatching {
        val cm = CookieManager.getInstance()
        cm.getCookie(reqUrl)?.takeIf { it.isNotBlank() }
          ?: if (isGoogleVideo) {
            cm.getCookie("https://www.youtube.com")?.takeIf { it.isNotBlank() }
              ?: pageUrl.takeIf { it.isNotBlank() }?.let { cm.getCookie(it) }
          } else {
            pageUrl.takeIf { it.isNotBlank() }?.let { cm.getCookie(it) }
          }
      }.getOrNull()
    val visitorData = cachedVisitor ?: existing?.visitorData

    // If upgrading only metadata while existing URL already has a valid pot= and new URL doesn't, keep URL with pot=
    val chosenUrl =
      if (
        existing != null &&
          isGoogleVideo &&
          potParam == null &&
          !existing.pot.isNullOrBlank()
      ) {
        existing.url
      } else {
        reqUrl
      }

    val activeVid = extractYouTubeVideoId(pageUrl)
    val entry =
      SniffedMediaInputDto(
        url = chosenUrl,
        mimeType = mimeHint,
        referer = referer ?: existing?.referer,
        origin = origin ?: existing?.origin,
        cookie = cookie?.takeIf { it.isNotBlank() } ?: existing?.cookie,
        userAgent = userAgent,
        pot = effectivePot ?: existing?.pot,
        visitorData = visitorData,
        videoId = activeVid,
        sts = capturedStsByTab[tabId],
        clientVersion = capturedClientVerByTab[tabId],
        hlsManifestUrl = capturedHlsByTab[tabId],
      )

    if (existing != null && existing == entry) return

    val updated =
      if (existing == null) {
        bag.putIfAbsent(dedupKey, entry) == null
      } else {
        bag[dedupKey] = entry
        true
      }
    if (updated) {
      if (isGoogleVideo && itagParsed != null) {
        val hasPot = !entry.pot.isNullOrBlank() || entry.url.contains("pot=", ignoreCase = true)
        val logKey = "$itagParsed:$hasPot"
        val loggedSet = loggedItagsByTab[tabId]
        if (loggedSet == null || loggedSet.add(logKey)) {
          Log.i(
            SNIFFER_TAG,
            "Captured googlevideo stream (itag=$itagParsed, hasPot=$hasPot)",
          )
        }
      }
      val count = bag.size
      mainHandler.post {
        updateTab(tabId) {
          it.copy(
            sniffedMediaCount = count,
            sniffedRevision = it.sniffedRevision + 1,
          )
        }
      }
    }
  }

  /**
   * Debounces & deduplicates pot-only YouTube session pushes (e.g. from `sabr=1` requests) on
   * [Dispatchers.IO] using `Triple(videoId, poToken, streamSignature)` so JNI is never spammed.
   */
  private fun scheduleYouTubePotOnlyPush(tabId: String, pageUrl: String, poToken: String) {
    val videoId = extractYouTubeVideoId(pageUrl) ?: return
    val payload =
      JSONObject().apply {
        put("video_id", videoId)
        put("po_token", poToken)
        put("pot", poToken)
        put("referer", pageUrl)
        put("origin", "https://www.youtube.com")
        visitorDataByTab[tabId]?.let { put("visitor_data", it) }
        capturedStsByTab[tabId]?.let { put("sts", it) }
        capturedClientVerByTab[tabId]?.let { put("client_version", it) }
        capturedHlsByTab[tabId]?.let { put("hls_manifest_url", it) }
      }
    scheduleDebouncedYouTubeSessionPush(tabId, payload)
  }

  /**
   * Enriches a captured YouTube player/session payload with live WebView cookies & User-Agent on
   * [Dispatchers.IO], deduplicates via `Triple(videoId, poToken, streamSignature)`, pushes to
   * [NativeRustBridge.safeUpdateWebViewYouTubeSession], and bumps `ytSessionRevision` so the FAB
   * refreshes immediately when a new video, `poToken`, `hlsManifestUrl`, or `adaptiveFormats` arrives.
   */
  private fun scheduleDebouncedYouTubeSessionPush(tabId: String, rawObj: JSONObject) {
    sessionDebounceJobs.remove(tabId)?.cancel()
    sessionDebounceJobs[tabId] =
      ioScope.launch {
        delay(SESSION_PUSH_DEBOUNCE_MS)
        val pageUrl = lastPageUrlByTab[tabId].orEmpty()
        val activeVid = extractYouTubeVideoId(pageUrl)
        val payloadVid = rawObj.optString("video_id", "").trim().ifEmpty { activeVid.orEmpty() }
        if (payloadVid.isEmpty()) return@launch
        // Discard stale responses from a previous video after SPA navigation
        if (activeVid != null && payloadVid != activeVid) return@launch

        val rawPot =
          rawObj.optString("po_token", "").trim().ifEmpty {
            rawObj.optString("pot", "").trim()
          }
        val effectivePot =
          rawPot.ifEmpty { capturedPotByTab[tabId].orEmpty() }
        if (effectivePot.isNotEmpty()) {
          capturedPotByTab[tabId] = effectivePot
          rawObj.put("pot", effectivePot)
          rawObj.put("po_token", effectivePot)
        }

        val rawVd = sanitizeVisitorData(rawObj.optString("visitor_data", ""))
        val effectiveVd = rawVd ?: visitorDataByTab[tabId]
        if (effectiveVd != null) {
          visitorDataByTab[tabId] = effectiveVd
          rawObj.put("visitor_data", effectiveVd)
        } else {
          rawObj.remove("visitor_data")
        }

        val stsVal = rawObj.optLong("sts", 0L).takeIf { it > 10_000L } ?: capturedStsByTab[tabId]
        if (stsVal != null) {
          capturedStsByTab[tabId] = stsVal
          rawObj.put("sts", stsVal)
        }

        val clientVer =
          rawObj.optString("client_version", "").trim().takeIf { it.isNotEmpty() }
            ?: capturedClientVerByTab[tabId]
        if (clientVer != null) {
          capturedClientVerByTab[tabId] = clientVer
          rawObj.put("client_version", clientVer)
        }

        val hlsUrl =
          rawObj.optString("hls_manifest_url", "").trim().takeIf {
            it.startsWith("http://") || it.startsWith("https://")
          } ?: capturedHlsByTab[tabId]
        if (hlsUrl != null) {
          capturedHlsByTab[tabId] = hlsUrl
          rawObj.put("hls_manifest_url", hlsUrl)
        }

        val effectiveUrl = pageUrl.ifBlank { "https://www.youtube.com/watch?v=$payloadVid" }
        rawObj.put("video_id", payloadVid)
        if (rawObj.optString("referer", "").isBlank()) {
          rawObj.put("referer", effectiveUrl)
        }
        if (rawObj.optString("origin", "").isBlank()) {
          rawObj.put("origin", "https://www.youtube.com")
        }
        val liveCookie = readLiveCookies(effectiveUrl)
        if (!liveCookie.isNullOrBlank()) {
          rawObj.put("cookie", liveCookie)
        }
        val liveUa = resolveCleanChromeUserAgent(effectiveUrl, currentSettings)
        rawObj.put("user_agent", liveUa)

        val formatsArr = rawObj.optJSONArray("formats")
        val adaptiveArr = rawObj.optJSONArray("adaptive_formats")
        val fCount = formatsArr?.length() ?: 0
        val afCount = adaptiveArr?.length() ?: 0
        val streamSig =
          "hls:${hlsUrl?.hashCode() ?: 0}|f:$fCount|af:$afCount|vd:${effectiveVd?.hashCode() ?: 0}|sts:${stsVal ?: 0L}|cv:${clientVer.orEmpty()}"
        val sigKey = Triple(payloadVid, effectivePot, streamSig)

        // Skip redundant JNI pushes when (videoId, poToken, streamSignature) is unchanged
        val prevSig = lastSessionSigByTab[tabId]
        if (prevSig == sigKey) return@launch
        lastSessionSigByTab[tabId] = sigKey

        val rc = NativeRustBridge.safeUpdateWebViewYouTubeSession(rawObj.toString())
        Log.i(
          SNIFFER_TAG,
          "Synced WebView YouTube session to Rust (vid=$payloadVid, hasPot=${effectivePot.isNotEmpty()}, hls=${hlsUrl != null}, formats=$fCount, adaptive=$afCount, rc=$rc)",
        )

        // Bump ytSessionRevision so BrowserScreen immediately refreshes FAB qualities
        mainHandler.post {
          updateTab(tabId) {
            it.copy(ytSessionRevision = it.ytSessionRevision + 1)
          }
        }
      }
  }

  private inner class BrowserJsBridge(private val tabId: String) {
    @JavascriptInterface
    fun onUrlChanged(newUrl: String?) {
      val trimmed = newUrl?.trim().orEmpty()
      if (trimmed.isEmpty() || trimmed.length > MAX_URL_CHARS) return
      if (!trimmed.startsWith("http://") && !trimmed.startsWith("https://")) return
      val prevUrl = lastPageUrlByTab[tabId].orEmpty()
      if (trimmed == prevUrl) return
      val sameLogicalVideo = isSameLogicalPage(prevUrl, trimmed)
      lastPageUrlByTab[tabId] = trimmed
      if (!sameLogicalVideo) {
        clearSniffedStateForTab(tabId)
      }
      val retainedCount = sniffedEntriesByTab[tabId]?.size ?: 0
      mainHandler.post {
        val wv = webViews[tabId]
        updateTab(tabId) {
          it.copy(
            url = trimmed,
            isHomePage = false,
            canGoBack = wv?.canGoBack() ?: it.canGoBack,
            canGoForward = wv?.canGoForward() ?: it.canGoForward,
            sniffedMediaCount = retainedCount,
            sniffedRevision = if (!sameLogicalVideo || retainedCount == 0) 0 else it.sniffedRevision,
            ytSessionRevision = if (!sameLogicalVideo) 0 else it.ytSessionRevision,
          )
        }
      }
    }

    @JavascriptInterface
    fun onVisitorData(visitorData: String?) {
      val clean = sanitizeVisitorData(visitorData) ?: return
      visitorDataByTab[tabId] = clean
    }

    @JavascriptInterface
    fun onYouTubeSessionCaptured(payloadJson: String?) {
      val raw = payloadJson?.trim().orEmpty()
      if (raw.isEmpty() || raw.length > MAX_YT_SESSION_JSON_CHARS) return
      ioScope.launch {
        val parsed = runCatching { JSONObject(raw) }.getOrNull() ?: return@launch
        scheduleDebouncedYouTubeSessionPush(tabId, parsed)
      }
    }

    @JavascriptInterface
    fun onMediaSniffed(url: String?, mimeType: String?) {
      val trimmed = url?.trim().orEmpty()
      if (trimmed.isEmpty() || trimmed.length > 8192) return
      if (!trimmed.startsWith("http://") && !trimmed.startsWith("https://")) return
      if (!isSniffableMediaUrl(trimmed)) return
      val cleanMime = mimeType?.trim()?.takeIf { it.isNotEmpty() && it.length <= 128 }
      // Strictly offload CookieManager.getCookie() + ring-buffer upsert to Dispatchers.IO
      ioScope.launch {
        recordSniffedMedia(
          tabId = tabId,
          reqUrl = trimmed,
          reqHeaders = emptyMap(),
          reqVisitorId = null,
          mimeOverride = cleanMime,
        )
      }
    }

    @JavascriptInterface
    fun onBlobDownloaded(base64Payload: String?, rawFileName: String?, mimeType: String?) {
      val payload = base64Payload ?: return
      if (payload.isEmpty() || payload.length > MAX_BLOB_BASE64_CHARS) return
      val safeName = sanitizeFileName(rawFileName.orEmpty())
      ioScope.launch {
        runCatching {
          val decoded = Base64.decode(payload, Base64.DEFAULT)
          val baseDir = File(currentSettings.defaultDownloadDir).apply { mkdirs() }
          val canonicalBase = baseDir.canonicalFile
          var target = File(canonicalBase, safeName).canonicalFile
          if (!target.path.startsWith(canonicalBase.path + File.separator)) {
            target =
              File(canonicalBase, "download_${System.currentTimeMillis()}.bin").canonicalFile
          }
          FileOutputStream(target).use { out ->
            out.write(decoded)
            out.fd.sync()
          }
          mainHandler.post {
            hostCallbacks?.onBlobSaved(target.name, target.absolutePath)
          }
        }.onFailure { err ->
          Log.w(TAG, "Failed saving Blob download '$safeName' ($mimeType): ${err.message}")
        }
      }
    }
  }

  private fun updateTab(tabId: String, transform: (BrowserTabState) -> BrowserTabState) {
    val cur = _state.value
    var changed = false
    val nextTabs =
      cur.tabs.map { tab ->
        if (tab.id == tabId) {
          changed = true
          transform(tab)
        } else {
          tab
        }
      }
    if (changed) {
      _state.value = cur.copy(tabs = nextTabs)
    }
  }

  private fun destroyWebViewSafely(webView: WebView) {
    try {
      runCatching { webView.stopLoading() }
      runCatching { webView.onPause() }
      runCatching { webView.webChromeClient = null }
      runCatching { webView.webViewClient = WebViewClient() }
      runCatching { webView.setDownloadListener(null) }
      runCatching { webView.setOnScrollChangeListener(null) }
      runCatching { webView.removeJavascriptInterface(JS_BRIDGE_NAME) }
      runCatching { webView.clearHistory() }
      runCatching { (webView.parent as? ViewGroup)?.removeView(webView) }
      runCatching { webView.removeAllViews() }
    } finally {
      runCatching { webView.destroy() }
    }
  }

  companion object {
    private const val TAG = "BrowserTabManager"
    private const val SNIFFER_TAG = "BrowserSniffer"
    private const val JS_BRIDGE_NAME = "OneForAllBridge"
    private const val MAX_URL_CHARS = 4096
    private const val MAX_BLOB_BASE64_CHARS = 80 * 1024 * 1024 // ~60 MB decoded safeguard
    private const val MAX_YT_SESSION_JSON_CHARS = 512 * 1024 // 512 KB cap for /youtubei/v1/player payloads
    private const val MAX_SNIFFED_ENTRIES_PER_TAB = 64
    private const val DEFERRED_PAUSE_TIMERS_MS = 250L
    private const val COOKIE_FLUSH_DEBOUNCE_MS = 1000L
    private const val SESSION_PUSH_DEBOUNCE_MS = 150L
    private const val MAX_VALID_VISITOR_DATA_LEN = 128

    private const val PAUSE_MEDIA_JS =
      "(function(){try{document.querySelectorAll('video,audio').forEach(function(e){try{e.pause();}catch(_){}});}catch(_){}})();"

    private const val RESCAN_YOUTUBE_STREAMS_JS =
      "(function(){try{if(window.__ofaScanYouTube){window.__ofaScanYouTube();}}catch(_){}})();"

    private const val RESET_AND_RESCAN_YOUTUBE_JS =
      "(function(){try{if(window.__ofaResetAndScanYouTube){window.__ofaResetAndScanYouTube();}else if(window.__ofaScanYouTube){window.__ofaScanYouTube();}}catch(_){}})();"

    private val BLOCKED_RESPONSE_HEADERS = mapOf("Cache-Control" to "no-store")

    private val BUILTIN_UA_MAP =
      mapOf(
        "chrome_android" to
          "Mozilla/5.0 (Linux; Android 15; Pixel 9 Pro) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.6998.135 Mobile Safari/537.36",
        "chrome_desktop" to
          "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.6998.135 Safari/537.36",
        "tor_browser" to
          "Mozilla/5.0 (Windows NT 10.0; rv:128.0) Gecko/20100101 Firefox/128.0",
        "firefox_android" to
          "Mozilla/5.0 (Android 15; Mobile; rv:136.0) Gecko/136.0 Firefox/136.0",
        "firefox_desktop" to
          "Mozilla/5.0 (X11; Linux x86_64; rv:136.0) Gecko/20100101 Firefox/136.0",
        "brave" to
          "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Mobile Safari/537.36",
        "edge" to
          "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36 Edg/134.0.0.0",
        "safari" to
          "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_7_4) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15",
      )

    private val VERSION_MARKER_REGEX = Regex("""Version/\d+(\.\d+)*\s*""")

    /**
     * Resolves the user's HTTP/HTTPS User-Agent and strips `; wv)` and `Version/x.x` WebView
     * markers so modern encrypted web apps (e.g. `drive.proton.me/u/1`) treat the browser as a
     * full standards-compliant Chromium browser.
     */
    fun resolveCleanChromeUserAgent(url: String, settings: AppSettingsDto): String {
      val isHttps = !url.lowercase(Locale.US).startsWith("http://")
      val key = (if (isHttps) settings.activeHttpsUa else settings.activeHttpUa).trim()
      val rawUa =
        BUILTIN_UA_MAP[key]
          ?: settings.customUserAgents.firstOrNull { it.id == key || it.name.equals(key, true) }?.value
          ?: key.takeIf { it.contains('/') }
          ?: BUILTIN_UA_MAP.getValue("chrome_android")

      return rawUa
        .replace("; wv)", ")")
        .replace(";wv)", ")")
        .replace(VERSION_MARKER_REGEX, "")
        .replace(Regex("""\s{2,}"""), " ")
        .trim()
    }

    fun normalizeUrlOrSearch(rawInput: String): String {
      val trimmed = rawInput.trim()
      if (trimmed.isEmpty()) return ""
      val lower = trimmed.lowercase(Locale.US)
      if (lower.startsWith("http://") || lower.startsWith("https://")) return trimmed
      if (lower.startsWith("magnet:?") || lower.startsWith("ed2k://")) return trimmed
      val looksLikeHost =
        !trimmed.contains(' ') &&
          (trimmed.contains('.') || lower.endsWith(".onion") || lower.startsWith("localhost"))
      return if (looksLikeHost) {
        if (lower.endsWith(".onion")) "http://$trimmed" else "https://$trimmed"
      } else {
        "https://duckduckgo.com/?q=${Uri.encode(trimmed)}"
      }
    }

    fun extractHostDomain(url: String): String =
      runCatching {
        Uri.parse(url).host?.lowercase(Locale.US)?.removePrefix("www.").orEmpty()
      }.getOrDefault("")

    fun extractOrigin(url: String?): String? {
      val raw = url?.trim()?.takeIf { it.isNotEmpty() } ?: return null
      return runCatching {
        val uri = Uri.parse(raw)
        val scheme = uri.scheme?.takeIf { it.isNotBlank() } ?: return null
        val host = uri.host?.takeIf { it.isNotBlank() } ?: return null
        val portPart = if (uri.port > 0) ":${uri.port}" else ""
        "$scheme://$host$portPart"
      }.getOrNull()
    }

    fun isOnionHost(url: String): Boolean = extractHostDomain(url).endsWith(".onion")

    fun isMediaCandidatePage(url: String): Boolean {
      val host = extractHostDomain(url)
      return host == "youtube.com" ||
        host.endsWith(".youtube.com") ||
        host == "youtu.be" ||
        host.endsWith("vimeo.com") ||
        host.endsWith("dailymotion.com") ||
        host.endsWith("twitch.tv") ||
        host.endsWith("tiktok.com") ||
        host.endsWith("x.com") ||
        host.endsWith("twitter.com") ||
        host.endsWith("instagram.com") ||
        host.endsWith("reddit.com")
    }

    fun extractYouTubeVideoId(url: String): String? {
      if (url.isBlank()) return null
      return runCatching {
        val uri = Uri.parse(url)
        val host = uri.host?.lowercase(Locale.US)?.removePrefix("www.").orEmpty()
        when {
          host == "youtu.be" -> uri.pathSegments.firstOrNull()?.takeIf { it.length in 6..20 }
          host == "youtube.com" || host.endsWith(".youtube.com") -> {
            uri.getQueryParameter("v")?.trim()?.takeIf { it.length in 6..20 }
              ?: uri.pathSegments.let { segs ->
                if (segs.size >= 2 && (segs[0] == "shorts" || segs[0] == "embed" || segs[0] == "live")) {
                  segs[1].takeIf { it.length in 6..20 }
                } else {
                  null
                }
              }
          }
          else -> null
        }
      }.getOrNull()
    }

    /**
     * Returns true when [urlA] and [urlB] represent the same page or the same YouTube video ID
     * (preventing YouTube SPA `history.replaceState` query tweaks like `&t=1s` or `&pp=...` from
     * wiping captured `googlevideo.com/videoplayback` streams).
     */
    fun isSameLogicalPage(urlA: String, urlB: String): Boolean {
      if (urlA.isBlank() || urlB.isBlank()) return false
      if (urlA == urlB) return true
      val ytA = extractYouTubeVideoId(urlA)
      val ytB = extractYouTubeVideoId(urlB)
      if (ytA != null && ytB != null) {
        return ytA == ytB
      }
      return urlA.substringBefore('#') == urlB.substringBefore('#')
    }

    fun isYouTubeUrl(url: String): Boolean {
      if (url.isBlank()) return false
      val host = extractHostDomain(url)
      return host == "youtube.com" || host.endsWith(".youtube.com") || host == "youtu.be"
    }

    /**
     * Validates `visitorData` so corrupt/oversized strings (e.g. 452-char blobs or HTML/JSON)
     * never poison Rust InnerTube requests.
     */
    fun sanitizeVisitorData(raw: String?): String? {
      val trimmed =
        raw?.trim()?.trim('"', '\'')?.trim()?.takeIf { it.isNotEmpty() } ?: return null
      if (trimmed.length > MAX_VALID_VISITOR_DATA_LEN) return null
      for (ch in trimmed) {
        if (
          ch.isWhitespace() ||
            ch.isISOControl() ||
            ch == '{' ||
            ch == '}' ||
            ch == '<' ||
            ch == '>' ||
            ch == '"' ||
            ch == '\'' ||
            ch == '\\'
        ) {
          return null
        }
      }
      return trimmed
    }

    private val ITAG_PATH_REGEX = Regex("""/itag/(\d{1,4})(?:/|$)""")
    private val ITAG_QUERY_REGEX = Regex("""(?:[?&]|%26)itag=(\d{1,4})(?:[&#]|$)""")
    private val POT_QUERY_REGEX = Regex("""(?:[?&]|%26)pot=([^&#\s]+)""")

    fun extractGoogleVideoItag(uri: Uri?, rawUrl: String): String? {
      val qItag = uri?.getQueryParameter("itag")?.trim()
      if (!qItag.isNullOrEmpty() && qItag.all { it.isDigit() }) {
        return qItag
      }
      val pathMatch = ITAG_PATH_REGEX.find(uri?.path ?: rawUrl)
      if (pathMatch != null) {
        return pathMatch.groupValues[1]
      }
      return ITAG_QUERY_REGEX.find(rawUrl)?.groupValues?.getOrNull(1)
    }

    fun extractGoogleVideoPot(uri: Uri?, rawUrl: String): String? {
      val qPot = uri?.getQueryParameter("pot")?.trim()?.takeIf { it.length >= 8 }
      if (qPot != null) return qPot
      val m = POT_QUERY_REGEX.find(rawUrl)?.groupValues?.getOrNull(1) ?: return null
      return runCatching { Uri.decode(m).trim() }.getOrDefault(m).takeIf { it.length >= 8 }
    }

    private val EMPTY_BYTES = ByteArray(0)

    private fun isGoogleVideoPlaybackUrl(url: String): Boolean {
      val lower = url.lowercase(Locale.US)
      return lower.contains("googlevideo.com/videoplayback")
    }

    private fun buildGoogleVideoDedupKey(
      uri: Uri,
      itagOverride: String?,
      fallbackUrl: String,
    ): String {
      val itag =
        itagOverride?.takeIf { it.isNotEmpty() }
          ?: extractGoogleVideoItag(uri, fallbackUrl)
      if (itag != null) {
        val mime = uri.getQueryParameter("mime")?.trim().orEmpty()
        return "gv:$itag:$mime"
      }
      val id = uri.getQueryParameter("id")?.trim().orEmpty()
      val clen = uri.getQueryParameter("clen")?.trim().orEmpty()
      return if (id.isNotEmpty() || clen.isNotEmpty()) {
        "gv:$id:$clen"
      } else {
        fallbackUrl.substringBefore("&range=").substringBefore("?range=")
      }
    }

    private fun isSniffableMediaUrl(url: String): Boolean {
      val lower = url.lowercase(Locale.US)
      return lower.contains(".m3u8") ||
        lower.contains(".mpd") ||
        lower.contains(".mp4") ||
        lower.contains(".webm") ||
        lower.contains(".m4a") ||
        lower.contains(".opus") ||
        lower.contains("googlevideo.com/videoplayback")
    }

    private fun inferResourceType(request: WebResourceRequest, url: String): String {
      if (request.isForMainFrame) return "main_frame"
      val accept = request.requestHeaders["Accept"]?.lowercase(Locale.US).orEmpty()
      val lower = url.lowercase(Locale.US)
      return when {
        accept.contains("text/css") || lower.endsWith(".css") -> "stylesheet"
        accept.contains("image/") ||
          lower.endsWith(".png") ||
          lower.endsWith(".jpg") ||
          lower.endsWith(".jpeg") ||
          lower.endsWith(".webp") ||
          lower.endsWith(".gif") ||
          lower.endsWith(".svg") -> "image"
        lower.endsWith(".js") || lower.contains(".js?") -> "script"
        isSniffableMediaUrl(lower) -> "media"
        accept.contains("application/json") ||
          request.requestHeaders["X-Requested-With"] != null -> "xmlhttprequest"
        accept.contains("text/html") -> "sub_frame"
        else -> "other"
      }
    }

    private fun emptyBlockedResponse(): WebResourceResponse =
      WebResourceResponse(
        "text/plain",
        "utf-8",
        204,
        "No Content",
        BLOCKED_RESPONSE_HEADERS,
        ByteArrayInputStream(EMPTY_BYTES),
      )

    private fun sanitizeFileName(raw: String): String {
      val base = File(raw.ifBlank { "download_${System.currentTimeMillis()}.bin" }).name
      val cleaned = base.replace(Regex("""[^A-Za-z0-9._\- ()]"""), "_").trim('.')
      return cleaned.ifBlank { "download_${System.currentTimeMillis()}.bin" }.take(128)
    }

    /**
     * Lightweight idempotent injected JavaScript (`window.__ofaYtHooked`) bridging:
     * 1) SPA History API & YouTube Polymer/mobile events (`pushState`, `replaceState`, `popstate`,
     *    `hashchange`, `yt-navigate-finish`, `yt-page-data-updated`, `yt-player-updated`) so every
     *    SPA video switch resets JS dedup caches, updates the URL bar, and captures the new video.
     * 2) `window.fetch` and `XMLHttpRequest.prototype.open`/`send` wrapping (strictly once per page):
     *    - Intercepts `/youtubei/v1/player` requests & cloned JSON responses to capture `videoId`,
     *      `poToken`, `visitorData`, `sts`, `clientVersion`, `videoDetails`, `hlsManifestUrl`, and
     *      compact `formats` + `adaptiveFormats`, forwarding once per change via
     *      `OneForAllBridge.onYouTubeSessionCaptured(...)`.
     *    - Intercepts `googlevideo.com/videoplayback` requests to extract `pot=` (even on `sabr=1`)
     *      and forwards concrete `itag` streams to `OneForAllBridge.onMediaSniffed(...)`.
     * 3) Live player harvesting (`window.ytcfg`, `window.ytInitialPlayerResponse`,
     *    `#movie_player.getPlayerResponse()`) verified against the current URL's video ID.
     * 4) `<a download href="blob:...">` click interception for encrypted client-side Blob downloads.
     */
    private val SPA_AND_BLOB_HOOK_JS =
      """
      (function(){
        if (window.__ofaYtHooked) {
          try { if (window.__ofaScanYouTube) window.__ofaScanYouTube(); } catch (_s) {}
          return;
        }
        window.__ofaYtHooked = true;
        window.__ofaHooksInstalled = true;

        var seenMedia = Object.create(null);
        var seenMediaCount = 0;
        var lastVideoId = '';
        var lastEmittedSessionSig = '';
        var cachedPot = '';
        var cachedVd = '';
        var cachedSts = 0;
        var cachedClientVer = '';

        function isYtHost(){
          try {
            var h = (window.location && window.location.hostname) ? window.location.hostname.toLowerCase() : '';
            return h.indexOf('youtube.com') !== -1 || h.indexOf('youtu.be') !== -1;
          } catch (_e) { return false; }
        }

        function getYtVid(href){
          try {
            var u = new URL(href || window.location.href);
            var v = u.searchParams.get('v');
            if (v && v.length >= 6 && v.length <= 20) return v;
            var m = u.pathname.match(/^\/(shorts|embed|live)\/([^\/?#]+)/);
            if (m && m[2] && m[2].length >= 6 && m[2].length <= 20) return m[2];
            if (u.hostname.toLowerCase().indexOf('youtu.be') !== -1) {
              var seg = u.pathname.replace(/^\/+/, '').split('/')[0];
              if (seg && seg.length >= 6 && seg.length <= 20) return seg;
            }
            return '';
          } catch (_e) { return ''; }
        }

        function cleanVd(raw){
          if (!raw || typeof raw !== 'string') return '';
          var t = raw.trim();
          if (!t || t.length > 128) return '';
          if (/[\s{}<>"'\\]/.test(t)) return '';
          return t;
        }

        function extractItagFromUrl(rawUrl){
          try {
            var u = new URL(rawUrl, window.location.href);
            var q = u.searchParams.get('itag');
            if (q && /^\d{1,4}$/.test(q)) return q;
            var pm = u.pathname.match(/\/itag\/(\d{1,4})(?:\/|$)/);
            if (pm) return pm[1];
          } catch (_e) {}
          var m = String(rawUrl || '').match(/(?:[?&]|\/)itag[=\/](\d{1,4})/);
          return m ? m[1] : '';
        }

        function extractPotFromUrl(rawUrl){
          try {
            var u = new URL(rawUrl, window.location.href);
            var p = u.searchParams.get('pot');
            if (p && p.length >= 8) return p;
          } catch (_e) {}
          return '';
        }

        function readYtCfg(){
          try {
            if (window.ytcfg && typeof window.ytcfg.get === 'function') {
              var vd = cleanVd(window.ytcfg.get('VISITOR_DATA'));
              if (vd) cachedVd = vd;
              var sts = Number(window.ytcfg.get('STS') || 0);
              if (sts > 10000) cachedSts = sts;
              var cv = window.ytcfg.get('INNERTUBE_CLIENT_VERSION');
              if (cv && typeof cv === 'string') cachedClientVer = cv.trim();
              var pt = window.ytcfg.get('PO_TOKEN');
              if (pt && typeof pt === 'string' && pt.length >= 8) cachedPot = pt.trim();
            }
            if (cachedVd && window.$JS_BRIDGE_NAME && window.$JS_BRIDGE_NAME.onVisitorData) {
              window.$JS_BRIDGE_NAME.onVisitorData(cachedVd);
            }
          } catch (_c) {}
        }

        function compactFormatList(arr){
          var out = [];
          if (!Array.isArray(arr)) return out;
          for (var i = 0; i < arr.length && out.length < 48; i++) {
            var f = arr[i];
            if (!f || typeof f !== 'object') continue;
            if (typeof f.url !== 'string' || !f.url) continue;
            var item = {
              url: f.url,
              itag: f.itag,
              mimeType: f.mimeType || ''
            };
            if (f.width) item.width = f.width;
            if (f.height) item.height = f.height;
            if (f.fps) item.fps = f.fps;
            if (f.bitrate) item.bitrate = f.bitrate;
            if (f.averageBitrate) item.averageBitrate = f.averageBitrate;
            if (f.contentLength) item.contentLength = String(f.contentLength);
            if (f.qualityLabel) item.qualityLabel = String(f.qualityLabel);
            if (f.approxDurationMs) item.approxDurationMs = String(f.approxDurationMs);
            out.push(item);
          }
          return out;
        }

        function emitYouTubeSession(partial){
          try {
            if (!window.$JS_BRIDGE_NAME || !window.$JS_BRIDGE_NAME.onYouTubeSessionCaptured) return;
            readYtCfg();
            var curVid = getYtVid(window.location.href);
            var vid = (partial && partial.video_id) ? String(partial.video_id).trim() : curVid;
            if (!vid) return;
            if (curVid && vid !== curVid) return;

            var pot = (partial && partial.po_token) ? String(partial.po_token).trim() : cachedPot;
            if (pot && pot.length >= 8) cachedPot = pot; else pot = cachedPot;

            var vd = cleanVd(partial && partial.visitor_data) || cachedVd;
            if (vd) cachedVd = vd;

            var sts = Number((partial && partial.sts) || 0) || cachedSts;
            if (sts > 10000) cachedSts = sts; else sts = 0;

            var cv = (partial && partial.client_version) ? String(partial.client_version).trim() : cachedClientVer;
            if (cv) cachedClientVer = cv;

            var hls = (partial && typeof partial.hls_manifest_url === 'string' && partial.hls_manifest_url.indexOf('http') === 0)
              ? partial.hls_manifest_url.trim()
              : '';
            var formats = (partial && Array.isArray(partial.formats)) ? partial.formats : [];
            var adaptive = (partial && Array.isArray(partial.adaptive_formats)) ? partial.adaptive_formats : [];

            if (!pot && !hls && formats.length === 0 && adaptive.length === 0) return;

            var sig = vid + '|' + pot + '|' + (hls ? hls.length : 0) + '|' + formats.length + '|' + adaptive.length + '|' + vd + '|' + sts + '|' + cv;
            if (sig === lastEmittedSessionSig) return;
            lastEmittedSessionSig = sig;

            var payload = {
              video_id: vid,
              referer: window.location.href,
              origin: 'https://www.youtube.com'
            };
            if (pot) { payload.po_token = pot; payload.pot = pot; }
            if (vd) payload.visitor_data = vd;
            if (sts > 10000) payload.sts = sts;
            if (cv) payload.client_version = cv;
            if (hls) payload.hls_manifest_url = hls;
            if (partial && partial.title) payload.title = String(partial.title);
            if (partial && partial.author) payload.author = String(partial.author);
            if (partial && partial.duration_secs > 0) payload.duration_secs = Number(partial.duration_secs);
            if (partial && partial.thumbnail_url) payload.thumbnail_url = String(partial.thumbnail_url);
            if (formats.length > 0) payload.formats = formats;
            if (adaptive.length > 0) payload.adaptive_formats = adaptive;

            window.$JS_BRIDGE_NAME.onYouTubeSessionCaptured(JSON.stringify(payload));
          } catch (_em) {}
        }

        function processPlayerResponseObject(pr, reqMeta){
          try {
            if (!pr || typeof pr !== 'object') return;
            var vdObj = pr.videoDetails || {};
            var curVid = getYtVid(window.location.href);
            var vid = (vdObj.videoId && typeof vdObj.videoId === 'string')
              ? vdObj.videoId.trim()
              : ((reqMeta && reqMeta.video_id) ? reqMeta.video_id : curVid);
            if (!vid) return;
            if (curVid && vid !== curVid) return;

            var respVd = cleanVd(pr.responseContext && pr.responseContext.visitorData);
            var sd = pr.streamingData || {};
            var hls = (typeof sd.hlsManifestUrl === 'string' && sd.hlsManifestUrl) ? sd.hlsManifestUrl : '';
            var formats = compactFormatList(sd.formats);
            var adaptive = compactFormatList(sd.adaptiveFormats);

            var thumbUrl = '';
            try {
              var thumbs = vdObj.thumbnail && vdObj.thumbnail.thumbnails;
              if (Array.isArray(thumbs) && thumbs.length > 0) {
                thumbUrl = thumbs[thumbs.length - 1].url || '';
              }
            } catch (_t) {}

            var dur = parseInt(vdObj.lengthSeconds || '0', 10);
            if (!isFinite(dur) || dur < 0) dur = 0;

            emitYouTubeSession({
              video_id: vid,
              title: vdObj.title || '',
              author: vdObj.author || '',
              duration_secs: dur,
              thumbnail_url: thumbUrl,
              po_token: (reqMeta && reqMeta.po_token) ? reqMeta.po_token : '',
              visitor_data: respVd || (reqMeta && reqMeta.visitor_data) || '',
              sts: (reqMeta && reqMeta.sts) ? reqMeta.sts : 0,
              client_version: (reqMeta && reqMeta.client_version) ? reqMeta.client_version : '',
              hls_manifest_url: hls,
              formats: formats,
              adaptive_formats: adaptive
            });
          } catch (_pr) {}
        }

        function extractPlayerRequestMeta(body){
          var meta = { video_id: '', po_token: '', visitor_data: '', sts: 0, client_version: '' };
          try {
            if (!body) return meta;
            var text = (typeof body === 'string') ? body : '';
            if (!text || text.length > 262144 || text.charAt(0) !== '{') return meta;
            var obj = JSON.parse(text);
            if (obj.videoId && typeof obj.videoId === 'string') meta.video_id = obj.videoId.trim();
            if (obj.serviceIntegrityDimensions && typeof obj.serviceIntegrityDimensions.poToken === 'string') {
              meta.po_token = obj.serviceIntegrityDimensions.poToken.trim();
              if (meta.po_token.length >= 8) cachedPot = meta.po_token;
            }
            if (obj.context && obj.context.client) {
              var vd = cleanVd(obj.context.client.visitorData);
              if (vd) { meta.visitor_data = vd; cachedVd = vd; }
              if (typeof obj.context.client.clientVersion === 'string') {
                meta.client_version = obj.context.client.clientVersion.trim();
                if (meta.client_version) cachedClientVer = meta.client_version;
              }
            }
            if (obj.playbackContext && obj.playbackContext.contentPlaybackContext && obj.playbackContext.contentPlaybackContext.signatureTimestamp) {
              var s = Number(obj.playbackContext.contentPlaybackContext.signatureTimestamp);
              if (s > 10000) { meta.sts = s; cachedSts = s; }
            }
          } catch (_m) {}
          return meta;
        }

        function resetStateForNewVideo(forceReset){
          var curVid = getYtVid(window.location.href);
          if (!forceReset && curVid && curVid === lastVideoId) return false;
          lastVideoId = curVid;
          seenMedia = Object.create(null);
          seenMediaCount = 0;
          lastEmittedSessionSig = '';
          cachedPot = '';
          return true;
        }
        lastVideoId = getYtVid(window.location.href);

        function notifyUrl(){
          try {
            if (window.$JS_BRIDGE_NAME && window.$JS_BRIDGE_NAME.onUrlChanged) {
              window.$JS_BRIDGE_NAME.onUrlChanged(window.location.href);
            }
          } catch (_e) {}
        }

        function reportMediaUrl(rawUrl, mimeHint){
          try {
            if (!rawUrl || typeof rawUrl !== 'string') return;
            var lower = rawUrl.toLowerCase();
            var isGv = lower.indexOf('googlevideo.com/videoplayback') !== -1;
            var isManifest = lower.indexOf('.m3u8') !== -1 || lower.indexOf('.mpd') !== -1;
            if (!isGv && !isManifest) return;
            if (lower.indexOf('http://') !== 0 && lower.indexOf('https://') !== 0) {
              try { rawUrl = new URL(rawUrl, window.location.href).href; } catch (_u) { return; }
            }
            var dedupKey = rawUrl;
            if (isGv) {
              var pot = extractPotFromUrl(rawUrl);
              if (pot) {
                cachedPot = pot;
                emitYouTubeSession({ video_id: getYtVid(window.location.href), po_token: pot });
              }
              var itag = extractItagFromUrl(rawUrl);
              if (!itag) {
                // Skip SABR/UMP itag-less URLs so Rust & logs stay clean while still keeping pot=
                return;
              }
              try {
                var parsed = new URL(rawUrl);
                var mime = parsed.searchParams.get('mime') || mimeHint || '';
                dedupKey = 'gv:' + itag + ':' + mime + ':' + (pot ? '1' : '0');
                if (!mimeHint && mime) mimeHint = mime;
              } catch (_p) {
                dedupKey = 'gv:' + itag + ':' + (pot ? '1' : '0');
              }
            }
            if (seenMedia[dedupKey]) return;
            if (seenMediaCount > 128) {
              seenMedia = Object.create(null);
              seenMediaCount = 0;
            }
            seenMedia[dedupKey] = 1;
            seenMediaCount++;
            if (window.$JS_BRIDGE_NAME && window.$JS_BRIDGE_NAME.onMediaSniffed) {
              window.$JS_BRIDGE_NAME.onMediaSniffed(rawUrl, mimeHint || '');
            }
          } catch (_e) {}
        }

        function scanYouTubePlayerResponse(){
          try {
            if (!isYtHost()) return;
            readYtCfg();
            var curVid = getYtVid(window.location.href);
            var mp = document.getElementById('movie_player') || document.querySelector('.html5-video-player');
            if (mp && typeof mp.getPlayerResponse === 'function') {
              var pr = mp.getPlayerResponse();
              if (pr && pr.streamingData) {
                processPlayerResponseObject(pr, null);
              }
            }
            if (window.ytInitialPlayerResponse && window.ytInitialPlayerResponse.streamingData) {
              var initVid = window.ytInitialPlayerResponse.videoDetails && window.ytInitialPlayerResponse.videoDetails.videoId;
              if (!curVid || !initVid || initVid === curVid) {
                processPlayerResponseObject(window.ytInitialPlayerResponse, null);
              }
            }
            if (window.ytplayer && window.ytplayer.config && window.ytplayer.config.args) {
              var rawResp = window.ytplayer.config.args.raw_player_response;
              if (rawResp && rawResp.streamingData) {
                var rawVid = rawResp.videoDetails && rawResp.videoDetails.videoId;
                if (!curVid || !rawVid || rawVid === curVid) {
                  processPlayerResponseObject(rawResp, null);
                }
              }
            }
          } catch (_y) {}
        }

        function resetAndScanYouTube(){
          try {
            resetStateForNewVideo(true);
            notifyUrl();
            scanYouTubePlayerResponse();
            setTimeout(scanYouTubePlayerResponse, 500);
            setTimeout(scanYouTubePlayerResponse, 1400);
          } catch (_r) {}
        }

        window.__ofaScanYouTube = scanYouTubePlayerResponse;
        window.__ofaResetAndScanYouTube = resetAndScanYouTube;

        function onSpaNavigation(forceDelay){
          try {
            var changed = resetStateForNewVideo(false);
            notifyUrl();
            if (changed || forceDelay) {
              scanYouTubePlayerResponse();
              setTimeout(scanYouTubePlayerResponse, 450);
              setTimeout(scanYouTubePlayerResponse, 1300);
            }
          } catch (_n) {}
        }

        try {
          var origPush = history.pushState;
          history.pushState = function(){
            var ret = origPush.apply(this, arguments);
            onSpaNavigation(true);
            return ret;
          };
          var origReplace = history.replaceState;
          history.replaceState = function(){
            var ret = origReplace.apply(this, arguments);
            onSpaNavigation(false);
            return ret;
          };
          window.addEventListener('popstate', function(){ onSpaNavigation(true); }, true);
          window.addEventListener('hashchange', function(){ onSpaNavigation(false); }, true);
          window.addEventListener('yt-navigate-finish', function(){ onSpaNavigation(true); }, true);
          window.addEventListener('yt-page-data-updated', function(){ onSpaNavigation(true); }, true);
          window.addEventListener('yt-player-updated', scanYouTubePlayerResponse, true);
        } catch (_e) {}

        try {
          if (typeof window.fetch === 'function') {
            var origFetch = window.fetch;
            window.fetch = function(input, init){
              var reqUrl = '';
              var isYtPlayer = false;
              var reqMeta = null;
              try {
                reqUrl = (typeof input === 'string') ? input : (input && input.url ? input.url : '');
                if (reqUrl) {
                  reportMediaUrl(reqUrl, '');
                  isYtPlayer = reqUrl.indexOf('/youtubei/v1/player') !== -1;
                  if (isYtPlayer && init && typeof init.body === 'string') {
                    reqMeta = extractPlayerRequestMeta(init.body);
                  }
                }
              } catch (_f) {}

              var promise = origFetch.apply(this, arguments);
              if (isYtPlayer && promise && typeof promise.then === 'function') {
                promise.then(function(resp){
                  try {
                    if (resp && resp.ok && typeof resp.clone === 'function') {
                      resp.clone().json().then(function(data){
                        processPlayerResponseObject(data, reqMeta);
                      }).catch(function(){});
                    }
                  } catch (_fc) {}
                }).catch(function(){});
              }
              return promise;
            };
          }

          if (window.XMLHttpRequest && window.XMLHttpRequest.prototype) {
            var origOpen = window.XMLHttpRequest.prototype.open;
            var origSend = window.XMLHttpRequest.prototype.send;
            window.XMLHttpRequest.prototype.open = function(method, url){
              try {
                var uStr = (typeof url === 'string') ? url : ((url && typeof url.toString === 'function') ? url.toString() : '');
                this.__ofaReqUrl = uStr;
                if (uStr) reportMediaUrl(uStr, '');
              } catch (_xo) {}
              return origOpen.apply(this, arguments);
            };
            window.XMLHttpRequest.prototype.send = function(body){
              try {
                var uStr = this.__ofaReqUrl || '';
                if (uStr.indexOf('/youtubei/v1/player') !== -1) {
                  var reqMeta = extractPlayerRequestMeta(body);
                  this.addEventListener('load', function(){
                    try {
                      if (this.status >= 200 && this.status < 300) {
                        var data = null;
                        if (this.responseType === 'json' && this.response && typeof this.response === 'object') {
                          data = this.response;
                        } else if ((!this.responseType || this.responseType === 'text') && typeof this.responseText === 'string' && this.responseText.length > 0) {
                          data = JSON.parse(this.responseText);
                        }
                        if (data) processPlayerResponseObject(data, reqMeta);
                      }
                    } catch (_xl) {}
                  });
                }
              } catch (_xs) {}
              return origSend.apply(this, arguments);
            };
          }
        } catch (_e) {}

        try {
          document.addEventListener('click', function(ev){
            var el = ev.target && ev.target.closest ? ev.target.closest('a[download]') : null;
            if (!el) return;
            var href = el.getAttribute('href') || '';
            if (href.indexOf('blob:') === 0 || href.indexOf('data:') === 0) {
              var fname = el.getAttribute('download') || 'download.bin';
              fetch(href).then(function(r){ return r.blob(); }).then(function(b){
                var rd = new FileReader();
                rd.onloadend = function(){
                  var res = rd.result || '';
                  var idx = res.indexOf(',');
                  if (idx > 0 && window.$JS_BRIDGE_NAME && window.$JS_BRIDGE_NAME.onBlobDownloaded) {
                    window.$JS_BRIDGE_NAME.onBlobDownloaded(res.slice(idx + 1), fname, b.type || 'application/octet-stream');
                  }
                };
                rd.readAsDataURL(b);
              }).catch(function(){});
            }
          }, true);
        } catch (_e) {}

        scanYouTubePlayerResponse();
        setTimeout(scanYouTubePlayerResponse, 600);
        setTimeout(scanYouTubePlayerResponse, 1800);
      })();
      """.trimIndent()
  }
}
