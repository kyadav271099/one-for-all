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
import androidx.compose.foundation.text.input.TextFieldState
import androidx.compose.foundation.text.input.rememberTextFieldState
import androidx.compose.foundation.text.input.selectAll
import androidx.compose.foundation.text.input.setTextAndPlaceCursorAtEnd
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.zIndex
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.oneforall.oneforall.R
import com.oneforall.oneforall.nativebridge.AppSettingsDto
import com.oneforall.oneforall.nativebridge.BrowserFavoriteDto
import com.oneforall.oneforall.nativebridge.MediaFetchResultDto
import com.oneforall.oneforall.nativebridge.MediaStreamFormatDto
import com.oneforall.oneforall.nativebridge.UrlProbeResultDto
import com.oneforall.oneforall.ui.BrowserChromeSlice
import com.oneforall.oneforall.ui.BrowserFabBadgeUiState
import com.oneforall.oneforall.ui.BrowserYouTubeUiState
import com.oneforall.oneforall.ui.Formatters
import com.oneforall.oneforall.ui.MediaSheetSlice
import com.oneforall.oneforall.ui.OneForAllViewModel
import java.util.Locale
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

private data class PendingWebViewDownload(
  val probe: UrlProbeResultDto,
  val headers: Map<String, String>,
)

/**
 * On-demand Private Browser screen powered by Chromium Blink + V8 System WebView.
 *
 * Decomposed into isolated, state-scoped hosts (`BrowserTopBarHost`, `BrowserWebViewStage`,
 * `BraveDownloadStartedBannerHost`, `BrowserDownloadPillHost`, `BrowserBottomBarHost`,
 * `BrowserTabSwitcherSheet`, `BrowserMediaSheetHost`) so:
 * - Banner visibility, download progress, and address-bar typing NEVER recompose `BrowserWebViewHost`.
 * - Each composable compiles quickly under ART JIT (eliminating the ~7 MB compilation spike).
 * - `BrowserWebViewHost` stays mounted stably with `alpha(0f)` + `zIndex` + JS media pause on
 *   Home/tab transitions (no mid-frame `onPause()` / `View.GONE`) so Chromium Viz never emits
 *   `SharedImageManager::ProduceSkia` mailbox errors.
 */
@Composable
fun BrowserScreen(
  viewModel: OneForAllViewModel,
  onRequestNotificationPermission: () -> Unit,
  onClose: () -> Unit,
  onOpenDownloads: () -> Unit = onClose,
  isVisible: Boolean = true,
  modifier: Modifier = Modifier,
) {
  val context = LocalContext.current
  val lifecycleOwner = LocalLifecycleOwner.current
  val coroutineScope = rememberCoroutineScope()

  val browserSettings by viewModel.browserSettingsSlice.collectAsStateWithLifecycle()
  val tabManager = remember { viewModel.getOrCreateBrowserTabManager() }
  val tabsState by tabManager.state.collectAsStateWithLifecycle()
  val activeTab = tabsState.activeTab

  var showTabSwitcher by remember { mutableStateOf(false) }
  var showMediaSheet by remember { mutableStateOf(false) }
  var pendingWebViewDownload by remember { mutableStateOf<PendingWebViewDownload?>(null) }
  var genericMediaResult by remember { mutableStateOf<MediaFetchResultDto?>(null) }
  var isFetchingGenericMedia by remember { mutableStateOf(false) }
  var isPullRefreshing by remember { mutableStateOf(false) }
  var genericFetchJob by remember { mutableStateOf<Job?>(null) }

  val currentTabId = activeTab?.id
  val currentUrl = activeTab?.url.orEmpty()
  val isHomePage = activeTab == null || activeTab.isHomePage
  val currentYtVideoId =
    remember(currentUrl) {
      if (BrowserTabManager.isWatchOrShortsVideoUrl(currentUrl)) {
        BrowserTabManager.extractYouTubeVideoId(currentUrl)
      } else {
        null
      }
    }
  val activeYouTubeVideoId = if (!isHomePage) currentYtVideoId else null
  val isYouTubeVideoPage = activeYouTubeVideoId != null

  BrowserFileChooserAndLifecycleEffect(
    tabManager = tabManager,
    lifecycleOwner = lifecycleOwner,
    viewModel = viewModel,
    defaultConnections = browserSettings.settings.defaultConnections,
    settings = browserSettings.settings,
    initialized = tabsState.initialized,
    isVisible = isVisible,
    onRequestNotificationPermission = onRequestNotificationPermission,
    onWebViewDownloadTriggered = { url, fileName, headers, mimeType, contentLength ->
      val (baseName, dotExt) = Formatters.splitFilenameAndExtension(fileName.orEmpty())
      val ext = dotExt.trimStart('.').lowercase(Locale.US)
      val safeName = fileName?.takeIf { it.isNotBlank() } ?: "download"
      pendingWebViewDownload =
        PendingWebViewDownload(
          probe =
            UrlProbeResultDto(
              ok = true,
              isMediaPage = false,
              title = safeName,
              filename = safeName,
              baseName = baseName.ifBlank { safeName },
              extension = ext,
              mimeType = mimeType.orEmpty(),
              totalBytes = contentLength.coerceAtLeast(0L),
              supportsRange = true,
              resolvedUrl = url,
            ),
          headers = headers,
        )
      showMediaSheet = true
    },
  )

  // Toggle WebView visibility & pause cleanly when switching between Browser, Downloads, and Home
  // while keeping AndroidView mounted to prevent `SharedImageManager::ProduceSkia` mailbox errors.
  LaunchedEffect(tabsState.initialized, isVisible, currentTabId, isHomePage) {
    if (!tabsState.initialized) return@LaunchedEffect
    if (!isVisible) {
      showTabSwitcher = false
      showMediaSheet = false
      tabManager.pauseAll()
      tabManager.flushCookiesAsync()
    } else if (isHomePage) {
      tabManager.pauseActiveForHome()
    } else {
      tabManager.resumeActive()
    }
  }

  LaunchedEffect(activeTab?.isLoading) {
    if (activeTab?.isLoading == false && isPullRefreshing) {
      delay(150L)
      isPullRefreshing = false
    }
  }

  LaunchedEffect(currentTabId, currentUrl.substringBefore('#')) {
    genericFetchJob?.cancel()
    genericFetchJob = null
    genericMediaResult = null
    pendingWebViewDownload = null
    isFetchingGenericMedia = false
  }

  val requestGenericMediaFetch: (Boolean) -> Unit = { force ->
    val tab = activeTab
    if (tab != null && currentUrl.isNotBlank() && !tab.isHomePage && !isYouTubeVideoPage) {
      val tabId = tab.id
      val (tabReferer, tabUa) = tabManager.getActiveTabContext()
      val effectiveReferer = tabReferer.ifBlank { currentUrl }
      val rawSniffed = tabManager.getSniffedEntries(tabId)
      if (force || rawSniffed.isNotEmpty()) {
        genericFetchJob?.cancel()
        isFetchingGenericMedia = true
        genericFetchJob =
          coroutineScope.launch {
            try {
              val enrichedSniffed =
                if (rawSniffed.isEmpty()) {
                  emptyList()
                } else {
                  withContext(Dispatchers.IO) {
                    rawSniffed.map { entry ->
                      val resolvedCookie =
                        entry.cookie?.takeIf { it.isNotBlank() }
                          ?: tabManager.getCookiesForUrl(entry.url).takeIf { it.isNotBlank() }
                      val resolvedReferer = entry.referer?.takeIf { it.isNotBlank() } ?: effectiveReferer
                      val resolvedUa = entry.userAgent?.takeIf { it.isNotBlank() } ?: tabUa.takeIf { it.isNotBlank() }
                      entry.copy(
                        cookie = resolvedCookie,
                        referer = resolvedReferer,
                        origin = entry.origin?.takeIf { it.isNotBlank() },
                        userAgent = resolvedUa,
                      )
                    }
                  }
                }
              val fetched = viewModel.fetchMediaFormats(currentUrl, enrichedSniffed)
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
    }
  }

  val sniffedCount = activeTab?.sniffedMediaCount ?: 0
  val sniffedRevision = activeTab?.sniffedRevision ?: 0
  val universalRevision = activeTab?.universalAssetsRevision ?: 0
  LaunchedEffect(currentTabId, currentUrl, sniffedCount, sniffedRevision) {
    if (!isYouTubeVideoPage && currentUrl.isNotBlank() && !isHomePage && sniffedCount > 0) {
      delay(250L)
      requestGenericMediaFetch(false)
    }
  }
  LaunchedEffect(currentTabId, universalRevision, isYouTubeVideoPage) {
    if (!isYouTubeVideoPage && currentTabId != null && !isHomePage) {
      viewModel.refreshUniversalBrowserAssets(currentTabId)
    }
  }
  LaunchedEffect(
    currentTabId,
    currentUrl,
    activeTab?.title,
    isHomePage,
    activeTab?.isLoading,
    activeTab?.progress,
    activeTab?.canGoBack,
    activeTab?.canGoForward,
    tabsState.tabs.size,
    activeTab?.blockedCount,
    browserSettings.torSocks5hEnabled,
  ) {
    viewModel.updateBrowserChromeSlice(
      BrowserChromeSlice(
        activeTabId = currentTabId,
        activeUrl = currentUrl,
        activeTitle = activeTab?.title.orEmpty(),
        isHomePage = isHomePage,
        isLoading = activeTab?.isLoading == true,
        progress = activeTab?.progress ?: 0,
        canGoBack = activeTab?.canGoBack == true,
        canGoForward = activeTab?.canGoForward == true,
        tabCount = tabsState.tabs.size.coerceAtLeast(1),
        blockedCount = activeTab?.blockedCount ?: 0,
        torEnabled = browserSettings.torSocks5hEnabled,
      )
    )
  }
  LaunchedEffect(activeTab?.universalAssetsCount, activeTab?.sniffedMediaCount, isHomePage) {
    val badgeCount =
      if (isHomePage) 0
      else activeTab.universalAssetsCount.coerceAtLeast(activeTab.sniffedMediaCount)
    viewModel.updateBrowserFabBadgeCount(badgeCount)
  }
  LaunchedEffect(
    showMediaSheet,
    showTabSwitcher,
    isYouTubeVideoPage,
    isFetchingGenericMedia,
    pendingWebViewDownload != null,
  ) {
    viewModel.updateMediaSheetSlice(
      MediaSheetSlice(
        isVisible = showMediaSheet,
        isTabSwitcherVisible = showTabSwitcher,
        isYouTubePage = isYouTubeVideoPage,
        isFetchingGenericMedia = isFetchingGenericMedia,
        hasPendingWebViewDownload = pendingWebViewDownload != null,
      )
    )
  }

  val latestOnClose by rememberUpdatedState(onClose)
  val latestOnOpenDownloads by rememberUpdatedState(onOpenDownloads)
  val exitBrowser: () -> Unit =
    remember(tabManager) {
      {
        showTabSwitcher = false
        showMediaSheet = false
        tabManager.pauseAll()
        tabManager.flushCookiesAsync()
        latestOnClose()
      }
    }
  val navigateToDownloads: () -> Unit =
    remember(tabManager) {
      {
        showTabSwitcher = false
        showMediaSheet = false
        tabManager.pauseAll()
        tabManager.flushCookiesAsync()
        latestOnOpenDownloads()
      }
    }

  BackHandler(enabled = isVisible) {
    if (!tabManager.goBackActive()) {
      exitBrowser()
    }
  }

  val activeWebView = tabManager.getActiveWebView()

  Box(modifier = modifier.fillMaxSize()) {
    Column(modifier = Modifier.fillMaxSize()) {
      BrowserAddressBar(
        activeTab = activeTab,
        tabCount = tabsState.tabs.size,
        settings = browserSettings.settings,
        torEnabled = browserSettings.torSocks5hEnabled,
        viewModel = viewModel,
        tabManager = tabManager,
        onExitBrowser = exitBrowser,
        onOpenTabSwitcher = remember { { showTabSwitcher = true } },
      )

      BrowserWebViewContainer(
        activeWebView = activeWebView,
        isVisible = isVisible,
        isHomePage = isHomePage,
        isPullRefreshing = isPullRefreshing,
        favorites = browserSettings.settings.favorites,
        orbotEnabled = browserSettings.torSocks5hEnabled,
        adblockEnabled = browserSettings.settings.adblockGlobalEnabled,
        adblockRulesCount = browserSettings.adblockRulesLoaded,
        activeTab = activeTab,
        currentTabId = currentTabId,
        currentUrl = currentUrl,
        currentYtVideoId = currentYtVideoId,
        activeYouTubeVideoId = activeYouTubeVideoId,
        isYouTubeVideoPage = isYouTubeVideoPage,
        genericMediaResult = genericMediaResult,
        isFetchingGenericMedia = isFetchingGenericMedia,
        viewModel = viewModel,
        tabManager = tabManager,
        onSetPullRefreshing = { isPullRefreshing = it },
        onViewDownloads = navigateToDownloads,
        onOpenMediaSheet = {
          pendingWebViewDownload = null
          showMediaSheet = true
          if (activeYouTubeVideoId != null) {
            val yt = viewModel.browserYouTubeState.value
            val hasCurrentResult = yt.videoId == activeYouTubeVideoId && yt.mediaResult != null
            if (!hasCurrentResult && !yt.isDetecting) {
              viewModel.onBrowserYouTubeUrlChanged(
                youtubeUrl = "https://www.youtube.com/watch?v=$activeYouTubeVideoId",
                videoId = activeYouTubeVideoId,
                forceRefresh = true,
              )
            }
          } else if (genericMediaResult == null && !isFetchingGenericMedia) {
            if (currentTabId != null) {
              viewModel.refreshUniversalBrowserAssets(currentTabId)
            }
            val badge = viewModel.browserFabBadgeState.value
            if (badge.directProbeResult?.ok != true && (activeTab?.universalAssetsCount ?: 0) == 0) {
              requestGenericMediaFetch(true)
            }
          }
        },
        modifier = Modifier.weight(1f).fillMaxWidth(),
      )

      BrowserBottomBarHost(
        activeTab = activeTab,
        favorites = browserSettings.settings.favorites,
        torEnabled = browserSettings.torSocks5hEnabled,
        viewModel = viewModel,
        tabManager = tabManager,
      )
    }

    if (isVisible && showTabSwitcher) {
      BrowserTabSwitcherSheet(
        tabs = tabsState.tabs,
        activeTabId = tabsState.activeTabId,
        onDismiss = remember { { showTabSwitcher = false } },
        onSelectTab = remember(tabManager) { { id -> tabManager.selectTab(id) } },
        onCloseTab = remember(tabManager, context) { { id -> tabManager.closeTab(context, id) } },
        onNewTab = remember(tabManager, context) { { tabManager.createNewTab(context = context, initialUrl = null, select = true) } },
      )
    }

    if (isVisible && showMediaSheet) {
      BrowserDownloadSheet(
        viewModel = viewModel,
        tabManager = tabManager,
        currentTabId = currentTabId,
        currentUrl = currentUrl,
        currentYtVideoId = currentYtVideoId,
        activeYouTubeVideoId = activeYouTubeVideoId,
        isYouTubeVideoPage = isYouTubeVideoPage,
        sniffedRevision = activeTab?.sniffedRevision ?: 0,
        genericMediaResult = genericMediaResult,
        isFetchingGenericMedia = isFetchingGenericMedia,
        pendingWebViewDownload = pendingWebViewDownload,
        defaultConnections = browserSettings.settings.defaultConnections,
        torEnabled = browserSettings.torSocks5hEnabled,
        onDismiss = {
          showMediaSheet = false
          pendingWebViewDownload = null
        },
        onRefreshGeneric = {
          pendingWebViewDownload = null
          requestGenericMediaFetch(true)
        },
        onRequestNotificationPermission = onRequestNotificationPermission,
      )
    }
  }
}

@Composable
private fun BrowserAddressBar(
  activeTab: BrowserTabState?,
  tabCount: Int,
  settings: AppSettingsDto,
  torEnabled: Boolean,
  viewModel: OneForAllViewModel,
  tabManager: BrowserTabManager,
  onExitBrowser: () -> Unit,
  onOpenTabSwitcher: () -> Unit,
) {
  BrowserTopBarHost(
    activeTab = activeTab,
    tabCount = tabCount,
    settings = settings,
    torEnabled = torEnabled,
    viewModel = viewModel,
    tabManager = tabManager,
    onExitBrowser = onExitBrowser,
    onOpenTabSwitcher = onOpenTabSwitcher,
  )
}

@Composable
private fun BrowserWebViewContainer(
  activeWebView: OneForAllWebView?,
  isVisible: Boolean,
  isHomePage: Boolean,
  isPullRefreshing: Boolean,
  favorites: List<BrowserFavoriteDto>,
  orbotEnabled: Boolean,
  adblockEnabled: Boolean,
  adblockRulesCount: Int,
  activeTab: BrowserTabState?,
  currentTabId: String?,
  currentUrl: String,
  currentYtVideoId: String?,
  activeYouTubeVideoId: String?,
  isYouTubeVideoPage: Boolean,
  genericMediaResult: MediaFetchResultDto?,
  isFetchingGenericMedia: Boolean,
  viewModel: OneForAllViewModel,
  tabManager: BrowserTabManager,
  onSetPullRefreshing: (Boolean) -> Unit,
  onViewDownloads: () -> Unit,
  onOpenMediaSheet: () -> Unit,
  modifier: Modifier = Modifier,
) {
  Box(modifier = modifier) {
    BrowserWebViewStage(
      activeWebView = activeWebView,
      isScreenVisible = isVisible,
      isHomePage = isHomePage,
      isRefreshing = isPullRefreshing,
      favorites = favorites,
      orbotEnabled = orbotEnabled,
      adblockEnabled = adblockEnabled,
      adblockRulesCount = adblockRulesCount,
      onRefresh = {
        if (activeWebView == null || activeWebView.canStartPullRefreshNow()) {
          onSetPullRefreshing(true)
          tabManager.reloadActive()
        } else {
          onSetPullRefreshing(false)
        }
      },
      onOpenUrl = { url -> tabManager.loadUrlOrSearch(url) },
      onAddFavorite = viewModel::addFavorite,
      onEditFavorite = viewModel::updateFavorite,
      onRemoveFavorite = viewModel::removeFavorite,
    )

    BraveDownloadStartedBannerHost(
      viewModel = viewModel,
      onViewDownloads = onViewDownloads,
      modifier = Modifier.align(Alignment.TopCenter),
    )

    BrowserMediaFabOverlay(
      viewModel = viewModel,
      visible = activeTab != null && !activeTab.isHomePage,
      currentTabId = currentTabId,
      currentUrl = currentUrl,
      currentYtVideoId = currentYtVideoId,
      isYouTubeVideoPage = isYouTubeVideoPage,
      universalAssetsCount = activeTab?.universalAssetsCount ?: 0,
      genericMediaResult = genericMediaResult,
      isFetchingGenericMedia = isFetchingGenericMedia,
      torEnabled = orbotEnabled,
      onOpenSheet = onOpenMediaSheet,
      modifier = Modifier.align(Alignment.BottomEnd),
    )
  }
}

@Composable
private fun BrowserMediaFabOverlay(
  viewModel: OneForAllViewModel,
  visible: Boolean,
  currentTabId: String?,
  currentUrl: String,
  currentYtVideoId: String?,
  isYouTubeVideoPage: Boolean,
  universalAssetsCount: Int,
  genericMediaResult: MediaFetchResultDto?,
  isFetchingGenericMedia: Boolean,
  torEnabled: Boolean,
  onOpenSheet: () -> Unit,
  modifier: Modifier = Modifier,
) {
  BrowserDownloadPillHost(
    viewModel = viewModel,
    visible = visible,
    currentTabId = currentTabId,
    currentUrl = currentUrl,
    currentYtVideoId = currentYtVideoId,
    isYouTubeVideoPage = isYouTubeVideoPage,
    universalAssetsCount = universalAssetsCount,
    genericMediaResult = genericMediaResult,
    isFetchingGenericMedia = isFetchingGenericMedia,
    torEnabled = torEnabled,
    onOpenSheet = onOpenSheet,
    modifier = modifier,
  )
}

@Composable
private fun BrowserDownloadSheet(
  viewModel: OneForAllViewModel,
  tabManager: BrowserTabManager,
  currentTabId: String?,
  currentUrl: String,
  currentYtVideoId: String?,
  activeYouTubeVideoId: String?,
  isYouTubeVideoPage: Boolean,
  sniffedRevision: Int,
  genericMediaResult: MediaFetchResultDto?,
  isFetchingGenericMedia: Boolean,
  pendingWebViewDownload: PendingWebViewDownload?,
  defaultConnections: Int,
  torEnabled: Boolean,
  onDismiss: () -> Unit,
  onRefreshGeneric: () -> Unit,
  onRequestNotificationPermission: () -> Unit,
) {
  BrowserMediaSheetHost(
    viewModel = viewModel,
    tabManager = tabManager,
    currentTabId = currentTabId,
    currentUrl = currentUrl,
    currentYtVideoId = currentYtVideoId,
    activeYouTubeVideoId = activeYouTubeVideoId,
    isYouTubeVideoPage = isYouTubeVideoPage,
    sniffedRevision = sniffedRevision,
    genericMediaResult = genericMediaResult,
    isFetchingGenericMedia = isFetchingGenericMedia,
    pendingWebViewDownload = pendingWebViewDownload,
    defaultConnections = defaultConnections,
    torEnabled = torEnabled,
    onDismiss = onDismiss,
    onRefreshGeneric = onRefreshGeneric,
    onRequestNotificationPermission = onRequestNotificationPermission,
  )
}

@Composable
private fun BrowserFileChooserAndLifecycleEffect(
  tabManager: BrowserTabManager,
  lifecycleOwner: androidx.lifecycle.LifecycleOwner,
  viewModel: OneForAllViewModel,
  defaultConnections: Int,
  settings: AppSettingsDto,
  initialized: Boolean,
  isVisible: Boolean,
  onRequestNotificationPermission: () -> Unit,
  onWebViewDownloadTriggered: (
    url: String,
    fileName: String?,
    headers: Map<String, String>,
    mimeType: String?,
    contentLength: Long,
  ) -> Unit,
) {
  val context = LocalContext.current
  val currentIsVisible by rememberUpdatedState(isVisible)
  val currentDownloadHandler by rememberUpdatedState(onWebViewDownloadTriggered)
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

  LaunchedEffect(Unit) {
    tabManager.ensureInitialized(context, settings)
  }

  LaunchedEffect(settings, initialized) {
    if (initialized) {
      tabManager.syncSettings(settings)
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
            maxConnections = defaultConnections.takeIf { it > 0 } ?: 16,
            customHeaders = headers,
            fromBrowser = true,
          )
        }

        override fun onWebViewDownloadTriggered(
          url: String,
          fileName: String?,
          headers: Map<String, String>,
          mimeType: String?,
          contentLength: Long,
        ) {
          currentDownloadHandler(url, fileName, headers, mimeType, contentLength)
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
        Lifecycle.Event.ON_PAUSE -> tabManager.pauseAll()
        Lifecycle.Event.ON_STOP -> {
          tabManager.pauseForBackground()
          tabManager.flushCookiesAsync()
        }
        Lifecycle.Event.ON_RESUME -> {
          if (currentIsVisible) {
            tabManager.resumeActive()
          }
        }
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
}

@Composable
private fun BrowserTopBarHost(
  activeTab: BrowserTabState?,
  tabCount: Int,
  settings: AppSettingsDto,
  torEnabled: Boolean,
  viewModel: OneForAllViewModel,
  tabManager: BrowserTabManager,
  onExitBrowser: () -> Unit,
  onOpenTabSwitcher: () -> Unit,
) {
  val focusManager = LocalFocusManager.current
  val activeTabUrl = activeTab?.url.orEmpty()
  val addressFieldState: TextFieldState = rememberTextFieldState(initialText = activeTabUrl)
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

  val currentDomain = remember(activeTabUrl) { BrowserTabManager.extractHostDomain(activeTabUrl) }
  val isSiteAdblockActive =
    remember(currentDomain, settings.adblockGlobalEnabled, settings.adblockDisabledDomains) {
      settings.adblockGlobalEnabled &&
        (currentDomain.isEmpty() || currentDomain !in settings.adblockDisabledDomains)
    }

  BrowserTopAddressBar(
    addressFieldState = addressFieldState,
    activeTabUrl = activeTabUrl,
    isLoading = activeTab?.isLoading == true,
    loadProgress = activeTab?.progress ?: 0,
    tabCount = tabCount,
    blockedCount = activeTab?.blockedCount ?: 0,
    torEnabled = torEnabled,
    isSiteAdblockActive = isSiteAdblockActive,
    isAddressBarFocused = isAddressBarFocused,
    addressFocusRequester = addressFocusRequester,
    onExitBrowser = onExitBrowser,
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
        tabManager.reloadActiveForAdblockToggle()
      } else {
        val nextGlobal = !settings.adblockGlobalEnabled
        viewModel.saveSettings(settings.copy(adblockGlobalEnabled = nextGlobal))
      }
    },
    onOpenTabSwitcher = onOpenTabSwitcher,
  )
}

@Composable
private fun BrowserWebViewStage(
  activeWebView: OneForAllWebView?,
  isScreenVisible: Boolean,
  isHomePage: Boolean,
  isRefreshing: Boolean,
  favorites: List<com.oneforall.oneforall.nativebridge.BrowserFavoriteDto>,
  orbotEnabled: Boolean,
  adblockEnabled: Boolean,
  adblockRulesCount: Int,
  onRefresh: () -> Unit,
  onOpenUrl: (String) -> Unit,
  onAddFavorite: (String, String) -> Unit,
  onEditFavorite: (String, String, String) -> Unit,
  onRemoveFavorite: (String) -> Unit,
) {
  Box(modifier = Modifier.fillMaxSize()) {
    // Keep BrowserWebViewHost mounted stably across Home <-> Webpage and Browser <-> Downloads
    // transitions so Chromium never drops a GPU mailbox mid-frame (`SharedImageManager::ProduceSkia`).
    BrowserWebViewHost(
      activeWebView = activeWebView,
      isVisible = isScreenVisible && !isHomePage,
      isRefreshing = isRefreshing,
      onRefresh = onRefresh,
      modifier =
        Modifier.fillMaxSize()
          .zIndex(if (isScreenVisible && !isHomePage) 0f else -1f)
          .graphicsLayer { alpha = if (isScreenVisible && !isHomePage) 1f else 0f },
    )
    if (isHomePage) {
      Surface(
        color = MaterialTheme.colorScheme.background,
        modifier = Modifier.fillMaxSize().zIndex(1f),
      ) {
        BrowserHomeScreen(
          favorites = favorites,
          orbotEnabled = orbotEnabled,
          adblockEnabled = adblockEnabled,
          adblockRulesCount = adblockRulesCount,
          onOpenUrl = onOpenUrl,
          onAddFavorite = onAddFavorite,
          onEditFavorite = onEditFavorite,
          onRemoveFavorite = onRemoveFavorite,
        )
      }
    }
  }
}

@Composable
private fun BrowserDownloadPillHost(
  viewModel: OneForAllViewModel,
  visible: Boolean,
  currentTabId: String?,
  currentUrl: String,
  currentYtVideoId: String?,
  isYouTubeVideoPage: Boolean,
  universalAssetsCount: Int,
  genericMediaResult: MediaFetchResultDto?,
  isFetchingGenericMedia: Boolean,
  torEnabled: Boolean,
  onOpenSheet: () -> Unit,
  modifier: Modifier = Modifier,
) {
  val browserYouTubeState by viewModel.browserYouTubeState.collectAsStateWithLifecycle()
  val fabBadgeState by viewModel.browserFabBadgeState.collectAsStateWithLifecycle()

  val activeYt: BrowserYouTubeUiState? =
    browserYouTubeState.takeIf { isYouTubeVideoPage && it.videoId == currentYtVideoId }
  val activeMediaResult: MediaFetchResultDto? =
    if (isYouTubeVideoPage) activeYt?.mediaResult else genericMediaResult
  val isDetecting =
    if (isYouTubeVideoPage) activeYt?.isDetecting == true else isFetchingGenericMedia

  val detectedFormatCount =
    remember(activeMediaResult) {
      val r = activeMediaResult ?: return@remember 0
      r.adaptiveVideoStreams.size + r.progressiveStreams.size + r.adaptiveAudioStreams.size
    }
  val totalDetectedQualities =
    if (isYouTubeVideoPage) detectedFormatCount else maxOf(detectedFormatCount, universalAssetsCount)

  val activeBadge: BrowserFabBadgeUiState? =
    fabBadgeState.takeIf { badge ->
      visible &&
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
  val fabThumbnailUrl =
    when {
      isYouTubeVideoPage && !currentYtVideoId.isNullOrBlank() ->
        "https://i.ytimg.com/vi/$currentYtVideoId/mqdefault.jpg"
      else -> activeBadge?.thumbnailUrl?.takeIf { it.isNotBlank() }
    }

  BrowserFloatingDownloadPill(
    visible = visible,
    isYouTubeVideoPage = isYouTubeVideoPage,
    isProbingAny = isDetecting || activeBadge?.isProbingDirectFile == true,
    hasDetectedDownload = hasDetectedDownload,
    totalDetectedQualities = totalDetectedQualities,
    detectedFileExtension = detectedFileExtension,
    detectedFileSizeText = detectedFileSizeText,
    thumbnailUrl = fabThumbnailUrl,
    torEnabled = torEnabled,
    onOpenSheet = onOpenSheet,
    modifier = modifier,
  )
}

@Composable
private fun BrowserBottomBarHost(
  activeTab: BrowserTabState?,
  favorites: List<com.oneforall.oneforall.nativebridge.BrowserFavoriteDto>,
  torEnabled: Boolean,
  viewModel: OneForAllViewModel,
  tabManager: BrowserTabManager,
) {
  val currentUrl = activeTab?.url.orEmpty()
  val currentDomain = remember(currentUrl) { BrowserTabManager.extractHostDomain(currentUrl) }
  val isCurrentBookmarked =
    remember(currentUrl, favorites) {
      currentUrl.isNotBlank() && favorites.any { it.url.equals(currentUrl, ignoreCase = true) }
    }

  BrowserBottomNavBar(
    canGoBack = activeTab != null && (!activeTab.isHomePage || activeTab.canGoBack),
    canGoForward = activeTab?.canGoForward == true,
    canReload = activeTab != null && !activeTab.isHomePage,
    canBookmark = currentUrl.isNotBlank(),
    isLoading = activeTab?.isLoading == true,
    isBookmarked = isCurrentBookmarked,
    torEnabled = torEnabled,
    onGoBack = { tabManager.goBackActive() },
    onGoForward = { tabManager.goForwardActive() },
    onGoHome = { tabManager.goHome() },
    onToggleOrbot = { viewModel.setOrbotEnabled(!torEnabled) },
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

@Composable
private fun BrowserTabSwitcherSheet(
  tabs: List<BrowserTabState>,
  activeTabId: String?,
  onDismiss: () -> Unit,
  onSelectTab: (String) -> Unit,
  onCloseTab: (String) -> Unit,
  onNewTab: () -> Unit,
) {
  TabSwitcherSheet(
    tabs = tabs,
    activeTabId = activeTabId,
    onDismiss = onDismiss,
    onSelectTab = onSelectTab,
    onCloseTab = onCloseTab,
    onNewTab = onNewTab,
  )
}

@Composable
private fun BrowserMediaSheetHost(
  viewModel: OneForAllViewModel,
  tabManager: BrowserTabManager,
  currentTabId: String?,
  currentUrl: String,
  currentYtVideoId: String?,
  activeYouTubeVideoId: String?,
  isYouTubeVideoPage: Boolean,
  sniffedRevision: Int,
  genericMediaResult: MediaFetchResultDto?,
  isFetchingGenericMedia: Boolean,
  pendingWebViewDownload: PendingWebViewDownload?,
  defaultConnections: Int,
  torEnabled: Boolean,
  onDismiss: () -> Unit,
  onRefreshGeneric: () -> Unit,
  onRequestNotificationPermission: () -> Unit,
) {
  val browserYouTubeState by viewModel.browserYouTubeState.collectAsStateWithLifecycle()
  val fabBadgeState by viewModel.browserFabBadgeState.collectAsStateWithLifecycle()
  val universalAssetsByTab by viewModel.universalBrowserAssets.collectAsStateWithLifecycle()
  val tabUniversalAssets =
    if (isYouTubeVideoPage || currentTabId == null) emptyList()
    else universalAssetsByTab[currentTabId].orEmpty()

  val activeYt =
    browserYouTubeState.takeIf { isYouTubeVideoPage && it.videoId == currentYtVideoId }
  val rustMediaResult = if (isYouTubeVideoPage) activeYt?.mediaResult else genericMediaResult
  val activeMediaResult by
    produceState(
      initialValue = rustMediaResult,
      key1 = rustMediaResult,
      key2 = currentUrl,
      key3 = Pair(currentTabId, sniffedRevision),
    ) {
      value =
        if (isYouTubeVideoPage) {
          rustMediaResult
        } else {
          withContext(Dispatchers.IO) {
            mergeSniffedAssetsIntoMediaResult(
              tabManager = tabManager,
              pageUrl = currentUrl,
              baseResult = rustMediaResult,
            )
          }
        }
    }
  val activeErrorMessage =
    if (isYouTubeVideoPage) {
      activeYt?.errorMessage ?: activeYt?.mediaResult?.error
    } else {
      genericMediaResult?.error
    }
  val isDetecting =
    if (pendingWebViewDownload != null) false
    else if (isYouTubeVideoPage) activeYt?.isDetecting == true
    else isFetchingGenericMedia
  val activeBadge =
    fabBadgeState.takeIf { badge ->
      (badge.tabId == null || badge.tabId == currentTabId) &&
        (badge.pageUrl.isEmpty() || BrowserTabManager.isSameLogicalPage(badge.pageUrl, currentUrl))
    }
  val effectiveDirectProbe = pendingWebViewDownload?.probe ?: activeBadge?.directProbeResult
  val effectiveDirectHeaders =
    pendingWebViewDownload?.headers ?: activeBadge?.directDownloadHeaders.orEmpty()
  val selectedConns = defaultConnections.takeIf { it > 0 } ?: 16

  val sheetState =
    remember(
      activeMediaResult,
      isDetecting,
      activeBadge?.isProbingDirectFile,
      isYouTubeVideoPage,
      activeErrorMessage,
      effectiveDirectProbe,
      currentUrl,
      pendingWebViewDownload,
      tabUniversalAssets,
      torEnabled,
    ) {
      MediaFetcherSheetState(
        mediaResult = activeMediaResult,
        isLoading =
          isDetecting || (pendingWebViewDownload == null && activeBadge?.isProbingDirectFile == true),
        isYouTubePage = isYouTubeVideoPage,
        errorMessage = activeErrorMessage,
        directFileProbe = effectiveDirectProbe,
        fallbackDirectUrl = if (isYouTubeVideoPage) "" else currentUrl,
        prioritizeDirectProbe = pendingWebViewDownload != null,
        universalAssets = tabUniversalAssets,
        torEnabled = torEnabled,
      )
    }

  val sheetActions =
    remember(
      currentTabId,
      currentUrl,
      activeYouTubeVideoId,
      isYouTubeVideoPage,
      selectedConns,
      activeMediaResult?.videoId,
      effectiveDirectHeaders,
    ) {
      MediaFetcherSheetActions(
        onDismiss = onDismiss,
        onRefresh = {
          if (activeYouTubeVideoId != null) {
            viewModel.onBrowserYouTubeUrlChanged(
              youtubeUrl = "https://www.youtube.com/watch?v=$activeYouTubeVideoId",
              videoId = activeYouTubeVideoId,
              forceRefresh = true,
            )
          } else {
            onRefreshGeneric()
          }
        },
        onDownloadFormat = { suggestedFilename, originalExt, fmt: MediaStreamFormatDto ->
          onRequestNotificationPermission()
          viewModel.enqueueMediaDownload(
            format = fmt,
            suggestedFilename = suggestedFilename,
            maxConnections = if (isYouTubeVideoPage) 16 else selectedConns,
            videoId = activeMediaResult?.videoId ?: activeYouTubeVideoId,
            originalExt = originalExt,
            fromBrowser = true,
            extraHeaders = fmt.requiredHeaders,
            enrichBrowserHeaders = !isYouTubeVideoPage,
            preferActiveTabReferer = true,
          )
        },
        onFormatSelected = { fmt ->
          viewModel.onBrowserMediaFormatSelected(currentTabId, currentUrl, fmt)
        },
        onDownloadDirectFile = { probe, finalName ->
          onRequestNotificationPermission()
          val targetUrl = probe.resolvedUrl.ifBlank { currentUrl }
          viewModel.enqueueDownload(
            url = targetUrl,
            fileName = finalName,
            maxConnections = selectedConns,
            customHeaders = effectiveDirectHeaders,
            originalExt = probe.extension,
            mimeType = probe.mimeType,
            knownTotalBytes = probe.totalBytes.takeIf { it > 0L },
            knownSupportsRange = probe.supportsRange,
            fromBrowser = true,
            enrichBrowserHeaders = true,
            preferActiveTabReferer = true,
          )
        },
        onDownloadDirectly = { targetUrl ->
          onRequestNotificationPermission()
          viewModel.enqueueDownload(
            url = targetUrl,
            fileName = null,
            maxConnections = selectedConns,
            customHeaders = effectiveDirectHeaders,
            fromBrowser = true,
            enrichBrowserHeaders = true,
            preferActiveTabReferer = true,
          )
        },
        onDownloadUniversalAsset = { assetId ->
          if (currentTabId != null) {
            onRequestNotificationPermission()
            viewModel.enqueueBatchBrowserDownloads(currentTabId, listOf(assetId))
          }
        },
        onBatchDownloadUniversalAssets = { assetIds ->
          if (currentTabId != null && assetIds.isNotEmpty()) {
            onRequestNotificationPermission()
            viewModel.enqueueBatchBrowserDownloads(currentTabId, assetIds)
          }
        },
      )
    }

  MediaFetcherBottomSheet(state = sheetState, actions = sheetActions)
}

private fun mergeSniffedAssetsIntoMediaResult(
  tabManager: BrowserTabManager,
  pageUrl: String,
  baseResult: MediaFetchResultDto?,
): MediaFetchResultDto? {
  val sniffedAssets = tabManager.getSniffedAssetsForActiveTab()
  if (sniffedAssets.isEmpty()) return baseResult

  val existingCanonicalUrls = HashSet<String>()
  fun recordUrls(list: List<MediaStreamFormatDto>) {
    for (fmt in list) {
      val primary = fmt.url.ifBlank { fmt.videoUrl.orEmpty() }
      if (primary.isNotBlank()) {
        existingCanonicalUrls.add(BrowserTabManager.canonicalizeMediaUrl(primary))
      }
    }
  }
  if (baseResult != null) {
    recordUrls(baseResult.progressiveStreams)
    recordUrls(baseResult.adaptiveVideoStreams)
    recordUrls(baseResult.adaptiveAudioStreams)
  }

  val imageExts = setOf("jpg", "jpeg", "png", "webp", "gif", "avif", "svg", "ico", "bmp", "tiff", "tif")
  val extraProgressive = ArrayList<MediaStreamFormatDto>()
  val extraAudio = ArrayList<MediaStreamFormatDto>()
  for (asset in sniffedAssets) {
    if (asset.mimeHint?.trim()?.startsWith("image/", ignoreCase = true) == true) continue
    val pathExt =
      asset.url.substringBefore('#').substringBefore('?').substringAfterLast('.', "").lowercase(Locale.US)
    if (pathExt in imageExts) continue
    val canon = BrowserTabManager.canonicalizeMediaUrl(asset.url)
    if (canon.isEmpty() || !existingCanonicalUrls.add(canon)) continue
    val effectiveReferer = asset.referer.ifBlank { pageUrl }
    val liveCookie =
      BrowserTabManager.mergeCookieHeaders(
        tabManager.getCookiesForUrl(asset.url),
        if (effectiveReferer.isNotBlank() && effectiveReferer != asset.url) {
          tabManager.getCookiesForUrl(effectiveReferer)
        } else {
          ""
        },
      )
    val headers =
      BrowserTabManager.sanitizeMediaRequestHeaders(
        buildMap {
          if (liveCookie.isNotBlank()) put("Cookie", liveCookie)
          if (effectiveReferer.isNotBlank()) put("Referer", effectiveReferer)
          if (asset.userAgent.isNotBlank()) put("User-Agent", asset.userAgent)
        }
      )
    val hintName =
      asset.filenameHint?.takeIf { it.isNotBlank() }
        ?: asset.url.substringAfterLast('/').substringBefore('?').substringBefore('#').takeIf { it.isNotBlank() }
        ?: "stream"
    val dotExt =
      Formatters.normalizeDotExtension(
        Formatters.splitFilenameAndExtension(hintName).second
      )
        ?: inferDotExtFromMime(asset.mimeHint)
        ?: ".mp4"
    val cleanExt = dotExt.trimStart('.').lowercase(Locale.US)
    if (cleanExt in imageExts) continue
    val isAudio = cleanExt in setOf("mp3", "m4a", "aac", "ogg", "flac", "opus") ||
      asset.mimeHint?.startsWith("audio/", ignoreCase = true) == true
    val isHls = cleanExt == "m3u8" || asset.mimeHint?.contains("mpegurl", ignoreCase = true) == true
    val isDash = cleanExt == "mpd" || asset.mimeHint?.contains("dash+xml", ignoreCase = true) == true
    val resolvedExt = if (!isAudio && cleanExt == "bin") "mp4" else cleanExt
    val format =
      MediaStreamFormatDto(
        url = asset.url,
        mimeType = asset.mimeHint.orEmpty(),
        container = resolvedExt,
        containerExt = resolvedExt,
        extension = resolvedExt,
        qualityLabel = hintName.take(64),
        isProgressive = !isAudio && !isHls && !isDash,
        hasVideo = !isAudio,
        hasAudio = true,
        isHls = isHls,
        protocol = if (isHls) "hls" else "http",
        requiredHeaders = headers,
        webpageUrl = pageUrl.takeIf { it.isNotBlank() },
      )
    if (isAudio) extraAudio.add(format) else extraProgressive.add(format)
  }

  if (extraProgressive.isEmpty() && extraAudio.isEmpty()) return baseResult
  return if (baseResult != null) {
    baseResult.copy(
      progressiveStreams = baseResult.progressiveStreams + extraProgressive,
      adaptiveAudioStreams = baseResult.adaptiveAudioStreams + extraAudio,
    )
  } else {
    val firstHint = sniffedAssets.firstOrNull()?.filenameHint?.takeIf { it.isNotBlank() }
    val title = firstHint ?: BrowserTabManager.extractHostDomain(pageUrl).ifBlank { "Detected Files" }
    MediaFetchResultDto(
      sourceUrl = pageUrl,
      extractor = "browser-sniff",
      title = title,
      progressiveStreams = extraProgressive,
      adaptiveAudioStreams = extraAudio,
    )
  }
}

private fun inferDotExtFromMime(mime: String?): String? {
  val lower = mime?.lowercase(Locale.US)?.substringBefore(';')?.trim() ?: return null
  return when {
    lower == "application/vnd.apple.mpegurl" -> ".m3u8"
    lower == "application/dash+xml" -> ".mpd"
    lower == "video/mp4" -> ".mp4"
    lower == "video/webm" -> ".webm"
    lower == "video/x-matroska" -> ".mkv"
    lower == "video/quicktime" -> ".mov"
    lower == "audio/mpeg" -> ".mp3"
    lower == "audio/mp4" -> ".m4a"
    lower == "audio/aac" -> ".aac"
    lower == "audio/ogg" -> ".ogg"
    lower == "audio/flac" -> ".flac"
    lower == "audio/opus" -> ".opus"
    lower == "application/pdf" -> ".pdf"
    lower == "application/zip" -> ".zip"
    lower == "application/vnd.android.package-archive" -> ".apk"
    lower == "application/x-bittorrent" -> ".torrent"
    else -> null
  }
}
