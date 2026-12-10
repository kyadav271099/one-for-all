package com.oneforall.oneforall.ui.browser

import android.app.Activity
import android.net.Uri
import android.view.MotionEvent
import android.view.ViewGroup
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebView
import android.widget.FrameLayout
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBars
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.ArrowForward
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Download
import androidx.compose.material.icons.filled.Home
import androidx.compose.material.icons.filled.Lock
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Security
import androidx.compose.material.icons.filled.Shield
import androidx.compose.material.icons.filled.Star
import androidx.compose.material.icons.outlined.Shield
import androidx.compose.material.icons.outlined.StarBorder
import androidx.compose.material3.Badge
import androidx.compose.material3.BadgedBox
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FloatingActionButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.material3.pulltorefresh.rememberPullToRefreshState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.oneforall.oneforall.R
import com.oneforall.oneforall.nativebridge.MediaFetchResultDto
import com.oneforall.oneforall.nativebridge.MediaStreamFormatDto
import com.oneforall.oneforall.ui.OneForAllViewModel
import com.oneforall.oneforall.ui.theme.LocalOneForAllSpacing
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/**
 * On-demand Private Browser screen powered by Chromium Blink + V8 System WebView,
 * Brave `adblock-rust` per-site filtering, Orbot `.onion` proxy override, SPA real-time
 * address bar updates, scroll-at-top Pull-to-Refresh, swipe-to-remove tabs, and an
 * instant bottom-right circular Video/Audio Fetcher FAB.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun BrowserScreen(
  viewModel: OneForAllViewModel,
  onRequestNotificationPermission: () -> Unit,
  onClose: () -> Unit,
  modifier: Modifier = Modifier,
) {
  val context = LocalContext.current
  val lifecycleOwner = LocalLifecycleOwner.current
  val focusManager = LocalFocusManager.current
  val spacing = LocalOneForAllSpacing.current
  val coroutineScope = rememberCoroutineScope()

  val snapshot by viewModel.snapshot.collectAsStateWithLifecycle()
  val tabManager = remember { viewModel.getOrCreateBrowserTabManager() }
  val tabsState by tabManager.state.collectAsStateWithLifecycle()
  val activeTab = tabsState.activeTab

  var showTabSwitcher by remember { mutableStateOf(false) }
  var showMediaSheet by remember { mutableStateOf(false) }
  var mediaResult by remember { mutableStateOf<MediaFetchResultDto?>(null) }
  var isFetchingMedia by remember { mutableStateOf(false) }
  var isPullRefreshing by remember { mutableStateOf(false) }

  // File upload callback bridge (`WebChromeClient.onShowFileChooser`)
  var pendingFileCallback by remember { mutableStateOf<ValueCallback<Array<Uri>>?>(null) }
  val fileChooserLauncher =
    rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
      val cb = pendingFileCallback
      pendingFileCallback = null
      if (cb != null) {
        val uris =
          if (result.resultCode == Activity.RESULT_OK) {
            val data = result.data
            val clip = data?.clipData
            if (clip != null && clip.itemCount > 0) {
              Array(clip.itemCount) { i -> clip.getItemAt(i).uri }
            } else {
              WebChromeClient.FileChooserParams.parseResult(result.resultCode, data)
            }
          } else {
            null
          }
        cb.onReceiveValue(uris)
      }
    }

  // Lazy initialization strictly upon opening BrowserScreen; pause all WebViews upon exit
  LaunchedEffect(Unit) {
    tabManager.ensureInitialized(context, snapshot.settings)
  }

  LaunchedEffect(snapshot.settings) {
    if (tabsState.initialized) {
      tabManager.syncSettings(snapshot.settings)
    }
  }

  DisposableEffect(tabManager, lifecycleOwner) {
    tabManager.attachCallbacks(
      object : BrowserHostCallbacks {
        override fun onDownloadRequested(
          url: String,
          fileName: String?,
          headers: Map<String, String>,
        ) {
          onRequestNotificationPermission()
          viewModel.enqueueDownload(
            url = url,
            fileName = fileName,
            maxConnections = snapshot.settings.defaultConnections,
            customHeaders = headers,
          )
        }

        override fun onBlobSaved(fileName: String, fullPath: String) {
          viewModel.showToast(context.getString(R.string.browser_blob_saved, fileName))
        }

        override fun onOnionBlockedNeedsOrbot() {
          viewModel.showToast(context.getString(R.string.browser_onion_requires_orbot))
        }

        override fun onFileChooserRequested(
          callback: ValueCallback<Array<Uri>>,
          params: WebChromeClient.FileChooserParams,
        ) {
          pendingFileCallback?.onReceiveValue(null)
          pendingFileCallback = callback
          runCatching { fileChooserLauncher.launch(params.createIntent()) }.onFailure {
            pendingFileCallback = null
            callback.onReceiveValue(null)
          }
        }
      }
    )

    val observer = LifecycleEventObserver { _, event ->
      when (event) {
        Lifecycle.Event.ON_PAUSE -> tabManager.pauseForBackground()
        Lifecycle.Event.ON_STOP -> tabManager.flushCookiesAsync()
        Lifecycle.Event.ON_RESUME -> tabManager.resumeActive()
        else -> Unit
      }
    }
    lifecycleOwner.lifecycle.addObserver(observer)

    onDispose {
      lifecycleOwner.lifecycle.removeObserver(observer)
      tabManager.attachCallbacks(null)
      tabManager.pauseAll()
      tabManager.flushCookiesAsync()
      pendingFileCallback?.onReceiveValue(null)
      pendingFileCallback = null
    }
  }

  // Real-time Address Bar synced with active tab URL (redirects, history API, SPA mutations)
  var addressInput by remember { mutableStateOf("") }
  var isAddressFocused by remember { mutableStateOf(false) }
  LaunchedEffect(activeTab?.id, activeTab?.url, isAddressFocused) {
    if (!isAddressFocused) {
      addressInput = activeTab?.url.orEmpty()
    }
  }

  // Stop pull-to-refresh indicator once page loading finishes
  LaunchedEffect(activeTab?.isLoading) {
    if (activeTab?.isLoading == false && isPullRefreshing) {
      delay(150L)
      isPullRefreshing = false
    }
  }

  // Auto background media format pre-fetcher watching logical page/video changes,
  // sniffed media entries, and YouTube WebView player session revisions.
  val currentTabId = activeTab?.id
  val currentUrl = activeTab?.url.orEmpty()
  val currentYtVideoId = remember(currentUrl) { BrowserTabManager.extractYouTubeVideoId(currentUrl) }
  val currentLogicalPageKey =
    remember(currentUrl, currentYtVideoId) {
      currentYtVideoId?.let { "yt:$it" } ?: currentUrl.substringBefore('#')
    }
  val sniffedCount = activeTab?.sniffedMediaCount ?: 0
  val sniffedRevision = activeTab?.sniffedRevision ?: 0
  val ytSessionRevision = activeTab?.ytSessionRevision ?: 0
  val ytHasPot = activeTab?.ytHasPot == true
  var activeFetchJob by remember { mutableStateOf<Job?>(null) }
  var inFlightFetchKey by remember { mutableStateOf<String?>(null) }
  var lastCompletedFetchKey by remember { mutableStateOf<String?>(null) }
  var lastFetchedYtVideoId by remember { mutableStateOf<String?>(null) }
  var lastFetchedYtSessionRev by remember { mutableStateOf(-1) }
  var lastFetchedYtHasPot by remember { mutableStateOf(false) }

  // Immediately wipe stale qualities and abort in-flight Rust fetches on SPA video switches
  LaunchedEffect(currentTabId, currentLogicalPageKey) {
    activeFetchJob?.cancel()
    activeFetchJob = null
    currentTabId?.let { viewModel.cancelActiveMediaFetch(it) }
    inFlightFetchKey = null
    lastCompletedFetchKey = null
    lastFetchedYtVideoId = null
    lastFetchedYtSessionRev = -1
    lastFetchedYtHasPot = false
    mediaResult = null
    isFetchingMedia = false
  }

  fun computeFetchKey(
    tabId: String,
    logicalKey: String,
    sessionRev: Int,
    hasPot: Boolean,
    isYouTubeVideo: Boolean,
    sniffed: List<com.oneforall.oneforall.nativebridge.SniffedMediaInputDto>,
  ): String {
    if (isYouTubeVideo) {
      // Key YouTube fetches by logical video + WebView session revision + latest token/cookie state
      // so incremental googlevideo playback chunk URLs do not re-trigger duplicate InnerTube fetches,
      // while a Play Integrity pot= transition (false -> true) always yields a fresh key.
      val latestPot = sniffed.firstNotNullOfOrNull { it.pot?.takeIf(String::isNotBlank) }.orEmpty()
      val latestVisitor =
        sniffed.firstNotNullOfOrNull { it.visitorData?.takeIf(String::isNotBlank) }.orEmpty()
      val latestSts = sniffed.firstNotNullOfOrNull { it.sts } ?: 0L
      return "$tabId|$logicalKey|yt:$sessionRev|hasPot:$hasPot|pot:$latestPot|vd:$latestVisitor|sts:$latestSts"
    }
    val sniffedSignature =
      sniffed
        .map {
          "${it.url}|${it.pot.orEmpty()}|${it.visitorData.orEmpty()}|${it.cookie?.hashCode() ?: 0}"
        }
        .sorted()
        .joinToString(";")
    return "$tabId|$logicalKey|yt:$sessionRev|$sniffedSignature"
  }

  fun requestMediaFetch(force: Boolean = false) {
    val tabId = currentTabId ?: return
    val url = currentUrl
    val logicalKey = currentLogicalPageKey
    val ytVideoId = currentYtVideoId
    val liveTab = tabManager.state.value.activeTab
    val sessionRev = liveTab?.ytSessionRevision ?: ytSessionRevision
    val hasPotNow = liveTab?.ytHasPot ?: ytHasPot
    if (url.isBlank() || activeTab?.isHomePage == true) {
      activeFetchJob?.cancel()
      activeFetchJob = null
      inFlightFetchKey = null
      lastCompletedFetchKey = null
      lastFetchedYtVideoId = null
      lastFetchedYtSessionRev = -1
      lastFetchedYtHasPot = false
      mediaResult = null
      isFetchingMedia = false
      return
    }
    // Never probe YouTube search (/results) or home feed pages as downloadable videos
    if (!force && BrowserTabManager.isYouTubeUrl(url) && ytVideoId == null) {
      mediaResult = null
      return
    }
    val sniffed = tabManager.getSniffedEntries(tabId)
    if (!force && !BrowserTabManager.isMediaCandidatePage(url) && sniffed.isEmpty()) {
      mediaResult = null
      return
    }

    val upgradedToPot = ytVideoId != null && hasPotNow && !lastFetchedYtHasPot
    val effectiveForce = force || upgradedToPot
    val fetchKey = computeFetchKey(tabId, logicalKey, sessionRev, hasPotNow, ytVideoId != null, sniffed)

    // Never fire a redundant concurrent probe for the exact same logical page + session state
    if (!effectiveForce && inFlightFetchKey == fetchKey && activeFetchJob?.isActive == true) {
      return
    }
    // Skip redundant re-fetch when a fresh result for this exact key already exists
    if (!effectiveForce && lastCompletedFetchKey == fetchKey && mediaResult != null) {
      return
    }
    // On YouTube, if we already have verified qualities for this video & session revision
    // (and did not just gain a Play Integrity poToken), ignore incremental sniffed-chunk ticks.
    val existingQualityCount =
      mediaResult?.let {
        it.adaptiveVideoStreams.size + it.progressiveStreams.size + it.adaptiveAudioStreams.size
      } ?: 0
    if (
      !effectiveForce &&
        ytVideoId != null &&
        lastFetchedYtVideoId == ytVideoId &&
        lastFetchedYtSessionRev == sessionRev &&
        existingQualityCount >= 3
    ) {
      return
    }

    activeFetchJob?.cancel()
    inFlightFetchKey = fetchKey
    isFetchingMedia = true
    activeFetchJob =
      coroutineScope.launch {
        try {
          val fetched = viewModel.fetchMediaFormats(url, sniffed)
          val activeUrl = tabManager.state.value.activeTab?.url.orEmpty()
          if (BrowserTabManager.isSameLogicalPage(activeUrl, url)) {
            mediaResult = fetched
            lastCompletedFetchKey = fetchKey
            if (ytVideoId != null) {
              lastFetchedYtVideoId = ytVideoId
              lastFetchedYtSessionRev = sessionRev
              lastFetchedYtHasPot = hasPotNow
            }
          }
        } finally {
          if (inFlightFetchKey == fetchKey) {
            inFlightFetchKey = null
            isFetchingMedia = false
          }
        }
      }
  }

  LaunchedEffect(currentTabId, currentLogicalPageKey, sniffedCount, sniffedRevision, ytSessionRevision, ytHasPot) {
    if (currentUrl.isBlank() || activeTab?.isHomePage == true) {
      activeFetchJob?.cancel()
      activeFetchJob = null
      inFlightFetchKey = null
      lastCompletedFetchKey = null
      lastFetchedYtVideoId = null
      lastFetchedYtSessionRev = -1
      lastFetchedYtHasPot = false
      mediaResult = null
      isFetchingMedia = false
      return@LaunchedEffect
    }
    if (BrowserTabManager.isYouTubeUrl(currentUrl) && currentYtVideoId == null) {
      mediaResult = null
      return@LaunchedEffect
    }
    val tabId = currentTabId ?: return@LaunchedEffect
    val sniffed = tabManager.getSniffedEntries(tabId)
    if (BrowserTabManager.isMediaCandidatePage(currentUrl) || sniffed.isNotEmpty() || ytSessionRevision > 0) {
      val upgradedToPot = currentYtVideoId != null && ytHasPot && !lastFetchedYtHasPot
      // On YouTube, wait slightly longer than BrowserTabManager's 400ms session debounce before
      // triggering the fallback fetch; if Play Integrity pot= just arrived, refresh promptly.
      val debounceMs =
        when {
          upgradedToPot -> 80L
          currentYtVideoId != null && ytSessionRevision == 0 -> 520L
          currentYtVideoId != null -> 120L
          else -> 250L
        }
      delay(debounceMs)
      requestMediaFetch(force = upgradedToPot)
    } else {
      mediaResult = null
    }
  }

  val exitBrowser: () -> Unit = {
    tabManager.pauseAll()
    tabManager.flushCookiesAsync()
    onClose()
  }

  BackHandler {
    if (!tabManager.goBackActive()) {
      exitBrowser()
    }
  }

  val currentDomain = remember(currentUrl) { BrowserTabManager.extractHostDomain(currentUrl) }
  val isSiteAdblockActive =
    remember(currentDomain, snapshot.settings.adblockGlobalEnabled, snapshot.settings.adblockDisabledDomains) {
      snapshot.settings.adblockGlobalEnabled &&
        (currentDomain.isEmpty() || currentDomain !in snapshot.settings.adblockDisabledDomains)
    }
  val isCurrentBookmarked =
    remember(currentUrl, snapshot.settings.favorites) {
      currentUrl.isNotBlank() &&
        snapshot.settings.favorites.any { it.url.equals(currentUrl, ignoreCase = true) }
    }

  val totalDetectedQualities =
    remember(mediaResult) {
      val r = mediaResult ?: return@remember 0
      r.adaptiveVideoStreams.size + r.progressiveStreams.size + r.adaptiveAudioStreams.size
    }

  Column(modifier = modifier.fillMaxSize()) {
    // 1. Compact Top Browser Bar (Back to Downloads | Real-time Address Bar | Brave Shield | Tabs)
    Surface(
      color = MaterialTheme.colorScheme.surface,
      tonalElevation = 2.dp,
      modifier = Modifier.fillMaxWidth().windowInsetsPadding(WindowInsets.statusBars),
    ) {
      Row(
        modifier =
          Modifier.fillMaxWidth()
            .height(spacing.topBarHeight)
            .padding(horizontal = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
      ) {
        IconButton(
          onClick = exitBrowser,
          modifier = Modifier.size(44.dp).testTag("browser_exit_to_downloads_button"),
        ) {
          Icon(
            imageVector = Icons.AutoMirrored.Filled.ArrowBack,
            contentDescription = stringResource(R.string.browser_back_to_downloads),
          )
        }

        // Real-time Address Bar Pill
        Surface(
          shape = CircleShape,
          color = MaterialTheme.colorScheme.surfaceContainerHigh,
          modifier = Modifier.weight(1f).height(36.dp),
        ) {
          Row(
            modifier = Modifier.fillMaxSize().padding(horizontal = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
          ) {
            Icon(
              imageVector =
                if (snapshot.torSocks5hEnabled) Icons.Filled.Security else Icons.Filled.Lock,
              contentDescription = null,
              tint =
                when {
                  snapshot.torSocks5hEnabled -> MaterialTheme.colorScheme.secondary
                  currentUrl.startsWith("https://") -> MaterialTheme.colorScheme.tertiary
                  else -> MaterialTheme.colorScheme.onSurfaceVariant
                },
              modifier = Modifier.size(15.dp),
            )
            Spacer(modifier = Modifier.width(6.dp))
            Box(modifier = Modifier.weight(1f), contentAlignment = Alignment.CenterStart) {
              if (addressInput.isEmpty()) {
                Text(
                  text = stringResource(R.string.browser_url_hint),
                  style = MaterialTheme.typography.bodySmall,
                  color = MaterialTheme.colorScheme.onSurfaceVariant,
                  maxLines = 1,
                  overflow = TextOverflow.Ellipsis,
                )
              }
              BasicTextField(
                value = addressInput,
                onValueChange = { addressInput = it },
                singleLine = true,
                textStyle =
                  MaterialTheme.typography.bodySmall.copy(
                    color = MaterialTheme.colorScheme.onSurface
                  ),
                cursorBrush = SolidColor(MaterialTheme.colorScheme.primary),
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Go),
                keyboardActions =
                  KeyboardActions(
                    onGo = {
                      focusManager.clearFocus()
                      tabManager.loadUrlOrSearch(addressInput)
                    }
                  ),
                modifier =
                  Modifier.fillMaxWidth()
                    .onFocusChanged { isAddressFocused = it.isFocused }
                    .testTag("browser_address_bar_input"),
              )
            }
            if (isAddressFocused && addressInput.isNotEmpty()) {
              IconButton(
                onClick = { addressInput = "" },
                modifier = Modifier.size(28.dp),
              ) {
                Icon(
                  imageVector = Icons.Filled.Close,
                  contentDescription = stringResource(R.string.action_close),
                  modifier = Modifier.size(14.dp),
                )
              }
            }
          }
        }

        // Brave-style Per-Site AdBlock Shield Toggle
        IconButton(
          onClick = {
            if (currentDomain.isNotEmpty()) {
              val nextEnabled = !isSiteAdblockActive
              viewModel.setSiteAdblock(currentDomain, nextEnabled)
              viewModel.showToast(
                if (nextEnabled) "AdBlock enabled for $currentDomain"
                else "AdBlock disabled permanently for $currentDomain"
              )
              tabManager.reloadActive()
            } else {
              val nextGlobal = !snapshot.settings.adblockGlobalEnabled
              viewModel.saveSettings(snapshot.settings.copy(adblockGlobalEnabled = nextGlobal))
            }
          },
          modifier = Modifier.size(44.dp).testTag("browser_adblock_shield_button"),
        ) {
          val blockedCount = activeTab?.blockedCount ?: 0
          BadgedBox(
            badge = {
              if (isSiteAdblockActive && blockedCount > 0) {
                Badge { Text(if (blockedCount > 99) "99+" else "$blockedCount") }
              }
            }
          ) {
            Icon(
              imageVector = if (isSiteAdblockActive) Icons.Filled.Shield else Icons.Outlined.Shield,
              contentDescription =
                stringResource(
                  if (isSiteAdblockActive) R.string.browser_shield_on_cd
                  else R.string.browser_shield_off_cd
                ),
              tint =
                if (isSiteAdblockActive) MaterialTheme.colorScheme.primary
                else MaterialTheme.colorScheme.onSurfaceVariant,
            )
          }
        }

        // Compact Tab Switcher Counter Button
        Box(
          modifier =
            Modifier.size(44.dp)
              .clip(CircleShape)
              .clickable { showTabSwitcher = true }
              .testTag("browser_tab_switcher_button"),
          contentAlignment = Alignment.Center,
        ) {
          Surface(
            shape = RoundedCornerShape(6.dp),
            color = MaterialTheme.colorScheme.surface,
            border = BorderStroke(1.6.dp, MaterialTheme.colorScheme.onSurface),
            modifier = Modifier.size(22.dp),
          ) {
            Box(contentAlignment = Alignment.Center) {
              Text(
                text = tabsState.tabs.size.coerceAtLeast(1).toString(),
                style = MaterialTheme.typography.labelSmall,
                fontWeight = FontWeight.Bold,
              )
            }
          }
        }
      }
    }

    // Loading Progress Bar
    if (activeTab?.isLoading == true && activeTab.progress in 1..99) {
      LinearProgressIndicator(
        progress = { activeTab.progress / 100f },
        modifier = Modifier.fillMaxWidth().height(2.dp),
      )
    }

    // 2. Main Browser Viewport (BrowserHomeScreen OR WebView inside scroll-at-top PullToRefreshBox)
    Box(modifier = Modifier.weight(1f).fillMaxWidth()) {
      if (activeTab == null || activeTab.isHomePage) {
        BrowserHomeScreen(
          favorites = snapshot.settings.favorites,
          orbotEnabled = snapshot.torSocks5hEnabled,
          adblockEnabled = snapshot.settings.adblockGlobalEnabled,
          adblockRulesCount = snapshot.adblockRulesLoaded,
          onOpenUrl = { url -> tabManager.loadUrlOrSearch(url) },
          onAddFavorite = viewModel::addFavorite,
          onEditFavorite = viewModel::updateFavorite,
          onRemoveFavorite = viewModel::removeFavorite,
        )
      } else {
        val pullToRefreshState = rememberPullToRefreshState()
        val activeWebView = tabManager.getActiveWebView()

        PullToRefreshBox(
          isRefreshing = isPullRefreshing,
          onRefresh = {
            if (activeWebView == null || activeWebView.scrollY == 0) {
              isPullRefreshing = true
              tabManager.reloadActive()
            }
          },
          state = pullToRefreshState,
          modifier = Modifier.fillMaxSize().testTag("browser_pull_to_refresh"),
        ) {
          AndroidView(
            factory = { ctx ->
              PullGatedWebViewContainer(ctx).apply {
                onPullDownAtTopRefresh = {
                  if (!isPullRefreshing) {
                    isPullRefreshing = true
                    tabManager.reloadActive()
                  }
                }
              }
            },
            update = { container ->
              container.attachWebView(activeWebView)
            },
            onRelease = { container ->
              container.onPullDownAtTopRefresh = null
              container.detachWebView()
            },
            modifier = Modifier.fillMaxSize().testTag("browser_webview_host"),
          )
        }
      }

      // 3. Instant Bottom-Right Circular Video/Audio Fetcher FAB
      if (activeTab != null && !activeTab.isHomePage) {
        FloatingActionButton(
          onClick = {
            showMediaSheet = true
            tabManager.rescanActiveYouTubeStreams()
            val tabId = currentTabId
            val liveTab = tabManager.state.value.activeTab
            val latestSessionRev = liveTab?.ytSessionRevision ?: ytSessionRevision
            val latestHasPot = liveTab?.ytHasPot ?: ytHasPot
            val latestKey =
              if (tabId != null && currentUrl.isNotBlank()) {
                computeFetchKey(
                  tabId = tabId,
                  logicalKey = currentLogicalPageKey,
                  sessionRev = latestSessionRev,
                  hasPot = latestHasPot,
                  isYouTubeVideo = currentYtVideoId != null,
                  sniffed = tabManager.getSniffedEntries(tabId),
                )
              } else {
                null
              }
            val hasFresherSniffedEntries =
              latestKey != null && latestKey != lastCompletedFetchKey && latestKey != inFlightFetchKey
            val needsYouTubeRefresh =
              currentYtVideoId != null &&
                (mediaResult?.videoId != currentYtVideoId ||
                  totalDetectedQualities <= 1 ||
                  (latestHasPot && !lastFetchedYtHasPot))
            if (mediaResult == null || needsYouTubeRefresh || hasFresherSniffedEntries) {
              requestMediaFetch(force = true)
            }
          },
          shape = CircleShape,
          containerColor =
            if (totalDetectedQualities > 0) MaterialTheme.colorScheme.primary
            else MaterialTheme.colorScheme.secondaryContainer,
          contentColor =
            if (totalDetectedQualities > 0) MaterialTheme.colorScheme.onPrimary
            else MaterialTheme.colorScheme.onSecondaryContainer,
          modifier =
            Modifier.align(Alignment.BottomEnd)
              .padding(16.dp)
              .size(56.dp)
              .testTag("browser_media_fetcher_fab"),
        ) {
          if (isFetchingMedia) {
            CircularProgressIndicator(
              strokeWidth = 2.5.dp,
              color = MaterialTheme.colorScheme.onSecondaryContainer,
              modifier = Modifier.size(22.dp),
            )
          } else {
            BadgedBox(
              badge = {
                if (totalDetectedQualities > 0) {
                  Badge { Text("$totalDetectedQualities") }
                }
              }
            ) {
              Icon(
                imageVector = Icons.Filled.Download,
                contentDescription = stringResource(R.string.media_fetcher_fab_cd),
              )
            }
          }
        }
      }
    }

    // 4. Compact Bottom Browser Toolbar
    Surface(
      color = MaterialTheme.colorScheme.surfaceContainer,
      tonalElevation = 2.dp,
      modifier = Modifier.fillMaxWidth().windowInsetsPadding(WindowInsets.navigationBars),
    ) {
      Row(
        modifier = Modifier.fillMaxWidth().height(48.dp).padding(horizontal = 4.dp),
        horizontalArrangement = Arrangement.SpaceEvenly,
        verticalAlignment = Alignment.CenterVertically,
      ) {
        IconButton(
          onClick = { tabManager.goBackActive() },
          enabled = activeTab != null && (!activeTab.isHomePage || activeTab.canGoBack),
          modifier = Modifier.testTag("browser_nav_back"),
        ) {
          Icon(
            imageVector = Icons.AutoMirrored.Filled.ArrowBack,
            contentDescription = stringResource(R.string.browser_nav_back),
          )
        }
        IconButton(
          onClick = { tabManager.goForwardActive() },
          enabled = activeTab?.canGoForward == true,
          modifier = Modifier.testTag("browser_nav_forward"),
        ) {
          Icon(
            imageVector = Icons.AutoMirrored.Filled.ArrowForward,
            contentDescription = stringResource(R.string.browser_nav_forward),
          )
        }
        IconButton(
          onClick = { tabManager.goHome() },
          modifier = Modifier.testTag("browser_nav_home"),
        ) {
          Icon(
            imageVector = Icons.Filled.Home,
            contentDescription = stringResource(R.string.browser_nav_home),
          )
        }
        // Compact Orbot Quick Toggle inside browser bottom bar
        Surface(
          shape = CircleShape,
          color =
            if (snapshot.torSocks5hEnabled) MaterialTheme.colorScheme.secondaryContainer
            else MaterialTheme.colorScheme.surfaceContainerHigh,
          modifier =
            Modifier.height(30.dp)
              .clip(CircleShape)
              .clickable { viewModel.setOrbotEnabled(!snapshot.torSocks5hEnabled) }
              .testTag("browser_orbot_toggle"),
        ) {
          Row(
            modifier = Modifier.padding(horizontal = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(4.dp),
          ) {
            Icon(
              imageVector = Icons.Filled.Security,
              contentDescription = stringResource(R.string.orbot_label),
              tint =
                if (snapshot.torSocks5hEnabled) MaterialTheme.colorScheme.onSecondaryContainer
                else MaterialTheme.colorScheme.onSurfaceVariant,
              modifier = Modifier.size(14.dp),
            )
            Text(
              text = if (snapshot.torSocks5hEnabled) "Tor ON" else "Tor",
              style = MaterialTheme.typography.labelSmall,
              fontWeight = FontWeight.SemiBold,
            )
          }
        }
        IconButton(
          onClick = {
            if (currentUrl.isNotBlank()) {
              if (isCurrentBookmarked) {
                viewModel.removeFavorite(currentUrl)
              } else {
                viewModel.addFavorite(activeTab?.title?.ifBlank { currentDomain } ?: currentUrl, currentUrl)
              }
            }
          },
          enabled = currentUrl.isNotBlank(),
          modifier = Modifier.testTag("browser_bookmark_button"),
        ) {
          Icon(
            imageVector = if (isCurrentBookmarked) Icons.Filled.Star else Icons.Outlined.StarBorder,
            contentDescription =
              stringResource(
                if (isCurrentBookmarked) R.string.browser_bookmark_remove
                else R.string.browser_bookmark_add
              ),
            tint =
              if (isCurrentBookmarked) MaterialTheme.colorScheme.primary
              else MaterialTheme.colorScheme.onSurfaceVariant,
          )
        }
        IconButton(
          onClick = {
            if (activeTab?.isLoading == true) tabManager.stopLoadingActive()
            else tabManager.reloadActive()
          },
          enabled = activeTab != null && !activeTab.isHomePage,
          modifier = Modifier.testTag("browser_reload_button"),
        ) {
          Icon(
            imageVector =
              if (activeTab?.isLoading == true) Icons.Filled.Close else Icons.Filled.Refresh,
            contentDescription =
              stringResource(
                if (activeTab?.isLoading == true) R.string.browser_nav_stop
                else R.string.browser_nav_reload
              ),
          )
        }
      }
    }
  }

  if (showTabSwitcher) {
    TabSwitcherSheet(
      tabs = tabsState.tabs,
      activeTabId = tabsState.activeTabId,
      onDismiss = { showTabSwitcher = false },
      onSelectTab = { id -> tabManager.selectTab(id) },
      onCloseTab = { id -> tabManager.closeTab(context, id) },
      onNewTab = { tabManager.createNewTab(context = context, initialUrl = null, select = true) },
    )
  }

  if (showMediaSheet) {
    MediaFetcherBottomSheet(
      mediaResult = mediaResult,
      isLoading = isFetchingMedia,
      onDismiss = { showMediaSheet = false },
      onRefresh = { requestMediaFetch(force = true) },
      onDownloadFormat = { suggestedFilename, originalExt, fmt: MediaStreamFormatDto ->
        onRequestNotificationPermission()
        viewModel.enqueueMediaDownload(
          format = fmt,
          suggestedFilename = suggestedFilename,
          maxConnections = snapshot.settings.defaultConnections,
          videoId = mediaResult?.videoId,
          originalExt = originalExt,
        )
      },
    )
  }
}

/**
 * Thin FrameLayout host that swaps active tab WebViews cleanly and gates downward pull-to-refresh
 * strictly when `webView.scrollY == 0` so normal vertical page scrolling is never interfered with.
 */
private class PullGatedWebViewContainer(context: android.content.Context) : FrameLayout(context) {
  private var attachedWebView: WebView? = null
  private var downY: Float = 0f
  private var trackingAtTop: Boolean = false
  private val pullTriggerPx: Float = 136f * context.resources.displayMetrics.density

  var onPullDownAtTopRefresh: (() -> Unit)? = null

  fun attachWebView(webView: WebView?) {
    if (attachedWebView === webView) return
    removeAllViews()
    attachedWebView = webView
    if (webView != null) {
      (webView.parent as? ViewGroup)?.removeView(webView)
      addView(
        webView,
        LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT),
      )
    }
  }

  fun detachWebView() {
    removeAllViews()
    attachedWebView = null
  }

  override fun dispatchTouchEvent(ev: MotionEvent): Boolean {
    val wv = attachedWebView
    if (wv != null) {
      when (ev.actionMasked) {
        MotionEvent.ACTION_DOWN -> {
          downY = ev.y
          trackingAtTop = wv.scrollY == 0
        }
        MotionEvent.ACTION_MOVE -> {
          if (wv.scrollY > 0) {
            trackingAtTop = false
          }
        }
        MotionEvent.ACTION_UP -> {
          val deltaY = ev.y - downY
          if (trackingAtTop && wv.scrollY == 0 && deltaY >= pullTriggerPx) {
            onPullDownAtTopRefresh?.invoke()
          }
          trackingAtTop = false
        }
        MotionEvent.ACTION_CANCEL -> {
          trackingAtTop = false
        }
      }
    }
    return super.dispatchTouchEvent(ev)
  }
}
