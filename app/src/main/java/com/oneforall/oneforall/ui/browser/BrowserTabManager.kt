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
import android.view.MotionEvent
import android.view.View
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
import androidx.annotation.Keep
import androidx.webkit.ProxyConfig
import androidx.webkit.ProxyController
import androidx.webkit.WebSettingsCompat
import androidx.webkit.WebViewFeature
import com.oneforall.oneforall.nativebridge.AppSettingsDto
import com.oneforall.oneforall.nativebridge.MediaFetchResultDto
import com.oneforall.oneforall.nativebridge.NativeRustBridge
import com.oneforall.oneforall.nativebridge.SniffedMediaInputDto
import java.io.ByteArrayInputStream
import java.io.File
import java.io.FileOutputStream
import java.net.URLEncoder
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
import kotlinx.coroutines.channels.BufferOverflow
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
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
  val youtubeVideoId: String? = null,
  val detectedDownloadUrl: String? = null,
  val detectedDownloadFileName: String? = null,
  val detectedDownloadMimeType: String? = null,
  val detectedDownloadContentLength: Long = 0L,
  val detectedDownloadHeaders: Map<String, String> = emptyMap(),
)

data class BrowserTabsUiState(
  val initialized: Boolean = false,
  val tabs: List<BrowserTabState> = emptyList(),
  val activeTabId: String? = null,
) {
  val activeTab: BrowserTabState?
    get() = tabs.firstOrNull { it.id == activeTabId } ?: tabs.firstOrNull()
}

data class YouTubePlayerCapture(
  val videoId: String,
  val webpageUrl: String,
  val playerResponseJson: String,
  val ingestedPreview: MediaFetchResultDto? = null,
)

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
 * Thin [WebView] subclass tracking exact top-of-page scroll state for zero-false-positive
 * pull-to-refresh gestures, including pages with inner scrollable feed containers.
 */
class OneForAllWebView(context: Context) : WebView(context) {
  @Volatile var pageScrollTopZero: Boolean = true
  @Volatile private var touchStartedAtTop: Boolean = false

  fun canStartPullRefreshNow(): Boolean =
    scrollY == 0 && !canScrollVertically(-1) && pageScrollTopZero

  fun beginTouchGesture(atTop: Boolean) {
    touchStartedAtTop = atTop && canStartPullRefreshNow()
  }

  fun cancelPullRefreshGesture() {
    touchStartedAtTop = false
  }

  fun resetScrollTopState() {
    pageScrollTopZero = true
    touchStartedAtTop = false
  }

  fun isReadyForPullRefresh(): Boolean =
    touchStartedAtTop && scrollY == 0 && !canScrollVertically(-1) && pageScrollTopZero

  override fun dispatchTouchEvent(ev: MotionEvent): Boolean {
    when (ev.actionMasked) {
      MotionEvent.ACTION_MOVE -> {
        if (scrollY > 0 || canScrollVertically(-1) || !pageScrollTopZero) {
          touchStartedAtTop = false
        }
      }
      MotionEvent.ACTION_UP,
      MotionEvent.ACTION_CANCEL -> {
        touchStartedAtTop = false
      }
    }
    return super.dispatchTouchEvent(ev)
  }
}

/**
 * Lightweight lazy-initialized multi-tab Blink + V8 WebView manager.
 *
 * Cold-start & performance invariants:
 * - ZERO `WebView`, `CookieManager`, or `ProxyController` calls happen during construction;
 *   browser internals initialize strictly on the first call to [ensureInitialized].
 * - Zero XHR/fetch monkey-patching, zero Play-Integrity interception, and zero InnerTube JS
 *   hooks: YouTube loads and plays at 100% native WebView speed while a minimal SPA URL observer
 *   (`onPageFinished` + `doUpdateVisitedHistory` + `history.pushState`/`yt-navigate-finish`)
 *   emits [currentYouTubeUrl] and [currentYouTubeVideoId] cleanly to [OneForAllViewModel].
 * - Brave `adblock-rust` network request blocking & cosmetic rules run natively in Rust.
 * - Blocks unprompted JS popup windows so ad-heavy pages never leak WebViews or GPU Surfaces.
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

  private val _currentYouTubeUrl = MutableStateFlow<String?>(null)
  val currentYouTubeUrl: StateFlow<String?> = _currentYouTubeUrl.asStateFlow()

  private val _currentYouTubeVideoId = MutableStateFlow<String?>(null)
  val currentYouTubeVideoId: StateFlow<String?> = _currentYouTubeVideoId.asStateFlow()

  private val _youtubePlayerCaptures =
    MutableSharedFlow<YouTubePlayerCapture>(
      replay = 1,
      extraBufferCapacity = 8,
      onBufferOverflow = BufferOverflow.DROP_OLDEST,
    )
  val youtubePlayerCaptures: SharedFlow<YouTubePlayerCapture> = _youtubePlayerCaptures.asSharedFlow()

  private val webViews = LinkedHashMap<String, OneForAllWebView>()
  private val sniffedEntriesByTab =
    LinkedHashMap<String, ConcurrentHashMap<String, SniffedMediaInputDto>>()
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

  fun getActiveWebView(): OneForAllWebView? {
    val activeId = _state.value.activeTab?.id ?: return null
    return webViews[activeId]
  }

  fun getSniffedEntries(tabId: String): List<SniffedMediaInputDto> =
    sniffedEntriesByTab[tabId]?.values?.toList().orEmpty()

  fun resolveUserAgentForUrl(url: String): String =
    resolveCleanChromeUserAgent(url, currentSettings)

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
    val cleanInitialUrl = initialUrl?.trim()?.takeIf { it.isNotEmpty() }
    val isHome = cleanInitialUrl == null
    lastPageUrlByTab[tabId] = cleanInitialUrl.orEmpty()

    val ytVid = cleanInitialUrl?.let(::extractYouTubeVideoId)
    val newTab =
      BrowserTabState(
        id = tabId,
        title = cleanInitialUrl ?: "New Tab",
        url = cleanInitialUrl.orEmpty(),
        isHomePage = isHome,
        youtubeVideoId = ytVid,
      )

    val updatedTabs = _state.value.tabs + newTab
    _state.value =
      _state.value.copy(
        initialized = true,
        tabs = updatedTabs,
        activeTabId =
          if (select || _state.value.activeTabId == null) tabId else _state.value.activeTabId,
      )
    syncActiveYouTubeFlows()

    if (cleanInitialUrl != null) {
      loadUrlInTab(tabId, cleanInitialUrl)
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
      webViews[prevId]?.let { prev ->
        runCatching {
          prev.visibility = View.INVISIBLE
          prev.onPause()
        }
      }
    }
    _state.value = _state.value.copy(activeTabId = tabId)
    syncActiveYouTubeFlows()
    if (!isPausedState) {
      val nextIsHome = _state.value.activeTab?.isHomePage == true
      webViews[tabId]?.let { wv ->
        runCatching {
          wv.visibility = if (nextIsHome) View.INVISIBLE else View.VISIBLE
          if (nextIsHome) {
            wv.onPause()
          } else {
            wv.onResume()
            wv.resumeTimers()
          }
        }
      }
    }
  }

  fun closeTab(context: Context, tabId: String) {
    val currentTabs = _state.value.tabs
    val idx = currentTabs.indexOfFirst { it.id == tabId }
    if (idx < 0) return

    webViews.remove(tabId)?.let { destroyWebViewSafely(it) }
    sniffedEntriesByTab.remove(tabId)
    lastPageUrlByTab.remove(tabId)

    val remaining = currentTabs.filterNot { it.id == tabId }
    if (remaining.isEmpty()) {
      _state.value = _state.value.copy(tabs = emptyList(), activeTabId = null)
      syncActiveYouTubeFlows()
      createNewTab(context = context, initialUrl = null, select = true)
    } else {
      val nextActive =
        if (_state.value.activeTabId == tabId) {
          remaining[(idx - 1).coerceAtLeast(0)].id
        } else {
          _state.value.activeTabId
        }
      _state.value = _state.value.copy(tabs = remaining, activeTabId = nextActive)
      syncActiveYouTubeFlows()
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
    val changedLogical = !isSameLogicalPage(lastPageUrlByTab[tabId].orEmpty(), url)
    if (changedLogical) {
      sniffedEntriesByTab[tabId]?.clear()
      wv.resetScrollTopState()
    }
    lastPageUrlByTab[tabId] = url
    wv.settings.userAgentString = resolveCleanChromeUserAgent(url, currentSettings)
    val retainedCount = sniffedEntriesByTab[tabId]?.size ?: 0
    val ytVid = extractYouTubeVideoId(url)
    updateTab(tabId) {
      it.copy(
        url = url,
        isHomePage = false,
        isLoading = true,
        progress = 10,
        blockedCount = 0,
        sniffedMediaCount = retainedCount,
        sniffedRevision = if (retainedCount == 0) 0 else it.sniffedRevision,
        youtubeVideoId = ytVid,
        detectedDownloadUrl = if (changedLogical) null else it.detectedDownloadUrl,
        detectedDownloadFileName = if (changedLogical) null else it.detectedDownloadFileName,
        detectedDownloadMimeType = if (changedLogical) null else it.detectedDownloadMimeType,
        detectedDownloadContentLength = if (changedLogical) 0L else it.detectedDownloadContentLength,
        detectedDownloadHeaders = if (changedLogical) emptyMap() else it.detectedDownloadHeaders,
      )
    }
    wv.loadUrl(url)
  }

  fun goHome() {
    val activeId = _state.value.activeTab?.id ?: return
    val wv = webViews[activeId]
    wv?.stopLoading()
    wv?.resetScrollTopState()
    sniffedEntriesByTab[activeId]?.clear()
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
        youtubeVideoId = null,
        detectedDownloadUrl = null,
        detectedDownloadFileName = null,
        detectedDownloadMimeType = null,
        detectedDownloadContentLength = 0L,
        detectedDownloadHeaders = emptyMap(),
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
        wv.visibility = View.INVISIBLE
        wv.onPause()
      }
    }
  }

  /**
   * Pauses all WebViews when navigating out of the browser screen back to Downloads/Settings.
   * Marks WebViews `INVISIBLE` and defers `webView.pauseTimers()` past the transition frame so
   * Chromium Viz stops flushing mailboxes and UI animations stay at 120 FPS.
   */
  fun pauseAll() {
    if (!_state.value.initialized) return
    cancelPendingTimerPause()
    if (!isPausedState) {
      isPausedState = true
      webViews.values.forEach { wv ->
        runCatching {
          wv.evaluateJavascript(PAUSE_MEDIA_JS, null)
          wv.visibility = View.INVISIBLE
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

  fun pauseActiveForHome() {
    val activeId = _state.value.activeTab?.id ?: return
    webViews[activeId]?.let { wv ->
      runCatching {
        wv.evaluateJavascript(PAUSE_MEDIA_JS, null)
        wv.visibility = View.INVISIBLE
        wv.onPause()
      }
    }
  }

  fun resumeActive() {
    if (!_state.value.initialized) return
    cancelPendingTimerPause()
    isPausedState = false
    val activeTab = _state.value.activeTab ?: return
    if (activeTab.isHomePage) {
      pauseActiveForHome()
      return
    }
    webViews[activeTab.id]?.let { wv ->
      runCatching {
        wv.visibility = View.VISIBLE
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
      lastPageUrlByTab.clear()
      _state.value = BrowserTabsUiState()
      _currentYouTubeUrl.value = null
      _currentYouTubeVideoId.value = null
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

  private fun cancelPendingTimerPause() {
    pendingPauseTimersRunnable?.let { mainHandler.removeCallbacks(it) }
    pendingPauseTimersRunnable = null
  }

  /**
   * Applies or clears the WebView [ProxyController] override using synchronized state tracking
   * so back-to-back calls never emit redundant IPCs.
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
  private fun createConfiguredWebView(context: Context, tabId: String): OneForAllWebView {
    val webView = OneForAllWebView(context)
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
    webView.addJavascriptInterface(OneForAllYtHook(tabId), YT_HOOK_BRIDGE_NAME)

    webView.setOnScrollChangeListener { _, _, scrollY, _, _ ->
      val atTop = scrollY <= 0 && !webView.canScrollVertically(-1) && webView.pageScrollTopZero
      if (!atTop) {
        webView.cancelPullRefreshGesture()
      }
      val cur = _state.value.tabs.firstOrNull { it.id == tabId }
      if (cur != null && cur.isAtTop != atTop) {
        updateTab(tabId) { it.copy(isAtTop = atTop) }
      }
    }

    webView.setOnLongClickListener { view ->
      val hit = (view as? WebView)?.hitTestResult
      val extra = hit?.extra?.trim().orEmpty()
      val hitType = hit?.type ?: WebView.HitTestResult.UNKNOWN_TYPE
      val isMediaHit =
        hitType == WebView.HitTestResult.IMAGE_TYPE ||
          hitType == WebView.HitTestResult.SRC_IMAGE_ANCHOR_TYPE ||
          (hitType == WebView.HitTestResult.SRC_ANCHOR_TYPE &&
            (isSniffableGenericMediaUrl(extra) || isLikelyDirectFileLink(extra)))
      if (isMediaHit && (extra.startsWith("http://", true) || extra.startsWith("https://", true))) {
        val referer = lastPageUrlByTab[tabId]?.takeIf { it.isNotBlank() }
        val ua = (view as? WebView)?.settings?.userAgentString
        ioScope.launch {
          val cookie = runCatching { CookieManager.getInstance().getCookie(extra) }.getOrNull()
          val headers = buildMap {
            if (!cookie.isNullOrBlank()) put("Cookie", cookie)
            if (!ua.isNullOrBlank()) put("User-Agent", ua)
            if (referer != null) put("Referer", referer)
          }
          mainHandler.post {
            updateTab(tabId) {
              it.copy(
                detectedDownloadUrl = extra,
                detectedDownloadFileName = null,
                detectedDownloadMimeType = null,
                detectedDownloadContentLength = 0L,
                detectedDownloadHeaders = headers,
              )
            }
          }
        }
      }
      false
    }

    webView.setDownloadListener { url, userAgent, contentDisposition, mimetype, contentLength ->
      val lower = url.lowercase(Locale.US)
      val safeLength = contentLength.coerceAtLeast(0L)
      if (lower.startsWith("blob:") || lower.startsWith("data:")) {
        val suggested = sanitizeFileName(URLUtil.guessFileName(url, contentDisposition, mimetype))
        triggerJsBlobCapture(webView, url, suggested, mimetype.orEmpty())
      } else {
        val suggested = URLUtil.guessFileName(url, contentDisposition, mimetype)
        val referer = lastPageUrlByTab[tabId]?.takeIf { it.isNotBlank() }
        ioScope.launch {
          val cookie = runCatching { CookieManager.getInstance().getCookie(url) }.getOrNull()
          val headers = buildMap {
            if (!cookie.isNullOrBlank()) put("Cookie", cookie)
            if (!userAgent.isNullOrBlank()) put("User-Agent", userAgent)
            if (referer != null) put("Referer", referer)
          }
          mainHandler.post {
            updateTab(tabId) {
              it.copy(
                detectedDownloadUrl = url,
                detectedDownloadFileName = suggested,
                detectedDownloadMimeType = mimetype?.trim()?.takeIf { m -> m.isNotEmpty() },
                detectedDownloadContentLength = safeLength,
                detectedDownloadHeaders = headers,
              )
            }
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

          view.settings.userAgentString = resolveCleanChromeUserAgent(targetUrl, currentSettings)
          lastPageUrlByTab[tabId] = targetUrl
          val ytVid = extractYouTubeVideoId(targetUrl)
          updateTab(tabId) {
            it.copy(
              url = targetUrl,
              isHomePage = false,
              canGoBack = view.canGoBack(),
              canGoForward = view.canGoForward(),
              youtubeVideoId = ytVid,
            )
          }
          return false
        }

        override fun onPageStarted(view: WebView, url: String?, favicon: Bitmap?) {
          val safeUrl = url.orEmpty()
          val prevUrl = lastPageUrlByTab[tabId].orEmpty()
          val changedLogicalPage = safeUrl.isNotEmpty() && !isSameLogicalPage(prevUrl, safeUrl)
          if (changedLogicalPage) {
            sniffedEntriesByTab[tabId]?.clear()
            (view as? OneForAllWebView)?.resetScrollTopState()
          }
          lastPageUrlByTab[tabId] = safeUrl
          val retainedCount = sniffedEntriesByTab[tabId]?.size ?: 0
          val ytVid = extractYouTubeVideoId(safeUrl)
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
              youtubeVideoId = ytVid,
              detectedDownloadUrl = if (changedLogicalPage) null else it.detectedDownloadUrl,
              detectedDownloadFileName = if (changedLogicalPage) null else it.detectedDownloadFileName,
              detectedDownloadMimeType = if (changedLogicalPage) null else it.detectedDownloadMimeType,
              detectedDownloadContentLength = if (changedLogicalPage) 0L else it.detectedDownloadContentLength,
              detectedDownloadHeaders = if (changedLogicalPage) emptyMap() else it.detectedDownloadHeaders,
            )
          }
          if (isYouTubeUrl(safeUrl)) {
            injectYouTubePlayerHook(view)
          }
        }

        override fun doUpdateVisitedHistory(view: WebView, url: String?, isReload: Boolean) {
          val safeUrl = url.orEmpty()
          if (safeUrl.startsWith("http://") || safeUrl.startsWith("https://")) {
            val prevUrl = lastPageUrlByTab[tabId].orEmpty()
            val changedLogicalPage = !isSameLogicalPage(prevUrl, safeUrl)
            if (changedLogicalPage) {
              sniffedEntriesByTab[tabId]?.clear()
            }
            lastPageUrlByTab[tabId] = safeUrl
            val retainedCount = sniffedEntriesByTab[tabId]?.size ?: 0
            val ytVid = extractYouTubeVideoId(safeUrl)
            updateTab(tabId) {
              it.copy(
                url = safeUrl,
                isHomePage = false,
                canGoBack = view.canGoBack(),
                canGoForward = view.canGoForward(),
                sniffedMediaCount = retainedCount,
                sniffedRevision = if (changedLogicalPage) 0 else it.sniffedRevision,
                youtubeVideoId = ytVid,
                detectedDownloadUrl = if (changedLogicalPage) null else it.detectedDownloadUrl,
                detectedDownloadFileName = if (changedLogicalPage) null else it.detectedDownloadFileName,
                detectedDownloadMimeType = if (changedLogicalPage) null else it.detectedDownloadMimeType,
                detectedDownloadContentLength = if (changedLogicalPage) 0L else it.detectedDownloadContentLength,
                detectedDownloadHeaders = if (changedLogicalPage) emptyMap() else it.detectedDownloadHeaders,
              )
            }
            injectLightweightUrlObserver(view)
            if (isYouTubeUrl(safeUrl)) {
              injectYouTubePlayerHook(view)
            }
          }
        }

        override fun onPageCommitVisible(view: WebView, url: String?) {
          injectLightweightUrlObserver(view)
          if (!url.isNullOrBlank()) {
            if (isYouTubeUrl(url)) {
              injectYouTubePlayerHook(view)
            }
            injectAdblockCosmeticsAsync(view, url)
          }
        }

        override fun onPageFinished(view: WebView, url: String?) {
          val safeUrl = url.orEmpty()
          if (safeUrl.startsWith("http://") || safeUrl.startsWith("https://")) {
            lastPageUrlByTab[tabId] = safeUrl
          }
          injectLightweightUrlObserver(view)
          if (safeUrl.isNotBlank()) {
            injectAdblockCosmeticsAsync(view, safeUrl)
          }
          val effectiveUrl = if (safeUrl.isNotBlank()) safeUrl else lastPageUrlByTab[tabId].orEmpty()
          if (isYouTubeUrl(effectiveUrl)) {
            injectYouTubePlayerHook(view)
          }
          val ytVid = extractYouTubeVideoId(effectiveUrl)
          updateTab(tabId) {
            it.copy(
              url = effectiveUrl.ifBlank { it.url },
              title = view.title?.takeIf { t -> t.isNotBlank() } ?: it.title,
              isLoading = false,
              progress = 100,
              canGoBack = view.canGoBack(),
              canGoForward = view.canGoForward(),
              isAtTop = view.scrollY <= 0,
              youtubeVideoId = ytVid,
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

          // Sniff generic downloadable media streams (HLS/DASH/MP4/WebM) on non-YouTube pages
          if (!isYouTubeUrl(pageUrl) && isSniffableGenericMediaUrl(reqUrl)) {
            recordSniffedGenericMedia(
              tabId = tabId,
              reqUrl = reqUrl,
              reqHeaders = request.requestHeaders ?: emptyMap(),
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

  private fun injectLightweightUrlObserver(webView: WebView) {
    runCatching {
      webView.evaluateJavascript(SPA_URL_OBSERVER_JS, null)
      webView.evaluateJavascript(SCROLL_TOP_OBSERVER_JS, null)
    }
  }

  private fun injectYouTubePlayerHook(webView: WebView) {
    runCatching { webView.evaluateJavascript(YOUTUBE_PLAYER_HOOK_JS, null) }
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

  private fun recordSniffedGenericMedia(
    tabId: String,
    reqUrl: String,
    reqHeaders: Map<String, String>,
  ) {
    val map = sniffedEntriesByTab[tabId] ?: return
    val dedupKey = reqUrl.substringBefore('#')
    if (map.size >= MAX_SNIFFED_ENTRIES_PER_TAB && !map.containsKey(dedupKey)) return
    val pageUrl = lastPageUrlByTab[tabId].orEmpty()
    val referer =
      reqHeaders.entries.firstOrNull { it.key.equals("Referer", true) }?.value
        ?.takeIf { it.isNotBlank() } ?: pageUrl.takeIf { it.isNotBlank() }
    val origin =
      reqHeaders.entries.firstOrNull { it.key.equals("Origin", true) }?.value
        ?.takeIf { it.isNotBlank() } ?: extractOrigin(referer)
    val userAgent =
      reqHeaders.entries.firstOrNull { it.key.equals("User-Agent", true) }?.value
        ?.takeIf { it.isNotBlank() } ?: resolveCleanChromeUserAgent(reqUrl, currentSettings)
    val cookie =
      reqHeaders.entries.firstOrNull { it.key.equals("Cookie", true) }?.value
        ?.takeIf { it.isNotBlank() }
        ?: runCatching { CookieManager.getInstance().getCookie(reqUrl) }.getOrNull()
          ?.takeIf { it.isNotBlank() }

    val entry =
      SniffedMediaInputDto(
        url = reqUrl,
        referer = referer,
        origin = origin,
        cookie = cookie,
        userAgent = userAgent,
      )
    val prev = map.put(dedupKey, entry)
    if (prev == null) {
      val count = map.size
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
      val sameLogical = isSameLogicalPage(prevUrl, trimmed)
      lastPageUrlByTab[tabId] = trimmed
      if (!sameLogical) {
        sniffedEntriesByTab[tabId]?.clear()
      }
      val retainedCount = sniffedEntriesByTab[tabId]?.size ?: 0
      val ytVid = extractYouTubeVideoId(trimmed)
      mainHandler.post {
        val wv = webViews[tabId]
        updateTab(tabId) {
          it.copy(
            url = trimmed,
            isHomePage = false,
            canGoBack = wv?.canGoBack() ?: it.canGoBack,
            canGoForward = wv?.canGoForward() ?: it.canGoForward,
            sniffedMediaCount = retainedCount,
            sniffedRevision = if (!sameLogical || retainedCount == 0) 0 else it.sniffedRevision,
            youtubeVideoId = ytVid,
            detectedDownloadUrl = if (!sameLogical) null else it.detectedDownloadUrl,
            detectedDownloadFileName = if (!sameLogical) null else it.detectedDownloadFileName,
            detectedDownloadMimeType = if (!sameLogical) null else it.detectedDownloadMimeType,
            detectedDownloadContentLength = if (!sameLogical) 0L else it.detectedDownloadContentLength,
            detectedDownloadHeaders = if (!sameLogical) emptyMap() else it.detectedDownloadHeaders,
          )
        }
        if (wv != null && isYouTubeUrl(trimmed)) {
          injectYouTubePlayerHook(wv)
        }
      }
    }

    @JavascriptInterface
    fun setPageScrollTopZero(isAtTop: Boolean) {
      val wv = webViews[tabId] ?: return
      wv.pageScrollTopZero = isAtTop
      if (!isAtTop) {
        wv.cancelPullRefreshGesture()
      }
      val cur = _state.value.tabs.firstOrNull { it.id == tabId }
      if (cur != null && cur.isAtTop != isAtTop) {
        mainHandler.post {
          updateTab(tabId) { it.copy(isAtTop = isAtTop && (wv.scrollY <= 0)) }
        }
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

  /**
   * Dedicated surgical `@JavascriptInterface` registered as `"OneForAllYtHook"` for instant (< 0.3s)
   * YouTube `playerResponse` capture strictly on active watch/shorts/live pages.
   * Hover/inline previews on `/results`, `/feed`, or home feed are ignored.
   */
  private inner class OneForAllYtHook(private val tabId: String) {
    @Keep
    @JavascriptInterface
    fun onPlayerResponse(
      videoId: String?,
      webpageUrl: String?,
      playerResponseJson: String?,
    ) {
      val cleanJson = playerResponseJson?.trim().orEmpty()
      if (cleanJson.isEmpty() || cleanJson.length > MAX_PLAYER_RESPONSE_CHARS) return
      val activeTabUrl = lastPageUrlByTab[tabId].orEmpty()
      if (!isWatchOrShortsVideoUrl(activeTabUrl)) return
      val activeVid = extractYouTubeVideoId(activeTabUrl) ?: return

      val cleanPageUrl =
        webpageUrl?.trim()?.takeIf { it.startsWith("http://") || it.startsWith("https://") }
      if (cleanPageUrl != null && !isWatchOrShortsVideoUrl(cleanPageUrl)) return

      val cleanVid =
        videoId?.trim()?.takeIf { it.length in 6..20 }
          ?: cleanPageUrl?.let(::extractYouTubeVideoId)?.takeIf { it.length in 6..20 }
          ?: return
      // Strict watch-only guard: discard any hover/feed preview whose videoId differs from the active URL.
      if (cleanVid != activeVid) return

      val canonicalUrl = cleanPageUrl ?: "https://www.youtube.com/watch?v=$cleanVid"

      ioScope.launch {
        val preview =
          if (NativeRustBridge.isLoaded) {
            NativeRustBridge.safeIngestBrowserYouTubePlayerJson(
              videoId = cleanVid,
              webpageUrl = canonicalUrl,
              playerResponseJson = cleanJson,
            )
          } else {
            null
          }
        _youtubePlayerCaptures.tryEmit(
          YouTubePlayerCapture(
            videoId = cleanVid,
            webpageUrl = canonicalUrl,
            playerResponseJson = cleanJson,
            ingestedPreview = preview,
          )
        )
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
      if (cur.activeTabId == tabId) {
        syncActiveYouTubeFlows()
      }
    }
  }

  private fun syncActiveYouTubeFlows() {
    val active = _state.value.activeTab
    val url = active?.takeIf { !it.isHomePage }?.url.orEmpty()
    val vid = extractYouTubeVideoId(url)
    if (vid != null) {
      val canonical = "https://www.youtube.com/watch?v=$vid"
      if (_currentYouTubeVideoId.value != vid) {
        _currentYouTubeVideoId.value = vid
      }
      if (_currentYouTubeUrl.value != canonical) {
        _currentYouTubeUrl.value = canonical
      }
    } else {
      if (_currentYouTubeVideoId.value != null) {
        _currentYouTubeVideoId.value = null
      }
      if (_currentYouTubeUrl.value != null) {
        _currentYouTubeUrl.value = null
      }
    }
  }

  private fun destroyWebViewSafely(webView: WebView) {
    try {
      runCatching { webView.visibility = View.INVISIBLE }
      runCatching { webView.stopLoading() }
      runCatching { webView.onPause() }
      runCatching { webView.webChromeClient = null }
      runCatching { webView.webViewClient = WebViewClient() }
      runCatching { webView.setDownloadListener(null) }
      runCatching { webView.setOnScrollChangeListener(null) }
      runCatching { webView.removeJavascriptInterface(JS_BRIDGE_NAME) }
      runCatching { webView.removeJavascriptInterface(YT_HOOK_BRIDGE_NAME) }
      runCatching { webView.clearHistory() }
      runCatching { (webView.parent as? ViewGroup)?.removeView(webView) }
      runCatching { webView.removeAllViews() }
    } finally {
      runCatching { webView.destroy() }
    }
  }

  companion object {
    private const val TAG = "BrowserTabManager"
    internal const val JS_BRIDGE_NAME = "OneForAllBridge"
    internal const val YT_HOOK_BRIDGE_NAME = "OneForAllYtHook"
    private const val MAX_URL_CHARS = 4096
    private const val MAX_PLAYER_RESPONSE_CHARS = 4_000_000
    private const val MAX_BLOB_BASE64_CHARS = 80 * 1024 * 1024 // ~60 MB decoded safeguard
    private const val MAX_SNIFFED_ENTRIES_PER_TAB = 64
    private const val DEFERRED_PAUSE_TIMERS_MS = 250L
    private const val COOKIE_FLUSH_DEBOUNCE_MS = 1000L

    private const val PAUSE_MEDIA_JS =
      "(function(){try{document.querySelectorAll('video,audio').forEach(function(e){try{e.pause();}catch(_){}});}catch(_){}})();"

    /**
     * Ultra-lightweight SPA URL observer injected across pages for address-bar sync without touching
     * `fetch` or `XMLHttpRequest` on non-YouTube websites.
     */
    private const val SPA_URL_OBSERVER_JS =
      """
      (function(){
        if (window.__ofaUrlHooked) {
          try {
            if (window.OneForAllBridge && location && location.href) {
              window.OneForAllBridge.onUrlChanged(location.href);
            }
          } catch (_e) {}
          return;
        }
        window.__ofaUrlHooked = true;
        var lastHref = '';
        function notify(){
          try {
            var h = location && location.href ? location.href : '';
            if (h && h !== lastHref) {
              lastHref = h;
              if (window.OneForAllBridge) window.OneForAllBridge.onUrlChanged(h);
              if (typeof window.__ofaScheduleYtInspect === 'function') {
                window.__ofaScheduleYtInspect();
              }
            }
          } catch (_e) {}
        }
        try {
          var origPush = history.pushState;
          if (typeof origPush === 'function') {
            history.pushState = function(){
              var r = origPush.apply(this, arguments);
              notify();
              return r;
            };
          }
          var origReplace = history.replaceState;
          if (typeof origReplace === 'function') {
            history.replaceState = function(){
              var r = origReplace.apply(this, arguments);
              notify();
              return r;
            };
          }
        } catch (_h) {}
        window.addEventListener('popstate', notify, true);
        window.addEventListener('hashchange', notify, true);
        window.addEventListener('yt-navigate-finish', notify, true);
        document.addEventListener('yt-navigate-finish', notify, true);
        notify();
      })();
      """

    /**
     * Passive scroll-top observer tracking both window scroll and inner scrollable containers
     * (e.g. YouTube/Reddit/SPA feeds) so pull-to-refresh only arms at the very top of the page.
     */
    private const val SCROLL_TOP_OBSERVER_JS =
      """
      (function(){
        if (window.__ofaScrollHooked) return;
        window.__ofaScrollHooked = true;
        var lastAtTop = null;
        var activeScrollContainer = null;
        var rafPending = false;
        function findScrollContainer(target){
          try {
            var el = target && target.nodeType === 1 ? target : null;
            while (el && el !== document.body && el !== document.documentElement) {
              if (el.scrollHeight > el.clientHeight + 4) {
                var st = window.getComputedStyle(el);
                var oy = st ? st.overflowY : '';
                if (oy === 'auto' || oy === 'scroll' || oy === 'overlay') {
                  return el;
                }
              }
              el = el.parentElement;
            }
          } catch (_e) {}
          return null;
        }
        function reportTop(){
          rafPending = false;
          try {
            if (!window.OneForAllBridge || typeof window.OneForAllBridge.setPageScrollTopZero !== 'function') return;
            var docTop = document.scrollingElement ? (document.scrollingElement.scrollTop || 0) : 0;
            var winTop = window.scrollY || window.pageYOffset || 0;
            var innerTop = activeScrollContainer ? (activeScrollContainer.scrollTop || 0) : 0;
            var atTop = winTop <= 1 && docTop <= 1 && innerTop <= 1;
            if (atTop !== lastAtTop) {
              lastAtTop = atTop;
              window.OneForAllBridge.setPageScrollTopZero(atTop);
            }
          } catch (_e) {}
        }
        function scheduleReport(){
          if (rafPending) return;
          rafPending = true;
          if (typeof requestAnimationFrame === 'function') {
            requestAnimationFrame(reportTop);
          } else {
            reportTop();
          }
        }
        window.addEventListener('touchstart', function(ev){
          activeScrollContainer = findScrollContainer(ev && ev.target);
          lastAtTop = null;
          reportTop();
        }, { passive: true, capture: true });
        window.addEventListener('scroll', scheduleReport, { passive: true, capture: true });
        document.addEventListener('scroll', scheduleReport, { passive: true, capture: true });
        reportTop();
      })();
      """

    /**
     * Idempotent YouTube-only hook injected on `youtube.com` / `m.youtube.com`:
     * 1) Clones `/youtubei/v1/player` `fetch` and `XMLHttpRequest` responses asynchronously.
     * 2) Inspects `window.ytInitialPlayerResponse` and `#movie_player.getPlayerResponse()`.
     * Strictly watch/shorts/live only: hover/inline previews on `/results`, `/feed`, or home are
     * dropped completely before crossing JNI.
     */
    private const val YOUTUBE_PLAYER_HOOK_JS =
      """
      (function(){
        try {
          var host = (location && location.hostname ? location.hostname : '').toLowerCase();
          if (!/(?:^|\.)(youtube\.com|youtu\.be)$/.test(host)) return;
        } catch (_hostErr) { return; }
        if (!window.__ofaSentYtVids) {
          window.__ofaSentYtVids = Object.create(null);
        }
        function extractWatchVid(href){
          try {
            var u = new URL(href);
            var h = (u.hostname || '').toLowerCase();
            var p = (u.pathname || '').split('/').filter(Boolean);
            if (h === 'youtu.be' || h === 'www.youtu.be') {
              return p.length > 0 ? p[0] : '';
            }
            if (p.length > 0 && p[0] === 'watch') {
              var v = u.searchParams.get('v');
              return v ? v : '';
            }
            if (p.length >= 2 && (p[0] === 'shorts' || p[0] === 'live')) {
              return p[1];
            }
          } catch (_e) {}
          return '';
        }
        function emitPlayerObj(rawObj){
          try {
            if (!window.OneForAllYtHook || typeof window.OneForAllYtHook.onPlayerResponse !== 'function') return false;
            var href = location && location.href ? location.href : '';
            var pageVid = extractWatchVid(href);
            // Strict watch-only gate: never forward responses from /results, /feed, or home page.
            if (!pageVid) return false;
            var pr = (rawObj && rawObj.playerResponse) ? rawObj.playerResponse : rawObj;
            if (!pr || !pr.streamingData) return false;
            var hasAdaptive = Array.isArray(pr.streamingData.adaptiveFormats) && pr.streamingData.adaptiveFormats.length > 0;
            var hasProg = Array.isArray(pr.streamingData.formats) && pr.streamingData.formats.length > 0;
            if (!hasAdaptive && !hasProg) return false;
            var prVid = (pr.videoDetails && pr.videoDetails.videoId) ? String(pr.videoDetails.videoId) : '';
            if (!prVid || prVid !== pageVid) return false;
            if (window.__ofaSentYtVids[prVid]) return true;
            var compact = JSON.stringify({
              videoDetails: pr.videoDetails || { videoId: prVid },
              streamingData: pr.streamingData
            });
            window.__ofaSentYtVids[prVid] = true;
            window.OneForAllYtHook.onPlayerResponse(prVid, href, compact);
            return true;
          } catch (_e) { return false; }
        }
        function emitFromText(txt){
          try {
            if (!extractWatchVid(location && location.href ? location.href : '')) return;
            if (!txt || typeof txt !== 'string' || txt.indexOf('streamingData') === -1) return;
            var parsed = JSON.parse(txt);
            emitPlayerObj(parsed);
          } catch (_e) {}
        }
        function inspectGlobals(){
          try {
            if (!extractWatchVid(location && location.href ? location.href : '')) return false;
            var mp = document.querySelector('#movie_player');
            if (mp && typeof mp.getPlayerResponse === 'function') {
              try {
                if (emitPlayerObj(mp.getPlayerResponse())) return true;
              } catch (_mp) {}
            }
            if (window.ytInitialPlayerResponse && emitPlayerObj(window.ytInitialPlayerResponse)) {
              return true;
            }
            if (window.ytplayer && window.ytplayer.config && window.ytplayer.config.args) {
              var raw = window.ytplayer.config.args.raw_player_response || window.ytplayer.config.args.player_response;
              if (typeof raw === 'string') {
                try { if (emitPlayerObj(JSON.parse(raw))) return true; } catch (_p) {}
              } else if (raw && typeof raw === 'object') {
                if (emitPlayerObj(raw)) return true;
              }
            }
          } catch (_e) {}
          return false;
        }
        function scheduleYtInspect(){
          if (!extractWatchVid(location && location.href ? location.href : '')) return;
          if (inspectGlobals()) return;
          setTimeout(inspectGlobals, 120);
          setTimeout(inspectGlobals, 350);
          setTimeout(inspectGlobals, 800);
        }
        window.__ofaScheduleYtInspect = scheduleYtInspect;
        if (!window.__ofaYtHooked) {
          window.__ofaYtHooked = true;
          try {
            var origFetch = window.fetch;
            if (typeof origFetch === 'function') {
              window.fetch = function(input){
                var reqUrl = '';
                try {
                  reqUrl = (typeof input === 'string') ? input : (input && input.url ? String(input.url) : '');
                } catch (_u) {}
                var promise = origFetch.apply(this, arguments);
                if (
                  reqUrl.indexOf('/youtubei/v1/player') !== -1 &&
                  extractWatchVid(location && location.href ? location.href : '') &&
                  promise && typeof promise.then === 'function'
                ) {
                  promise.then(function(resp){
                    try {
                      if (resp && resp.ok && typeof resp.clone === 'function') {
                        resp.clone().text().then(emitFromText).catch(function(){});
                      }
                    } catch (_c) {}
                  }).catch(function(){});
                }
                return promise;
              };
            }
          } catch (_f) {}
          try {
            var origOpen = XMLHttpRequest.prototype.open;
            var origSend = XMLHttpRequest.prototype.send;
            if (typeof origOpen === 'function' && typeof origSend === 'function') {
              XMLHttpRequest.prototype.open = function(method, url){
                try { this.__ofaYtUrl = url ? String(url) : ''; } catch (_o) {}
                return origOpen.apply(this, arguments);
              };
              XMLHttpRequest.prototype.send = function(){
                try {
                  if (
                    this.__ofaYtUrl &&
                    this.__ofaYtUrl.indexOf('/youtubei/v1/player') !== -1 &&
                    !this.__ofaYtXhrBound
                  ) {
                    this.__ofaYtXhrBound = true;
                    this.addEventListener('load', function(){
                      try {
                        if (!extractWatchVid(location && location.href ? location.href : '')) return;
                        if (this.status >= 200 && this.status < 300) {
                          if ((!this.responseType || this.responseType === 'text') && typeof this.responseText === 'string') {
                            emitFromText(this.responseText);
                          } else if (this.responseType === 'json' && this.response && typeof this.response === 'object') {
                            emitPlayerObj(this.response);
                          }
                        }
                      } catch (_xl) {}
                    }, false);
                  }
                } catch (_xs) {}
                return origSend.apply(this, arguments);
              };
            }
          } catch (_x) {}
          window.addEventListener('yt-navigate-finish', scheduleYtInspect, true);
          document.addEventListener('yt-navigate-finish', scheduleYtInspect, true);
          window.addEventListener('popstate', scheduleYtInspect, true);
        }
        scheduleYtInspect();
      })();
      """

    private val BLOCKED_RESPONSE_HEADERS = mapOf("Cache-Control" to "no-store")
    private val EMPTY_BYTES = ByteArray(0)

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
      if (
        lower.startsWith("http://") ||
          lower.startsWith("https://") ||
          lower.startsWith("about:") ||
          lower.startsWith("file:") ||
          lower.startsWith("data:") ||
          lower.startsWith("magnet:?") ||
          lower.startsWith("ed2k://")
      ) {
        return trimmed
      }
      val isLocalhost =
        lower == "localhost" ||
          lower.startsWith("localhost:") ||
          lower.startsWith("localhost/")
      val isSearchQuery = trimmed.contains(' ') || (!trimmed.contains('.') && !isLocalhost)
      if (isSearchQuery) {
        val encoded = runCatching { URLEncoder.encode(trimmed, "UTF-8") }.getOrElse { Uri.encode(trimmed) }
        return "https://duckduckgo.com/?q=$encoded"
      }
      val hostPart = lower.substringBefore('/').substringBefore('?').substringBefore('#')
      return if (hostPart.endsWith(".onion")) {
        "http://$trimmed"
      } else {
        "https://$trimmed"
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

    fun isYouTubeUrl(url: String): Boolean {
      if (url.isBlank()) return false
      val host = extractHostDomain(url)
      return host == "youtube.com" || host.endsWith(".youtube.com") || host == "youtu.be"
    }

    fun isWatchOrShortsVideoUrl(url: String): Boolean {
      if (url.isBlank()) return false
      return runCatching {
        val uri = Uri.parse(url)
        val host = uri.host?.lowercase(Locale.US)?.removePrefix("www.").orEmpty()
        val segs = uri.pathSegments
        when {
          host == "youtu.be" -> segs.firstOrNull()?.length in 6..20
          host == "youtube.com" || host.endsWith(".youtube.com") -> {
            val isWatch =
              segs.firstOrNull() == "watch" &&
                (uri.getQueryParameter("v")?.trim()?.length ?: 0) in 6..20
            val isShortsOrLive =
              segs.size >= 2 &&
                (segs[0] == "shorts" || segs[0] == "live") &&
                segs[1].length in 6..20
            isWatch || isShortsOrLive
          }
          else -> false
        }
      }.getOrDefault(false)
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

    private fun isSniffableGenericMediaUrl(url: String): Boolean {
      val lower = url.lowercase(Locale.US)
      return lower.contains(".m3u8") ||
        lower.contains(".mpd") ||
        lower.contains(".mp4") ||
        lower.contains(".webm") ||
        lower.contains(".mkv") ||
        lower.contains(".mov") ||
        lower.contains(".m4a") ||
        lower.contains(".mp3") ||
        lower.contains(".flac") ||
        lower.contains(".opus")
    }

    private fun isLikelyDirectFileLink(url: String): Boolean {
      val path = url.lowercase(Locale.US).substringBefore('?').substringBefore('#')
      return path.endsWith(".jpg") ||
        path.endsWith(".jpeg") ||
        path.endsWith(".png") ||
        path.endsWith(".webp") ||
        path.endsWith(".gif") ||
        path.endsWith(".svg") ||
        path.endsWith(".avif") ||
        path.endsWith(".pdf") ||
        path.endsWith(".zip") ||
        path.endsWith(".7z") ||
        path.endsWith(".rar") ||
        path.endsWith(".tar.gz") ||
        path.endsWith(".apk") ||
        path.endsWith(".iso")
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
        isSniffableGenericMediaUrl(lower) -> "media"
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
  }
}
