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
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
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
    visitorDataByTab.remove(tabId)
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
      runCatching { wv.evaluateJavascript(RESCAN_YOUTUBE_STREAMS_JS, null) }
    }
  }

  private fun clearSniffedStateForTab(tabId: String) {
    sniffedEntriesByTab[tabId]?.clear()
    loggedItagsByTab[tabId]?.clear()
    visitorDataByTab.remove(tabId)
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
          if (safeUrl.isNotEmpty() && !isSameLogicalPage(prevUrl, safeUrl)) {
            clearSniffedStateForTab(tabId)
          }
          lastPageUrlByTab[tabId] = safeUrl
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
              sniffedRevision = if (retainedCount == 0) 0 else it.sniffedRevision,
            )
          }
        }

        override fun doUpdateVisitedHistory(view: WebView, url: String?, isReload: Boolean) {
          val safeUrl = url.orEmpty()
          if (safeUrl.startsWith("http://") || safeUrl.startsWith("https://")) {
            lastPageUrlByTab[tabId] = safeUrl
            updateTab(tabId) {
              it.copy(
                url = safeUrl,
                isHomePage = false,
                canGoBack = view.canGoBack(),
                canGoForward = view.canGoForward(),
              )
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

          // Capture YouTube visitorData header from InnerTube XHRs on Chromium IO thread
          val reqHeaders = request.requestHeaders
          val reqVisitorId =
            reqHeaders.entries.firstOrNull { it.key.equals("X-Goog-Visitor-Id", true) }?.value
              ?.trim()
              ?.takeIf { it.isNotEmpty() }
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
    val dedupKey =
      if (isGoogleVideo && parsedUri != null) {
        buildGoogleVideoDedupKey(parsedUri, reqUrl)
      } else {
        reqUrl
      }
    val existing = bag[dedupKey]
    val potParam = parsedUri?.getQueryParameter("pot")?.trim()?.takeIf { it.isNotEmpty() }
    val cachedVisitor = reqVisitorId ?: visitorDataByTab[tabId]

    val needsInsert = existing == null
    val needsUpgrade =
      existing != null &&
        isGoogleVideo &&
        ((potParam != null && existing.pot != potParam) ||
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

    val entry =
      SniffedMediaInputDto(
        url = chosenUrl,
        mimeType = mimeHint,
        referer = referer ?: existing?.referer,
        origin = origin ?: existing?.origin,
        cookie = cookie?.takeIf { it.isNotBlank() } ?: existing?.cookie,
        userAgent = userAgent,
        pot = potParam ?: existing?.pot,
        visitorData = visitorData,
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
      if (isGoogleVideo) {
        val itagLabel = parsedUri?.getQueryParameter("itag")?.trim().orEmpty().ifEmpty { "unknown" }
        val hasPot = !entry.pot.isNullOrBlank() || entry.url.contains("pot=", ignoreCase = true)
        val loggedSet = loggedItagsByTab[tabId]
        if (loggedSet == null || loggedSet.add(itagLabel)) {
          Log.i(
            SNIFFER_TAG,
            "Captured googlevideo stream (itag=$itagLabel, hasPot=$hasPot)",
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
            sniffedRevision = if (retainedCount == 0) 0 else it.sniffedRevision,
          )
        }
      }
    }

    @JavascriptInterface
    fun onVisitorData(visitorData: String?) {
      val clean = visitorData?.trim().orEmpty()
      if (clean.length !in 4..256) return
      if (clean.any { it.isISOControl() || it.isWhitespace() }) return
      visitorDataByTab[tabId] = clean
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
    private const val MAX_SNIFFED_ENTRIES_PER_TAB = 64
    private const val DEFERRED_PAUSE_TIMERS_MS = 250L
    private const val COOKIE_FLUSH_DEBOUNCE_MS = 1000L

    private const val PAUSE_MEDIA_JS =
      "(function(){try{document.querySelectorAll('video,audio').forEach(function(e){try{e.pause();}catch(_){}});}catch(_){}})();"

    private const val RESCAN_YOUTUBE_STREAMS_JS =
      "(function(){try{if(window.__ofaScanYouTube){window.__ofaScanYouTube();}}catch(_){}})();"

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

    private val EMPTY_BYTES = ByteArray(0)

    private fun isGoogleVideoPlaybackUrl(url: String): Boolean {
      val lower = url.lowercase(Locale.US)
      return lower.contains("googlevideo.com/videoplayback")
    }

    private fun buildGoogleVideoDedupKey(uri: Uri, fallbackUrl: String): String {
      val itag = uri.getQueryParameter("itag")?.trim()?.takeIf { it.isNotEmpty() }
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
     * Lightweight injected JavaScript bridging:
     * 1) SPA History API (`pushState`, `replaceState`, `popstate`, `hashchange`) -> real-time URL bar updates.
     * 2) `<a download href="blob:...">` click interception for encrypted client-side Blob downloads (Proton Drive).
     * 3) `window.fetch` and `XMLHttpRequest.prototype.open` interception (both GET & POST) for live YouTube
     *    `googlevideo.com/videoplayback` URLs carrying `pot=` proof-of-origin tokens and HLS/DASH manifests.
     * 4) Direct YouTube player streamingData harvesting (`window.ytInitialPlayerResponse?.streamingData`,
     *    `#movie_player.getPlayerResponse()?.streamingData`, and `ytcfg.get('VISITOR_DATA')`).
     */
    private val SPA_AND_BLOB_HOOK_JS =
      """
      (function(){
        function reportVisitorData(){
          try {
            if (!window.$JS_BRIDGE_NAME || !window.$JS_BRIDGE_NAME.onVisitorData) return;
            var vd = (window.ytcfg && typeof window.ytcfg.get === 'function') ? window.ytcfg.get('VISITOR_DATA') : '';
            if (!vd && window.ytInitialPlayerResponse && window.ytInitialPlayerResponse.responseContext && window.ytInitialPlayerResponse.responseContext.visitorData) {
              vd = window.ytInitialPlayerResponse.responseContext.visitorData;
            }
            if (vd && typeof vd === 'string') {
              window.$JS_BRIDGE_NAME.onVisitorData(vd);
            }
          } catch (_v) {}
        }
        if (window.__ofaHooksInstalled) {
          try { if (window.__ofaScanYouTube) window.__ofaScanYouTube(); } catch (_s) {}
          return;
        }
        window.__ofaHooksInstalled = true;
        var seenMedia = Object.create(null);
        var seenMediaCount = 0;
        var lastVideoId = '';
        function getYtVid(href){
          try {
            var u = new URL(href || window.location.href);
            var v = u.searchParams.get('v');
            if (v) return v;
            var m = u.pathname.match(/^\/(shorts|embed|live)\/([^\/?#]+)/);
            return m ? m[2] : '';
          } catch (_e) { return ''; }
        }
        function resetIfDifferentVideo(){
          var curVid = getYtVid(window.location.href);
          if (curVid && curVid === lastVideoId) return;
          lastVideoId = curVid;
          seenMedia = Object.create(null);
          seenMediaCount = 0;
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
              try {
                var parsed = new URL(rawUrl);
                var itag = parsed.searchParams.get('itag') || '';
                var pot = parsed.searchParams.get('pot') || '';
                var mime = parsed.searchParams.get('mime') || mimeHint || '';
                dedupKey = 'gv:' + itag + ':' + mime + ':' + (pot ? '1' : '0');
                if (!mimeHint && mime) mimeHint = mime;
              } catch (_p) {}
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
        function harvestStreamingData(sd){
          try {
            if (!sd || typeof sd !== 'object') return;
            if (typeof sd.hlsManifestUrl === 'string' && sd.hlsManifestUrl) {
              reportMediaUrl(sd.hlsManifestUrl, 'application/vnd.apple.mpegurl');
            }
            if (typeof sd.dashManifestUrl === 'string' && sd.dashManifestUrl) {
              reportMediaUrl(sd.dashManifestUrl, 'application/dash+xml');
            }
            var lists = [sd.formats, sd.adaptiveFormats];
            for (var i = 0; i < lists.length; i++) {
              var arr = lists[i];
              if (!Array.isArray(arr)) continue;
              for (var j = 0; j < arr.length; j++) {
                var f = arr[j];
                if (f && typeof f.url === 'string' && f.url) {
                  reportMediaUrl(f.url, (typeof f.mimeType === 'string') ? f.mimeType : '');
                }
              }
            }
          } catch (_h) {}
        }
        function scanYouTubePlayerResponse(){
          try {
            var host = (window.location && window.location.hostname) ? window.location.hostname.toLowerCase() : '';
            if (host.indexOf('youtube.com') === -1 && host.indexOf('youtu.be') === -1) return;
            reportVisitorData();
            if (window.ytInitialPlayerResponse && window.ytInitialPlayerResponse.streamingData) {
              harvestStreamingData(window.ytInitialPlayerResponse.streamingData);
            }
            if (window.ytplayer && window.ytplayer.config && window.ytplayer.config.args) {
              var rawResp = window.ytplayer.config.args.raw_player_response;
              if (rawResp && rawResp.streamingData) {
                harvestStreamingData(rawResp.streamingData);
              }
            }
            var mp = document.getElementById('movie_player') || document.querySelector('.html5-video-player');
            if (mp && typeof mp.getPlayerResponse === 'function') {
              var pr = mp.getPlayerResponse();
              if (pr && pr.streamingData) {
                harvestStreamingData(pr.streamingData);
              }
            }
          } catch (_y) {}
        }
        window.__ofaScanYouTube = scanYouTubePlayerResponse;
        try {
          var origPush = history.pushState;
          history.pushState = function(){
            var ret = origPush.apply(this, arguments);
            resetIfDifferentVideo();
            notifyUrl();
            setTimeout(scanYouTubePlayerResponse, 600);
            return ret;
          };
          var origReplace = history.replaceState;
          history.replaceState = function(){
            var ret = origReplace.apply(this, arguments);
            resetIfDifferentVideo();
            notifyUrl();
            return ret;
          };
          window.addEventListener('popstate', function(){
            resetIfDifferentVideo();
            notifyUrl();
            setTimeout(scanYouTubePlayerResponse, 600);
          }, true);
          window.addEventListener('hashchange', notifyUrl, true);
          window.addEventListener('yt-navigate-finish', function(){
            resetIfDifferentVideo();
            notifyUrl();
            scanYouTubePlayerResponse();
            setTimeout(scanYouTubePlayerResponse, 900);
          }, true);
          window.addEventListener('yt-player-updated', scanYouTubePlayerResponse, true);
        } catch (_e) {}
        try {
          if (typeof window.fetch === 'function') {
            var origFetch = window.fetch;
            window.fetch = function(input, init){
              try {
                var u = (typeof input === 'string') ? input : (input && input.url ? input.url : '');
                if (u) reportMediaUrl(u, '');
              } catch (_f) {}
              return origFetch.apply(this, arguments);
            };
          }
          if (window.XMLHttpRequest && window.XMLHttpRequest.prototype && window.XMLHttpRequest.prototype.open) {
            var origOpen = window.XMLHttpRequest.prototype.open;
            window.XMLHttpRequest.prototype.open = function(method, url){
              try {
                if (typeof url === 'string') reportMediaUrl(url, '');
                else if (url && typeof url.toString === 'function') reportMediaUrl(url.toString(), '');
              } catch (_x) {}
              return origOpen.apply(this, arguments);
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
        setTimeout(scanYouTubePlayerResponse, 800);
        setTimeout(scanYouTubePlayerResponse, 2500);
      })();
      """.trimIndent()
  }
}
