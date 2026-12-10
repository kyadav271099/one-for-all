package com.oneforall.oneforall.bridge

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Bitmap
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.webkit.CookieManager
import android.webkit.JavascriptInterface
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewFeature
import com.oneforall.oneforall.nativebridge.AppSettingsDto
import com.oneforall.oneforall.nativebridge.NativeRustBridge
import com.oneforall.oneforall.ui.browser.BrowserTabManager
import java.io.BufferedInputStream
import java.io.ByteArrayOutputStream
import java.net.HttpURLConnection
import java.net.URL
import java.nio.charset.StandardCharsets
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Semaphore
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONArray
import org.json.JSONObject

/**
 * Thread-safe, R8-safe off-screen Chromium V8 + WebView bridge invoked by Rust via JNI static
 * callbacks on [NativeRustBridge]:
 * 1) [decipherYouTubeUrls]: fetches & caches YouTube `player_js_url` in memory (strictly
 *    allowlisted to HTTPS `youtube.com/s/player/.../base.js`), extracts the `n`-throttle and
 *    `signatureCipher` transforms, and evaluates them in a single network-blocked isolated V8
 *    WebView (`CompletableDeferred`, 5s timeout).
 * 2) [requestYouTubeWebViewSession]: lazily spins up/reuses ONE muted 0-pixel off-screen WebView
 *    with [BrowserTabManager.YT_DOCUMENT_START_HOOK_JS], loads `https://m.youtube.com/watch?v=$id`,
 *    waits up to 10s for a Play-Integrity `pot=` (or `adaptiveFormats`) session to sync to Rust,
 *    and immediately loads `about:blank` to release codecs and memory.
 *
 * Cold-start invariant: [init] stores only [Application] context and registers Kotlin callbacks;
 * ZERO WebViews, CookieManager calls, or network I/O occur until Rust explicitly invokes a helper.
 */
object YouTubeWebViewBridge {
  private const val TAG = "YouTubeWebViewBridge"
  private const val DECIPHER_TIMEOUT_MS = 5_000L
  private const val SESSION_CAPTURE_TIMEOUT_MS = 10_000L
  private const val MAX_PLAYER_JS_BYTES = 6 * 1024 * 1024
  private const val MAX_CACHED_PLAYER_JS = 4
  private const val HTTP_TIMEOUT_MS = 4_000
  private val VIDEO_ID_REGEX = Regex("""^[A-Za-z0-9_-]{11}$""")

  private val initialized = AtomicBoolean(false)
  private val mainHandler by lazy { Handler(Looper.getMainLooper()) }
  private val ioScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

  @Volatile private var appContext: Context? = null

  // Bounded in-memory cache of YouTube player JS source keyed by validated playerJsUrl
  private val playerJsCache = ConcurrentHashMap<String, String>()
  private val extractedSolversCache = ConcurrentHashMap<String, ExtractedPlayerSolvers>()

  // Isolated V8 decipher WebView (network loads strictly blocked)
  private val decipherLock = Semaphore(1, true)
  @Volatile private var decipherWebView: WebView? = null

  // Single muted 0-pixel off-screen WebView for Play-Integrity session harvesting
  private val sessionLock = Semaphore(1, true)
  @Volatile private var sessionWebView: WebView? = null
  @Volatile private var sessionDocStartSupported: Boolean = false

  private class ActiveSessionWait(
    val videoId: String,
    val signal: CompletableDeferred<Boolean> = CompletableDeferred(),
    @Volatile var syncedAnyFormats: Boolean = false,
    @Volatile var capturedPot: String = "",
    @Volatile var capturedVd: String = "",
    @Volatile var capturedPjs: String = "",
  )

  private val activeSessionWait = AtomicReference<ActiveSessionWait?>(null)

  private data class ExtractedPlayerSolvers(
    val nFnCode: String?,
    val nFnName: String?,
    val sigFnCode: String?,
    val sigFnName: String?,
    val sigHelperCode: String?,
  )

  /**
   * Registers the JNI native callbacks with [NativeRustBridge].
   * Strictly non-blocking and safe to call on cold start — instantiates ZERO WebViews.
   */
  fun init(context: Context) {
    appContext = context.applicationContext
    if (!initialized.compareAndSet(false, true)) return
    NativeRustBridge.registerYouTubeNativeCallbacks(
      onDecipherUrls = ::decipherYouTubeUrls,
      onRequestWebViewSession = ::requestYouTubeWebViewSession,
    )
  }

  /**
   * Batch-deciphers YouTube `n=` throttle tokens and `signatureCipher` payloads using the
   * device's real V8 JS engine inside an isolated network-blocked off-screen WebView.
   *
   * Returns JSON: `{"solved_n":{"<orig_n>":"<solved_n>"},"solved_urls":{"<idx>":"<full_url>"}}`
   */
  fun decipherYouTubeUrls(playerJsUrl: String, payloadJson: String): String {
    val ctx = appContext ?: return "{}"
    val safeUrl = BrowserTabManager.sanitizePlayerJsUrl(playerJsUrl)
    if (safeUrl == null) {
      Log.w(TAG, "Rejected untrusted playerJsUrl")
      return "{}"
    }
    val items =
      runCatching { JSONObject(payloadJson).optJSONArray("items") }.getOrNull()
        ?: return "{}"
    if (items.length() == 0) return "{}"

    val playerJs = fetchAndCachePlayerJs(safeUrl) ?: return "{}"
    val solvers =
      extractedSolversCache.computeIfAbsent(safeUrl) { extractPlayerSolvers(playerJs) }
    if (solvers.nFnCode == null && solvers.sigFnCode == null) {
      Log.w(TAG, "No n/sig transform matched in playerJs ($safeUrl)")
      return "{}"
    }

    val acquired = runCatching { decipherLock.tryAcquire(5, TimeUnit.SECONDS) }.getOrDefault(false)
    if (!acquired) return "{}"

    return try {
      val evalScript = buildV8BatchDecipherScript(solvers, items)
      val resultJson =
        runBlocking {
          withTimeoutOrNull(DECIPHER_TIMEOUT_MS) {
            evaluateInIsolatedDecipherWebView(ctx, evalScript)
          }
        }
      parseDecipherWebViewOutput(resultJson)
    } catch (t: Throwable) {
      Log.w(TAG, "decipherYouTubeUrls error: ${t.message}")
      "{}"
    } finally {
      decipherLock.release()
    }
  }

  /**
   * Loads `https://m.youtube.com/watch?v=$videoId` inside a single muted 0-pixel off-screen
   * WebView with [BrowserTabManager.YT_DOCUMENT_START_HOOK_JS] attached, waits up to 10 seconds
   * for Play-Integrity `pot=` (or `adaptiveFormats`) to sync to Rust, and immediately unloads to
   * `about:blank` to release codecs and GPU surfaces.
   */
  fun requestYouTubeWebViewSession(videoId: String): Boolean {
    val ctx = appContext ?: return false
    val cleanVid = videoId.trim()
    if (!VIDEO_ID_REGEX.matches(cleanVid)) {
      Log.w(TAG, "Rejected invalid YouTube videoId for off-screen session capture")
      return false
    }

    val acquired = runCatching { sessionLock.tryAcquire(12, TimeUnit.SECONDS) }.getOrDefault(false)
    if (!acquired) return false

    val waitState = ActiveSessionWait(videoId = cleanVid)
    activeSessionWait.set(waitState)

    return try {
      val watchUrl = "https://m.youtube.com/watch?v=$cleanVid"
      Log.i(TAG, "Starting off-screen WebView PlayIntegrity session capture for $cleanVid")

      val started = CompletableDeferred<Boolean>()
      mainHandler.post {
        try {
          val wv = getOrCreateOffscreenSessionWebView(ctx)
          wv.onResume()
          wv.resumeTimers()
          wv.loadUrl(watchUrl)
          started.complete(true)
        } catch (t: Throwable) {
          Log.w(TAG, "Failed starting off-screen WebView for $cleanVid: ${t.message}")
          started.complete(false)
        }
      }

      val didStart = runBlocking { withTimeoutOrNull(2_000L) { started.await() } } ?: false
      if (!didStart) return false

      val captured =
        runBlocking {
          withTimeoutOrNull(SESSION_CAPTURE_TIMEOUT_MS) {
            waitState.signal.await()
          }
        } ?: waitState.syncedAnyFormats

      Log.i(
        TAG,
        "Finished off-screen WebView capture for $cleanVid (captured=$captured, hasPot=${waitState.capturedPot.isNotEmpty()}, hasVd=${waitState.capturedVd.isNotEmpty()}, hasPjs=${waitState.capturedPjs.isNotEmpty()})",
      )
      captured
    } catch (t: Throwable) {
      Log.w(TAG, "requestYouTubeWebViewSession error for $cleanVid: ${t.message}")
      false
    } finally {
      activeSessionWait.compareAndSet(waitState, null)
      mainHandler.post {
        runCatching {
          sessionWebView?.let { wv ->
            wv.stopLoading()
            wv.loadUrl("about:blank")
            wv.onPause()
          }
        }
      }
      sessionLock.release()
    }
  }

  private fun fetchAndCachePlayerJs(safeUrl: String): String? {
    playerJsCache[safeUrl]?.let { return it }
    return runCatching {
      var currentUrl = safeUrl
      var hops = 0
      while (hops < 3) {
        val conn = (URL(currentUrl).openConnection() as HttpURLConnection)
        try {
          conn.instanceFollowRedirects = false
          conn.connectTimeout = HTTP_TIMEOUT_MS
          conn.readTimeout = HTTP_TIMEOUT_MS
          conn.requestMethod = "GET"
          conn.setRequestProperty(
            "User-Agent",
            BrowserTabManager.resolveCleanChromeUserAgent(currentUrl, AppSettingsDto()),
          )
          conn.setRequestProperty("Accept", "*/*")
          val code = conn.responseCode
          if (code in 300..399) {
            val loc = conn.getHeaderField("Location") ?: return@runCatching null
            val resolved = URL(URL(currentUrl), loc).toString()
            val validatedNext = BrowserTabManager.sanitizePlayerJsUrl(resolved)
              ?: return@runCatching null
            currentUrl = validatedNext
            hops++
            continue
          }
          if (code != HttpURLConnection.HTTP_OK) return@runCatching null
          val baos = ByteArrayOutputStream()
          BufferedInputStream(conn.inputStream).use { input ->
            val buf = ByteArray(16 * 1024)
            var total = 0
            while (true) {
              val read = input.read(buf)
              if (read <= 0) break
              total += read
              if (total > MAX_PLAYER_JS_BYTES) return@runCatching null
              baos.write(buf, 0, read)
            }
          }
          val text = String(baos.toByteArray(), StandardCharsets.UTF_8)
          if (text.length < 1024) return@runCatching null
          if (playerJsCache.size >= MAX_CACHED_PLAYER_JS) {
            val oldest = playerJsCache.keys.firstOrNull()
            if (oldest != null) {
              playerJsCache.remove(oldest)
              extractedSolversCache.remove(oldest)
            }
          }
          playerJsCache[safeUrl] = text
          return@runCatching text
        } finally {
          conn.disconnect()
        }
      }
      null
    }.onFailure { err ->
      Log.w(TAG, "Failed downloading playerJs: ${err.message}")
    }.getOrNull()
  }

  private fun extractPlayerSolvers(js: String): ExtractedPlayerSolvers {
    val (nName, nCode) = extractNTransformFunction(js)
    val (sigName, sigCode, sigHelper) = extractSigTransformFunction(js)
    return ExtractedPlayerSolvers(
      nFnCode = nCode,
      nFnName = nName,
      sigFnCode = sigCode,
      sigFnName = sigName,
      sigHelperCode = sigHelper,
    )
  }

  private fun extractNTransformFunction(js: String): Pair<String?, String?> {
    val callPatterns =
      listOf(
        Regex("""\.get\("n"\)\)&&\(b=([a-zA-Z0-9_${'$'}]+)(?:\[(\d+)\])?\(b\)"""),
        Regex("""\.get\("n"\)\)&&\(([a-zA-Z0-9_${'$'}]+)=([a-zA-Z0-9_${'$'}]+)(?:\[(\d+)\])?\(\1\)"""),
        Regex("""\b([a-zA-Z0-9_${'$'}]+)=([a-zA-Z0-9_${'$'}]+)(?:\[(\d+)\])?\(\1\),[a-zA-Z0-9_${'$'}]+\.set\("n",\1\)"""),
      )

    var targetName: String? = null
    for (pattern in callPatterns) {
      val m = pattern.find(js) ?: continue
      val rawIdent: String
      val arrIdxStr: String
      if (m.groupValues.size >= 4 && pattern.pattern.contains("""\)\)&""").not() && m.groupValues[2].isNotEmpty() && m.groupValues[1].length <= 2) {
        rawIdent = m.groupValues[2]
        arrIdxStr = m.groupValues[3]
      } else if (m.groupValues.size >= 4 && m.groupValues[2].isNotEmpty() && !m.groupValues[2].all(Char::isDigit)) {
        rawIdent = m.groupValues[2]
        arrIdxStr = m.groupValues[3]
      } else {
        rawIdent = m.groupValues[1]
        arrIdxStr = m.groupValues.getOrNull(2).orEmpty()
      }

      if (arrIdxStr.isNotEmpty()) {
        val idx = arrIdxStr.toIntOrNull() ?: 0
        val arrRegex = Regex("""var\s+${Regex.escape(rawIdent)}\s*=\s*\[([^\]]+)\]""")
        val arrMatch = arrRegex.find(js)
        if (arrMatch != null) {
          val elems = arrMatch.groupValues[1].split(',').map { it.trim() }
          targetName = elems.getOrNull(idx)?.takeIf { it.isNotEmpty() }
        }
      } else {
        targetName = rawIdent
      }
      if (!targetName.isNullOrBlank()) break
    }

    if (targetName.isNullOrBlank()) return null to null
    val fnBody = extractNamedJsFunction(js, targetName) ?: return null to null
    return targetName to fnBody
  }

  private fun extractSigTransformFunction(js: String): Triple<String?, String?, String?> {
    val sigPatterns =
      listOf(
        Regex("""\b([a-zA-Z0-9_${'$'}]{2,})\s*=\s*function\(\s*([a-zA-Z0-9_${'$'}]+)\s*\)\s*\{\s*\2\s*=\s*\2\.split\(""\)"""),
        Regex("""&&\(([a-zA-Z0-9_${'$'}]+)=([a-zA-Z0-9_${'$'}]{2,})\(decodeURIComponent\(\1\)\)"""),
        Regex("""\bc&&\(c=([a-zA-Z0-9_${'$'}]{2,})\(decodeURIComponent\(c\)\)"""),
      )

    var sigName: String? = null
    for ((idx, pattern) in sigPatterns.withIndex()) {
      val m = pattern.find(js) ?: continue
      sigName =
        when (idx) {
          1 -> m.groupValues[2]
          else -> m.groupValues[1]
        }
      if (!sigName.isNullOrBlank()) break
    }
    if (sigName.isNullOrBlank()) return Triple(null, null, null)

    val fnCode = extractNamedJsFunction(js, sigName) ?: return Triple(null, null, null)
    // Locate helper object referenced inside decipher body (e.g. `ab.cd(a, 5)`)
    val helperName =
      Regex("""([a-zA-Z0-9_${'$'}]{2,})\.[a-zA-Z0-9_${'$'}]+\(\s*[a-zA-Z0-9_${'$'}]+""")
        .find(fnCode)
        ?.groupValues
        ?.getOrNull(1)
        ?.takeIf { it != "a" && it != sigName }

    val helperCode = helperName?.let { extractJsObjectDeclaration(js, it) }
    return Triple(sigName, fnCode, helperCode)
  }

  private fun extractNamedJsFunction(js: String, fnName: String): String? {
    val escaped = Regex.escape(fnName)
    val candidates =
      listOf(
        Regex("""(?:^|[;,\n\r\s])function\s+$escaped\s*\(([^)]*)\)\s*\{"""),
        Regex("""(?:^|[;,\n\r\s])(?:var\s+|let\s+|const\s+)?$escaped\s*=\s*function\s*\(([^)]*)\)\s*\{"""),
      )
    for (regex in candidates) {
      val m = regex.find(js) ?: continue
      val braceOpen = js.indexOf('{', m.range.last)
      if (braceOpen < 0) continue
      val braceClose = findMatchingBrace(js, braceOpen) ?: continue
      val params = m.groupValues[1]
      val body = js.substring(braceOpen, braceClose + 1)
      return "function $fnName($params)$body"
    }
    return null
  }

  private fun extractJsObjectDeclaration(js: String, objName: String): String? {
    val escaped = Regex.escape(objName)
    val regex = Regex("""(?:var|let|const)\s+$escaped\s*=\s*\{""")
    val m = regex.find(js) ?: return null
    val braceOpen = js.indexOf('{', m.range.last)
    if (braceOpen < 0) return null
    val braceClose = findMatchingBrace(js, braceOpen) ?: return null
    return "var $objName=${js.substring(braceOpen, braceClose + 1)};"
  }

  private fun findMatchingBrace(source: String, openIdx: Int): Int? {
    var depth = 0
    var inSingle = false
    var inDouble = false
    var inTemplate = false
    var inRegex = false
    var escaped = false
    var i = openIdx
    val limit = minOf(source.length, openIdx + 256 * 1024)
    while (i < limit) {
      val ch = source[i]
      if (escaped) {
        escaped = false
        i++
        continue
      }
      if (inSingle) {
        if (ch == '\\') escaped = true else if (ch == '\'') inSingle = false
      } else if (inDouble) {
        if (ch == '\\') escaped = true else if (ch == '"') inDouble = false
      } else if (inTemplate) {
        if (ch == '\\') escaped = true else if (ch == '`') inTemplate = false
      } else if (inRegex) {
        if (ch == '\\') escaped = true else if (ch == '/') inRegex = false
      } else {
        when (ch) {
          '\'' -> inSingle = true
          '"' -> inDouble = true
          '`' -> inTemplate = true
          '{' -> depth++
          '}' -> {
            depth--
            if (depth == 0) return i
          }
          '/' -> {
            if (i + 1 < limit) {
              val next = source[i + 1]
              if (next == '/') {
                val nl = source.indexOf('\n', i + 2)
                if (nl < 0) return null
                i = nl
              } else if (next == '*') {
                val endComment = source.indexOf("*/", i + 2)
                if (endComment < 0) return null
                i = endComment + 1
              }
            }
          }
        }
      }
      i++
    }
    return null
  }

  private fun buildV8BatchDecipherScript(
    solvers: ExtractedPlayerSolvers,
    items: JSONArray,
  ): String {
    val quotedPayload = JSONObject.quote(items.toString())
    val sb = StringBuilder()
    sb.append("(function(){")
    sb.append("var solved_n={};var solved_urls={};")
    sb.append("try{")
    if (!solvers.sigHelperCode.isNullOrBlank()) {
      sb.append(solvers.sigHelperCode).append('\n')
    }
    if (!solvers.sigFnCode.isNullOrBlank()) {
      sb.append(solvers.sigFnCode).append('\n')
    }
    if (!solvers.nFnCode.isNullOrBlank()) {
      sb.append(solvers.nFnCode).append('\n')
    }
    sb.append("var items=JSON.parse(").append(quotedPayload).append(");")
    sb.append("var solveN=function(v){")
    if (!solvers.nFnName.isNullOrBlank()) {
      sb.append("try{var r=").append(solvers.nFnName).append("(v);return (typeof r==='string'&&r.length>0)?r:v;}catch(_e){return v;}")
    } else {
      sb.append("return v;")
    }
    sb.append("};")
    sb.append("var solveSig=function(s){")
    if (!solvers.sigFnName.isNullOrBlank()) {
      sb.append("try{var r=").append(solvers.sigFnName).append("(s);return (typeof r==='string'&&r.length>0)?r:s;}catch(_e){return s;}")
    } else {
      sb.append("return s;")
    }
    sb.append("};")
    sb.append(
      """
      for (var i = 0; i < items.length; i++) {
        var it = items[i] || {};
        var idx = String(it.idx);
        if (typeof it.n === 'string' && it.n.length > 0 && !solved_n[it.n]) {
          var sn = solveN(it.n);
          if (sn && sn !== it.n) solved_n[it.n] = sn;
        }
        if (typeof it.signatureCipher === 'string' && it.signatureCipher.length > 0) {
          try {
            var sp = new URLSearchParams(it.signatureCipher);
            var rawUrl = sp.get('url') || '';
            var encS = sp.get('s') || '';
            var spKey = sp.get('sp') || 'signature';
            if (rawUrl) {
              var uObj = new URL(rawUrl);
              if (encS) {
                var decS = solveSig(encS);
                if (decS) uObj.searchParams.set(spKey, decS);
              }
              var curN = uObj.searchParams.get('n');
              if (curN) {
                var newN = solved_n[curN] || solveN(curN);
                if (newN && newN !== curN) {
                  solved_n[curN] = newN;
                  uObj.searchParams.set('n', newN);
                }
              }
              solved_urls[idx] = uObj.toString();
            }
          } catch (_ce) {}
        }
      }
      """.trimIndent(),
    )
    sb.append("}catch(_outer){}")
    sb.append("return JSON.stringify({solved_n:solved_n,solved_urls:solved_urls});")
    sb.append("})();")
    return sb.toString()
  }

  private suspend fun evaluateInIsolatedDecipherWebView(
    context: Context,
    script: String,
  ): String? {
    val deferred = CompletableDeferred<String?>()
    mainHandler.post {
      try {
        val wv = getOrCreateIsolatedDecipherWebView(context)
        wv.evaluateJavascript(script) { value ->
          deferred.complete(value)
        }
      } catch (t: Throwable) {
        Log.w(TAG, "evaluateInIsolatedDecipherWebView failed: ${t.message}")
        deferred.complete(null)
      }
    }
    return deferred.await()
  }

  private fun parseDecipherWebViewOutput(raw: String?): String {
    if (raw.isNullOrBlank() || raw == "null") return "{}"
    return runCatching {
      // WebView.evaluateJavascript wraps returned JS strings in a JSON string literal
      val unwrapped =
        if (raw.startsWith("\"") && raw.endsWith("\"")) {
          JSONObject("{\"v\":$raw}").optString("v", "{}")
        } else {
          raw
        }
      val parsed = JSONObject(unwrapped)
      parsed.toString()
    }.getOrDefault("{}")
  }

  @SuppressLint("SetJavaScriptEnabled")
  private fun getOrCreateIsolatedDecipherWebView(context: Context): WebView {
    decipherWebView?.let { return it }
    val wv = WebView(context.applicationContext)
    val s = wv.settings
    s.javaScriptEnabled = true
    s.domStorageEnabled = false
    s.allowFileAccess = false
    s.allowContentAccess = false
    s.javaScriptCanOpenWindowsAutomatically = false
    s.blockNetworkLoads = true
    s.blockNetworkImage = true
    s.cacheMode = WebSettings.LOAD_NO_CACHE
    wv.loadUrl("about:blank")
    decipherWebView = wv
    return wv
  }

  @SuppressLint("SetJavaScriptEnabled")
  private fun getOrCreateOffscreenSessionWebView(context: Context): WebView {
    sessionWebView?.let { return it }
    val appCtx = context.applicationContext
    val wv = WebView(appCtx)
    val s = wv.settings
    s.javaScriptEnabled = true
    s.domStorageEnabled = true
    s.allowFileAccess = false
    s.allowContentAccess = false
    s.javaScriptCanOpenWindowsAutomatically = false
    s.mediaPlaybackRequiresUserGesture = false
    s.mixedContentMode = WebSettings.MIXED_CONTENT_COMPATIBILITY_MODE
    s.userAgentString =
      BrowserTabManager.resolveCleanChromeUserAgent("https://m.youtube.com/", AppSettingsDto())

    val cookieManager = CookieManager.getInstance()
    cookieManager.setAcceptCookie(true)
    cookieManager.setAcceptThirdPartyCookies(wv, true)

    wv.addJavascriptInterface(OffscreenSessionJsBridge(), BrowserTabManager.JS_BRIDGE_NAME)

    var docStartOk = false
    if (WebViewFeature.isFeatureSupported(WebViewFeature.DOCUMENT_START_SCRIPT)) {
      runCatching {
        WebViewCompat.addDocumentStartJavaScript(
          wv,
          MUTE_AND_CAPTURE_DOCUMENT_START_JS,
          BrowserTabManager.YOUTUBE_DOCUMENT_START_ORIGINS,
        )
        docStartOk = true
      }.onFailure { err ->
        Log.w(TAG, "Off-screen addDocumentStartJavaScript failed: ${err.message}")
      }
    }
    sessionDocStartSupported = docStartOk

    wv.webViewClient =
      object : WebViewClient() {
        override fun onPageStarted(view: WebView, url: String?, favicon: Bitmap?) {
          if (!sessionDocStartSupported && url != null && BrowserTabManager.isYouTubeUrl(url)) {
            view.evaluateJavascript(MUTE_AND_CAPTURE_DOCUMENT_START_JS, null)
          }
        }

        override fun onPageFinished(view: WebView, url: String?) {
          if (url != null && BrowserTabManager.isYouTubeUrl(url)) {
            view.evaluateJavascript(MUTE_MEDIA_ONLY_JS, null)
          }
        }

        override fun shouldInterceptRequest(
          view: WebView,
          request: WebResourceRequest,
        ): WebResourceResponse? {
          val wait = activeSessionWait.get() ?: return null
          val reqUrl = request.url?.toString() ?: return null
          val headers = request.requestHeaders ?: emptyMap()

          val hdrVd =
            headers.entries.firstOrNull { it.key.equals("X-Goog-Visitor-Id", true) }?.value
              ?.let(BrowserTabManager::sanitizeVisitorData)
          if (hdrVd != null && wait.capturedVd != hdrVd) {
            wait.capturedVd = hdrVd
          }

          if (BrowserTabManager.isGoogleVideoHost(request.url, reqUrl)) {
            val pot = BrowserTabManager.extractGoogleVideoPot(request.url, reqUrl)
            if (pot != null && pot.length >= 8) {
              wait.capturedPot = pot
              pushOffscreenSessionToRust(
                wait = wait,
                rawPayload =
                  JSONObject().apply {
                    put("video_id", wait.videoId)
                    put("po_token", pot)
                    put("pot", pot)
                    if (wait.capturedVd.isNotEmpty()) put("visitor_data", wait.capturedVd)
                    if (wait.capturedPjs.isNotEmpty()) put("player_js_url", wait.capturedPjs)
                  },
              )
            }
          }
          return null
        }
      }

    sessionWebView = wv
    return wv
  }

  private fun pushOffscreenSessionToRust(wait: ActiveSessionWait, rawPayload: JSONObject) {
    ioScope.launch {
      val vid = rawPayload.optString("video_id", "").trim()
      if (vid != wait.videoId) return@launch

      val pot =
        rawPayload.optString("po_token", "").trim().ifEmpty {
          rawPayload.optString("pot", "").trim().ifEmpty { wait.capturedPot }
        }
      if (pot.length >= 8) {
        wait.capturedPot = pot
        rawPayload.put("po_token", pot)
        rawPayload.put("pot", pot)
      }

      val vd =
        BrowserTabManager.sanitizeVisitorData(rawPayload.optString("visitor_data", ""))
          ?: wait.capturedVd.takeIf { it.isNotEmpty() }
      if (vd != null) {
        wait.capturedVd = vd
        rawPayload.put("visitor_data", vd)
      } else {
        rawPayload.remove("visitor_data")
      }

      val pjs =
        BrowserTabManager.sanitizePlayerJsUrl(rawPayload.optString("player_js_url", ""))
          ?: wait.capturedPjs.takeIf { it.isNotEmpty() }
      if (pjs != null) {
        wait.capturedPjs = pjs
        rawPayload.put("player_js_url", pjs)
      }

      val watchUrl = "https://m.youtube.com/watch?v=$vid"
      rawPayload.put("referer", watchUrl)
      rawPayload.put("origin", "https://m.youtube.com")
      rawPayload.put(
        "user_agent",
        BrowserTabManager.resolveCleanChromeUserAgent(watchUrl, AppSettingsDto()),
      )
      val liveCookie =
        runCatching {
          val cm = CookieManager.getInstance()
          cm.getCookie("https://m.youtube.com")?.takeIf { it.isNotBlank() }
            ?: cm.getCookie("https://www.youtube.com")?.takeIf { it.isNotBlank() }
        }.getOrNull()
      if (!liveCookie.isNullOrBlank()) {
        rawPayload.put("cookie", liveCookie)
      }

      val fCount = rawPayload.optJSONArray("formats")?.length() ?: 0
      val afCount = rawPayload.optJSONArray("adaptive_formats")?.length() ?: 0
      val hasPot = pot.length >= 8

      val rc = NativeRustBridge.safeUpdateWebViewYouTubeSession(rawPayload.toString())
      Log.i(
        TAG,
        "Off-screen WebView synced YouTube session to Rust (vid=$vid, hasPot=$hasPot, hasVd=${vd != null}, hasPjs=${pjs != null}, formats=$fCount, adaptive=$afCount, rc=$rc)",
      )

      if (afCount > 0 || fCount > 0) {
        wait.syncedAnyFormats = true
      }
      if (hasPot) {
        wait.signal.complete(true)
      } else if (afCount > 0) {
        // Wait briefly for Play Integrity pot= to follow initial player response before completing
        ioScope.launch {
          kotlinx.coroutines.delay(1_500L)
          if (!wait.signal.isCompleted) {
            wait.signal.complete(true)
          }
        }
      }
    }
  }

  private class OffscreenSessionJsBridge {
    @JavascriptInterface
    fun onUrlChanged(newUrl: String?) {
      // No-op for off-screen harvester
    }

    @JavascriptInterface
    fun onVisitorData(visitorData: String?) {
      val wait = activeSessionWait.get() ?: return
      val clean = BrowserTabManager.sanitizeVisitorData(visitorData) ?: return
      wait.capturedVd = clean
    }

    @JavascriptInterface
    fun onYouTubeSession(payloadJson: String?) {
      onYouTubeSessionCaptured(payloadJson)
    }

    @JavascriptInterface
    fun onYouTubeSessionCaptured(payloadJson: String?) {
      val wait = activeSessionWait.get() ?: return
      val raw = payloadJson?.trim().orEmpty()
      if (raw.isEmpty() || raw.length > 512 * 1024) return
      val obj = runCatching { JSONObject(raw) }.getOrNull() ?: return
      pushOffscreenSessionToRust(wait, obj)
    }

    @JavascriptInterface
    fun onMediaSniffed(url: String?, mimeType: String?) {
      val wait = activeSessionWait.get() ?: return
      val trimmed = url?.trim().orEmpty()
      if (trimmed.isEmpty() || !trimmed.contains("googlevideo.com", ignoreCase = true)) return
      val parsedUri = runCatching { Uri.parse(trimmed) }.getOrNull()
      val pot = BrowserTabManager.extractGoogleVideoPot(parsedUri, trimmed) ?: return
      wait.capturedPot = pot
      pushOffscreenSessionToRust(
        wait = wait,
        rawPayload =
          JSONObject().apply {
            put("video_id", wait.videoId)
            put("po_token", pot)
            put("pot", pot)
            if (wait.capturedVd.isNotEmpty()) put("visitor_data", wait.capturedVd)
            if (wait.capturedPjs.isNotEmpty()) put("player_js_url", wait.capturedPjs)
          },
      )
    }

    @JavascriptInterface
    fun onBlobDownloaded(base64Payload: String?, rawFileName: String?, mimeType: String?) {
      // Unused in off-screen harvester
    }
  }

  private const val MUTE_MEDIA_ONLY_JS =
    "(function(){try{document.querySelectorAll('video,audio').forEach(function(e){try{e.muted=true;e.volume=0;}catch(_){}});}catch(_){}})();"

  private val MUTE_AND_CAPTURE_DOCUMENT_START_JS: String by lazy {
    val muteHook =
      """
      (function(){
        try {
          if (!window.__ofaMutedHook) {
            window.__ofaMutedHook = true;
            var origPlay = HTMLMediaElement.prototype.play;
            HTMLMediaElement.prototype.play = function(){
              try { this.muted = true; this.volume = 0; } catch (_m) {}
              return origPlay.apply(this, arguments);
            };
          }
        } catch (_e) {}
      })();
      """.trimIndent()
    muteHook + "\n" + BrowserTabManager.YT_DOCUMENT_START_HOOK_JS
  }
}
