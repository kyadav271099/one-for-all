package com.oneforall.oneforall.ui.browser

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Bitmap
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.os.Message
import android.util.Base64
import android.util.Log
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
import java.io.ByteArrayInputStream
import java.io.File
import java.io.FileOutputStream
import java.util.Locale
import java.util.UUID
import java.util.concurrent.CopyOnWriteArraySet
import java.util.concurrent.Executors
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
 * Cold-start invariant:
 * - ZERO `WebView`, `CookieManager`, or `ProxyController` calls happen during object construction.
 * - All browser internals initialize strictly on the first call to [ensureInitialized] when the
 *   user taps the top-right Browser icon.
 * - Calling [pauseAll] immediately runs `webView.onPause()` and `webView.pauseTimers()` so the
 *   browser consumes zero CPU/battery while the user is on the Downloads or Settings screens.
 */
class BrowserTabManager {
  private val mainHandler by lazy { Handler(Looper.getMainLooper()) }
  private val proxyExecutor by lazy { Executors.newSingleThreadExecutor() }
  private val ioScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

  private val _state = MutableStateFlow(BrowserTabsUiState())
  val state: StateFlow<BrowserTabsUiState> = _state.asStateFlow()

  private val webViews = LinkedHashMap<String, WebView>()
  private val sniffedUrlsByTab = LinkedHashMap<String, CopyOnWriteArraySet<String>>()
  private val lastPageUrlByTab = LinkedHashMap<String, String>()

  @Volatile private var currentSettings: AppSettingsDto = AppSettingsDto()
  @Volatile private var hostCallbacks: BrowserHostCallbacks? = null
  @Volatile private var lastProxyKey: String? = null
  @Volatile private var isPausedState: Boolean = true

  fun attachCallbacks(callbacks: BrowserHostCallbacks?) {
    hostCallbacks = callbacks
  }

  /**
   * Initializes the browser engine lazily on the first tap of the Browser icon.
   */
  fun ensureInitialized(context: Context, settings: AppSettingsDto) {
    currentSettings = settings
    applyOrbotProxyIfNeeded(settings)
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

    applyOrbotProxyIfNeeded(settings)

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

  fun getSniffedUrls(tabId: String): List<String> =
    sniffedUrlsByTab[tabId]?.toList().orEmpty()

  fun createNewTab(
    context: Context,
    initialUrl: String? = null,
    select: Boolean = true,
  ): String {
    val tabId = "tab_${UUID.randomUUID().toString().take(8)}"
    val appContext = context.applicationContext
    val webView = createConfiguredWebView(appContext, tabId)
    webViews[tabId] = webView
    sniffedUrlsByTab[tabId] = CopyOnWriteArraySet()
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
        activeTabId = if (select || _state.value.activeTabId == null) tabId else _state.value.activeTabId,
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
    sniffedUrlsByTab.remove(tabId)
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
    sniffedUrlsByTab[tabId]?.clear()
    lastPageUrlByTab[tabId] = url
    wv.settings.userAgentString = resolveCleanChromeUserAgent(url, currentSettings)
    updateTab(tabId) {
      it.copy(
        url = url,
        isHomePage = false,
        isLoading = true,
        progress = 10,
        blockedCount = 0,
        sniffedMediaCount = 0,
      )
    }
    wv.loadUrl(url)
  }

  fun goHome() {
    val activeId = _state.value.activeTab?.id ?: return
    val wv = webViews[activeId]
    wv?.stopLoading()
    sniffedUrlsByTab[activeId]?.clear()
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
   * Immediately pauses all WebViews and WebView JS timers when leaving the browser screen.
   */
  fun pauseAll() {
    if (!_state.value.initialized) return
    isPausedState = true
    webViews.values.forEach { wv ->
      runCatching {
        wv.onPause()
        wv.pauseTimers()
      }
    }
  }

  fun resumeActive() {
    if (!_state.value.initialized) return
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
    isPausedState = true
    webViews.values.forEach { destroyWebViewSafely(it) }
    webViews.clear()
    sniffedUrlsByTab.clear()
    lastPageUrlByTab.clear()
    _state.value = BrowserTabsUiState()
    ioScope.cancel()
    proxyExecutor.shutdown()
  }

  private fun applyOrbotProxyIfNeeded(settings: AppSettingsDto) {
    val key =
      if (settings.orbotEnabled) {
        "orbot:${settings.orbotSocksHost}:${settings.orbotSocksPort}:${settings.orbotHttpPort}"
      } else {
        "direct"
      }
    if (key == lastProxyKey) return
    if (!WebViewFeature.isFeatureSupported(WebViewFeature.PROXY_OVERRIDE)) {
      Log.w(TAG, "PROXY_OVERRIDE unsupported by system WebView")
      return
    }

    val controller = ProxyController.getInstance()
    if (settings.orbotEnabled) {
      val host = settings.orbotSocksHost.trim().ifEmpty { "127.0.0.1" }
      val socksPort = settings.orbotSocksPort.coerceIn(1, 65535)
      val httpPort = settings.orbotHttpPort.coerceIn(1, 65535)
      // Route all browser traffic (including .onion) exclusively through Orbot without clearnet fallback
      val config =
        ProxyConfig.Builder()
          .addProxyRule("socks5://$host:$socksPort")
          .addProxyRule("http://$host:$httpPort")
          .build()
      runCatching {
        controller.setProxyOverride(config, proxyExecutor) {
          lastProxyKey = key
          Log.i(TAG, "Applied Orbot proxy override (socks5://$host:$socksPort, http://$host:$httpPort)")
        }
      }.onFailure { Log.w(TAG, "setProxyOverride failed: ${it.message}") }
    } else {
      runCatching {
        controller.clearProxyOverride(proxyExecutor) {
          lastProxyKey = key
          Log.i(TAG, "Cleared Orbot proxy override")
        }
      }.onFailure { Log.w(TAG, "clearProxyOverride failed: ${it.message}") }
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
    s.javaScriptCanOpenWindowsAutomatically = true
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
        val cookie = runCatching { CookieManager.getInstance().getCookie(url) }.getOrNull()
        val headers = buildMap {
          if (!cookie.isNullOrBlank()) put("Cookie", cookie)
          if (!userAgent.isNullOrBlank()) put("User-Agent", userAgent)
          lastPageUrlByTab[tabId]?.takeIf { it.isNotBlank() }?.let { put("Referer", it) }
        }
        hostCallbacks?.onDownloadRequested(url, suggested, headers)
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
          if (lower.startsWith("magnet:?") || lower.startsWith("ed2k://") || lower.endsWith(".torrent")) {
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
          val safeUrl = url.orEmpty()
          if (safeUrl.isNotEmpty() && safeUrl != lastPageUrlByTab[tabId]) {
            sniffedUrlsByTab[tabId]?.clear()
          }
          lastPageUrlByTab[tabId] = safeUrl
          updateTab(tabId) {
            it.copy(
              url = safeUrl,
              isHomePage = safeUrl.isBlank() || safeUrl == "about:blank",
              isLoading = true,
              progress = 15,
              canGoBack = view.canGoBack(),
              canGoForward = view.canGoForward(),
              sniffedMediaCount = sniffedUrlsByTab[tabId]?.size ?: 0,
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

          // Sniff downloadable media streams for the instant circular Video/Audio Fetcher FAB
          if (isSniffableMediaUrl(reqUrl)) {
            val bag = sniffedUrlsByTab[tabId]
            if (bag != null && bag.size < 48 && bag.add(reqUrl)) {
              mainHandler.post {
                updateTab(tabId) { it.copy(sniffedMediaCount = bag.size) }
              }
            }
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
          val transport = resultMsg?.obj as? WebView.WebViewTransport ?: return false
          val newTabId = createNewTab(context = view.context, initialUrl = null, select = true)
          val childWebView = webViews[newTabId] ?: return false
          transport.webView = childWebView
          resultMsg.sendToTarget()
          return true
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

  private inner class BrowserJsBridge(private val tabId: String) {
    @JavascriptInterface
    fun onUrlChanged(newUrl: String?) {
      val trimmed = newUrl?.trim().orEmpty()
      if (!trimmed.startsWith("http://") && !trimmed.startsWith("https://")) return
      if (trimmed == lastPageUrlByTab[tabId]) return
      lastPageUrlByTab[tabId] = trimmed
      sniffedUrlsByTab[tabId]?.clear()
      mainHandler.post {
        val wv = webViews[tabId]
        updateTab(tabId) {
          it.copy(
            url = trimmed,
            isHomePage = false,
            canGoBack = wv?.canGoBack() ?: it.canGoBack,
            canGoForward = wv?.canGoForward() ?: it.canGoForward,
            sniffedMediaCount = 0,
          )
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
            target = File(canonicalBase, "download_${System.currentTimeMillis()}.bin").canonicalFile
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
    runCatching {
      webView.stopLoading()
      webView.onPause()
      webView.removeJavascriptInterface(JS_BRIDGE_NAME)
      webView.loadUrl("about:blank")
      webView.clearHistory()
      webView.removeAllViews()
      webView.destroy()
    }
  }

  companion object {
    private const val TAG = "BrowserTabManager"
    private const val JS_BRIDGE_NAME = "OneForAllBridge"
    private const val MAX_BLOB_BASE64_CHARS = 80 * 1024 * 1024 // ~60 MB decoded safeguard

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
      WebResourceResponse("text/plain", "utf-8", ByteArrayInputStream(ByteArray(0)))

    private fun sanitizeFileName(raw: String): String {
      val base = File(raw.ifBlank { "download_${System.currentTimeMillis()}.bin" }).name
      val cleaned = base.replace(Regex("""[^A-Za-z0-9._\- ()]"""), "_").trim('.')
      return cleaned.ifBlank { "download_${System.currentTimeMillis()}.bin" }.take(128)
    }

    /**
     * Lightweight injected JavaScript bridging:
     * 1) SPA History API (`pushState`, `replaceState`, `popstate`, `hashchange`) -> real-time URL bar updates.
     * 2) `<a download href="blob:...">` click interception for encrypted client-side Blob downloads (Proton Drive).
     */
    private val SPA_AND_BLOB_HOOK_JS =
      """
      (function(){
        if (window.__ofaHooksInstalled) return;
        window.__ofaHooksInstalled = true;
        function notifyUrl(){
          try {
            if (window.$JS_BRIDGE_NAME && window.$JS_BRIDGE_NAME.onUrlChanged) {
              window.$JS_BRIDGE_NAME.onUrlChanged(window.location.href);
            }
          } catch (_e) {}
        }
        try {
          var origPush = history.pushState;
          history.pushState = function(){
            var ret = origPush.apply(this, arguments);
            notifyUrl();
            return ret;
          };
          var origReplace = history.replaceState;
          history.replaceState = function(){
            var ret = origReplace.apply(this, arguments);
            notifyUrl();
            return ret;
          };
          window.addEventListener('popstate', notifyUrl, true);
          window.addEventListener('hashchange', notifyUrl, true);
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
      })();
      """.trimIndent()
  }
}
