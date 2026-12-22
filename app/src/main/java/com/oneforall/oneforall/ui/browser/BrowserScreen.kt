package com.oneforall.oneforall.ui.browser

import android.app.Activity
import android.net.Uri
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.text.input.rememberTextFieldState
import androidx.compose.foundation.text.input.selectAll
import androidx.compose.foundation.text.input.setTextAndPlaceCursorAtEnd
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.oneforall.oneforall.R
import com.oneforall.oneforall.nativebridge.MediaFetchResultDto
import com.oneforall.oneforall.nativebridge.MediaStreamFormatDto
import com.oneforall.oneforall.ui.Formatters
import com.oneforall.oneforall.ui.OneForAllViewModel
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/**
 * On-demand Private Browser screen powered by Chromium Blink + V8 System WebView,
 * Brave `adblock-rust` per-site filtering, Orbot `.onion` proxy override, SPA real-time
 * address bar updates, exact top-only [SwipeRefreshLayout] pull-to-refresh, and instant
 * watch-only YouTube quality detection via Rust + embedded `yt-dlp` (`QuickJS`).
 *
 * UI chrome is decomposed into scoped composables (`BrowserChromeComponents.kt`) so
 * address-bar/progress/badge state updates never recompose the live `WebView`.
 */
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
  val coroutineScope = rememberCoroutineScope()

  val snapshot by viewModel.snapshot.collectAsStateWithLifecycle()
  val browserYouTubeState by viewModel.browserYouTubeState.collectAsStateWithLifecycle()
  val fabBadgeState by viewModel.browserFabBadgeState.collectAsStateWithLifecycle()
  val tabManager = remember { viewModel.getOrCreateBrowserTabManager() }
  val tabsState by tabManager.state.collectAsStateWithLifecycle()
  val activeTab = tabsState.activeTab

  var showTabSwitcher by remember { mutableStateOf(false) }
  var showMediaSheet by remember { mutableStateOf(false) }
  var genericMediaResult by remember { mutableStateOf<MediaFetchResultDto?>(null) }
  var isFetchingGenericMedia by remember { mutableStateOf(false) }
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

  // Select-All-On-Focus Address Bar synced with active tab URL
  val activeTabUrl = activeTab?.url.orEmpty()
  val addressFieldState = rememberTextFieldState(initialText = activeTabUrl)
  var isAddressBarFocused by remember { mutableStateOf(false) }
  var pendingSelectAllOnTapUp by remember { mutableStateOf(false) }
  val addressFocusRequester = remember { FocusRequester() }

  LaunchedEffect(activeTab?.id, activeTabUrl) {
    if (!isAddressBarFocused && addressFieldState.text.toString() != activeTabUrl) {
      addressFieldState.setTextAndPlaceCursorAtEnd(activeTabUrl)
    }
  }

  LaunchedEffect(pendingSelectAllOnTapUp) {
    if (pendingSelectAllOnTapUp) {
      val targetText = addressFieldState.text.toString()
      val selJob =
        launch {
          snapshotFlow { addressFieldState.selection to addressFieldState.text.toString() }
            .collect { (sel, txt) ->
              if (pendingSelectAllOnTapUp && txt == targetText && txt.isNotEmpty()) {
                if (sel.start != 0 || sel.end != txt.length) {
                  pendingSelectAllOnTapUp = false
                  addressFieldState.edit { selectAll() }
                }
              } else if (txt != targetText) {
                pendingSelectAllOnTapUp = false
              }
            }
        }
      delay(220L)
      selJob.cancel()
      pendingSelectAllOnTapUp = false
    }
  }

  // Stop pull-to-refresh spinner smoothly once page finishes loading
  LaunchedEffect(activeTab?.isLoading) {
    if (activeTab?.isLoading == false && isPullRefreshing) {
      delay(150L)
      isPullRefreshing = false
    }
  }

  val currentTabId = activeTab?.id
  val currentUrl = activeTab?.url.orEmpty()
  val currentYtVideoId =
    remember(currentUrl) {
      if (BrowserTabManager.isWatchOrShortsVideoUrl(currentUrl)) {
        BrowserTabManager.extractYouTubeVideoId(currentUrl)
      } else {
        null
      }
    }
  val activeYouTubeVideoId = if (activeTab?.isHomePage != true) currentYtVideoId else null
  val isYouTubeVideoPage = activeYouTubeVideoId != null
  val sniffedCount = activeTab?.sniffedMediaCount ?: 0
  val sniffedRevision = activeTab?.sniffedRevision ?: 0
  var genericFetchJob by remember { mutableStateOf<Job?>(null) }

  LaunchedEffect(currentTabId, currentUrl.substringBefore('#')) {
    genericFetchJob?.cancel()
    genericFetchJob = null
    genericMediaResult = null
    isFetchingGenericMedia = false
  }

  fun requestGenericMediaFetch(force: Boolean = false) {
    val tab = activeTab ?: return
    if (currentUrl.isBlank() || tab.isHomePage || isYouTubeVideoPage) return
    val tabId = tab.id
    val sniffed = tabManager.getSniffedEntries(tabId)
    if (!force && sniffed.isEmpty()) return

    genericFetchJob?.cancel()
    isFetchingGenericMedia = true
    genericFetchJob =
      coroutineScope.launch {
        try {
          val fetched = viewModel.fetchMediaFormats(currentUrl, sniffed)
          val liveUrl = tabManager.state.value.activeTab?.url.orEmpty()
          if (BrowserTabManager.isSameLogicalPage(liveUrl, currentUrl)) {
            genericMediaResult = fetched
            if (fetched != null) {
              viewModel.updateFabBadgeFromMediaResult(tabId, currentUrl, fetched)
            }
          }
        } finally {
          isFetchingGenericMedia = false
        }
      }
  }

  LaunchedEffect(currentTabId, currentUrl, sniffedCount, sniffedRevision) {
    if (isYouTubeVideoPage || currentUrl.isBlank() || activeTab?.isHomePage == true) return@LaunchedEffect
    if (sniffedCount > 0) {
      delay(250L)
      requestGenericMediaFetch(force = false)
    }
  }

  val activeYouTubeState =
    browserYouTubeState.takeIf { isYouTubeVideoPage && it.videoId == currentYtVideoId }

  val activeMediaResult: MediaFetchResultDto? =
    if (isYouTubeVideoPage) {
      activeYouTubeState?.mediaResult
    } else {
      genericMediaResult
    }

  val activeErrorMessage: String? =
    if (isYouTubeVideoPage) {
      activeYouTubeState?.errorMessage ?: activeYouTubeState?.mediaResult?.error
    } else {
      genericMediaResult?.error
    }

  val isDetectingActiveMedia: Boolean =
    if (isYouTubeVideoPage) {
      activeYouTubeState?.isDetecting == true
    } else {
      isFetchingGenericMedia
    }

  val totalDetectedQualities =
    remember(activeMediaResult) {
      val r = activeMediaResult ?: return@remember 0
      r.adaptiveVideoStreams.size + r.progressiveStreams.size + r.adaptiveAudioStreams.size
    }

  val activeBadge =
    fabBadgeState.takeIf { badge ->
      activeTab != null &&
        !activeTab.isHomePage &&
        (badge.tabId == null || badge.tabId == currentTabId) &&
        (badge.pageUrl.isEmpty() || BrowserTabManager.isSameLogicalPage(badge.pageUrl, currentUrl))
    }
  val detectedFileExtension =
    Formatters.normalizeDotExtension(activeBadge?.detectedFileExtension)
      ?: activeBadge?.directProbeResult?.let { probe ->
        Formatters.normalizeDotExtension(probe.extension)
          ?: Formatters.normalizeDotExtension(
            Formatters.splitFilenameAndExtension(probe.filename).second
          )
      }
      ?: Formatters.normalizeDotExtension(activeMediaResult?.extension)
  val detectedFileSizeText = activeBadge?.detectedFileSizeText?.takeIf { it.isNotBlank() }
  val hasDetectedDownload =
    totalDetectedQualities > 0 || detectedFileExtension != null || detectedFileSizeText != null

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

  val openDownloadSheet: () -> Unit = {
    showMediaSheet = true
    if (activeYouTubeVideoId != null) {
      if (activeMediaResult == null && !isDetectingActiveMedia) {
        viewModel.onBrowserYouTubeUrlChanged(
          youtubeUrl = "https://www.youtube.com/watch?v=$activeYouTubeVideoId",
          videoId = activeYouTubeVideoId,
          forceRefresh = true,
        )
      }
    } else if (
      genericMediaResult == null &&
        !isFetchingGenericMedia &&
        activeBadge?.directProbeResult?.ok != true
    ) {
      requestGenericMediaFetch(force = true)
    }
  }

  Column(modifier = modifier.fillMaxSize()) {
    BrowserTopAddressBar(
      addressFieldState = addressFieldState,
      activeTabUrl = activeTabUrl,
      isLoading = activeTab?.isLoading == true,
      loadProgress = activeTab?.progress ?: 0,
      tabCount = tabsState.tabs.size,
      blockedCount = activeTab?.blockedCount ?: 0,
      torEnabled = snapshot.torSocks5hEnabled,
      isSiteAdblockActive = isSiteAdblockActive,
      isAddressBarFocused = isAddressBarFocused,
      addressFocusRequester = addressFocusRequester,
      onExitBrowser = exitBrowser,
      onFocusChanged = { focused ->
        if (focused && !isAddressBarFocused) {
          isAddressBarFocused = true
          pendingSelectAllOnTapUp = true
          addressFieldState.edit {
            replace(0, length, activeTabUrl)
            selectAll()
          }
        } else if (!focused && isAddressBarFocused) {
          isAddressBarFocused = false
          pendingSelectAllOnTapUp = false
        }
      },
      onSubmitAddress = {
        val queryToSubmit = addressFieldState.text.toString().trim()
        isAddressBarFocused = false
        pendingSelectAllOnTapUp = false
        focusManager.clearFocus()
        if (queryToSubmit.isNotEmpty()) {
          tabManager.loadUrlOrSearch(queryToSubmit)
        }
      },
      onClearAddress = { pendingSelectAllOnTapUp = false },
      onToggleAdblock = {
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
      onOpenTabSwitcher = { showTabSwitcher = true },
    )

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
        val activeWebView = tabManager.getActiveWebView()
        BrowserWebViewHost(
          activeWebView = activeWebView,
          isRefreshing = isPullRefreshing,
          onRefresh = {
            if (activeWebView == null || activeWebView.canStartPullRefreshNow()) {
              isPullRefreshing = true
              tabManager.reloadActive()
            } else {
              isPullRefreshing = false
            }
          },
        )
      }

      BrowserFloatingDownloadPill(
        visible = activeTab != null && !activeTab.isHomePage,
        isYouTubeVideoPage = isYouTubeVideoPage,
        isProbingAny = isDetectingActiveMedia || activeBadge?.isProbingDirectFile == true,
        hasDetectedDownload = hasDetectedDownload,
        totalDetectedQualities = totalDetectedQualities,
        detectedFileExtension = detectedFileExtension,
        detectedFileSizeText = detectedFileSizeText,
        onOpenSheet = openDownloadSheet,
        modifier = Modifier.align(Alignment.BottomEnd),
      )
    }

    BrowserBottomNavBar(
      canGoBack = activeTab != null && (!activeTab.isHomePage || activeTab.canGoBack),
      canGoForward = activeTab?.canGoForward == true,
      canReload = activeTab != null && !activeTab.isHomePage,
      canBookmark = currentUrl.isNotBlank(),
      isLoading = activeTab?.isLoading == true,
      isBookmarked = isCurrentBookmarked,
      torEnabled = snapshot.torSocks5hEnabled,
      onGoBack = { tabManager.goBackActive() },
      onGoForward = { tabManager.goForwardActive() },
      onGoHome = { tabManager.goHome() },
      onToggleOrbot = { viewModel.setOrbotEnabled(!snapshot.torSocks5hEnabled) },
      onToggleBookmark = {
        if (currentUrl.isNotBlank()) {
          if (isCurrentBookmarked) {
            viewModel.removeFavorite(currentUrl)
          } else {
            viewModel.addFavorite(
              activeTab?.title?.ifBlank { currentDomain } ?: currentUrl,
              currentUrl,
            )
          }
        }
      },
      onReloadOrStop = {
        if (activeTab?.isLoading == true) tabManager.stopLoadingActive()
        else tabManager.reloadActive()
      },
    )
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
      mediaResult = activeMediaResult,
      isLoading = isDetectingActiveMedia || activeBadge?.isProbingDirectFile == true,
      isYouTubePage = isYouTubeVideoPage,
      errorMessage = activeErrorMessage,
      onDismiss = { showMediaSheet = false },
      onRefresh = {
        if (activeYouTubeVideoId != null) {
          viewModel.onBrowserYouTubeUrlChanged(
            youtubeUrl = "https://www.youtube.com/watch?v=$activeYouTubeVideoId",
            videoId = activeYouTubeVideoId,
            forceRefresh = true,
          )
        } else {
          requestGenericMediaFetch(force = true)
        }
      },
      onDownloadFormat = { suggestedFilename, originalExt, fmt: MediaStreamFormatDto ->
        onRequestNotificationPermission()
        viewModel.enqueueMediaDownload(
          format = fmt,
          suggestedFilename = suggestedFilename,
          maxConnections =
            if (isYouTubeVideoPage) 16
            else snapshot.settings.defaultConnections.takeIf { it > 0 } ?: 16,
          videoId = activeMediaResult?.videoId ?: activeYouTubeVideoId,
          originalExt = originalExt,
        )
      },
      directFileProbe = activeBadge?.directProbeResult,
      onFormatSelected = { fmt ->
        viewModel.onBrowserMediaFormatSelected(currentTabId, currentUrl, fmt)
      },
      onDownloadDirectFile = { probe, finalName ->
        onRequestNotificationPermission()
        viewModel.enqueueDownload(
          url = probe.resolvedUrl.ifBlank { currentUrl },
          fileName = finalName,
          maxConnections = snapshot.settings.defaultConnections,
          customHeaders = activeBadge?.directDownloadHeaders.orEmpty(),
          originalExt = probe.extension,
          mimeType = probe.mimeType,
          knownTotalBytes = probe.totalBytes.takeIf { it > 0L },
          knownSupportsRange = probe.supportsRange,
        )
      },
    )
  }
}
