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
import androidx.compose.animation.AnimatedVisibility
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
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.TextFieldValue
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
import com.oneforall.oneforall.ui.Formatters
import com.oneforall.oneforall.ui.OneForAllViewModel
import com.oneforall.oneforall.ui.theme.LocalOneForAllSpacing
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/**
 * On-demand Private Browser screen powered by Chromium Blink + V8 System WebView,
 * Brave `adblock-rust` per-site filtering, Orbot `.onion` proxy override, SPA real-time
 * address bar updates, scroll-at-top Pull-to-Refresh, swipe-to-remove tabs, and automatic
 * YouTube quality detection via Rust + embedded `yt-dlp` (`QuickJS`).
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

  // Chrome / Brave Select-All-On-Focus Address Bar synced with active tab URL
  val activeTabUrl = activeTab?.url.orEmpty()
  var addressFieldValue by remember {
    mutableStateOf(TextFieldValue(text = activeTabUrl))
  }
  var latestTypedAddress by remember { mutableStateOf(activeTabUrl) }
  var isAddressBarFocused by remember { mutableStateOf(false) }
  var pendingSelectAllOnTapUp by remember { mutableStateOf(false) }
  val addressFocusRequester = remember { FocusRequester() }

  LaunchedEffect(activeTab?.id, activeTabUrl) {
    if (!isAddressBarFocused) {
      latestTypedAddress = activeTabUrl
      if (activeTabUrl != addressFieldValue.text) {
        addressFieldValue = TextFieldValue(text = activeTabUrl, selection = TextRange.Zero)
      }
    }
  }

  LaunchedEffect(pendingSelectAllOnTapUp) {
    if (pendingSelectAllOnTapUp) {
      delay(180L)
      pendingSelectAllOnTapUp = false
    }
  }

  // Stop pull-to-refresh indicator once page loading finishes
  LaunchedEffect(activeTab?.isLoading) {
    if (activeTab?.isLoading == false && isPullRefreshing) {
      delay(150L)
      isPullRefreshing = false
    }
  }

  val currentTabId = activeTab?.id
  val currentUrl = activeTab?.url.orEmpty()
  val currentYtVideoId = remember(currentUrl) { BrowserTabManager.extractYouTubeVideoId(currentUrl) }
  val isYouTubeVideoPage = currentYtVideoId != null && activeTab?.isHomePage != true
  val sniffedCount = activeTab?.sniffedMediaCount ?: 0
  val sniffedRevision = activeTab?.sniffedRevision ?: 0
  var genericFetchJob by remember { mutableStateOf<Job?>(null) }

  // Clear generic non-YouTube sniffed results when navigating to a new page
  LaunchedEffect(currentTabId, currentUrl.substringBefore('#')) {
    genericFetchJob?.cancel()
    genericFetchJob = null
    genericMediaResult = null
    isFetchingGenericMedia = false
  }

  fun requestGenericMediaFetch(force: Boolean = false) {
    val tabId = currentTabId ?: return
    if (currentUrl.isBlank() || activeTab?.isHomePage == true || isYouTubeVideoPage) return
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

  // Auto-probe generic non-YouTube HLS/MP4 sniffed streams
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

        // Chrome / Brave Select-All Address Bar Pill
        Surface(
          shape = CircleShape,
          color = MaterialTheme.colorScheme.surfaceContainerHigh,
          modifier =
            Modifier.weight(1f)
              .height(36.dp)
              .clip(CircleShape)
              .clickable(enabled = !isAddressBarFocused) {
                addressFocusRequester.requestFocus()
              },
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
              if (addressFieldValue.text.isEmpty()) {
                Text(
                  text = stringResource(R.string.browser_url_hint),
                  style = MaterialTheme.typography.bodySmall,
                  color = MaterialTheme.colorScheme.onSurfaceVariant,
                  maxLines = 1,
                  overflow = TextOverflow.Ellipsis,
                )
              }
              val submitAddressInput: () -> Unit = {
                val queryToSubmit = latestTypedAddress.trim()
                isAddressBarFocused = false
                pendingSelectAllOnTapUp = false
                focusManager.clearFocus()
                if (queryToSubmit.isNotEmpty()) {
                  tabManager.loadUrlOrSearch(queryToSubmit)
                }
              }
              BasicTextField(
                value = addressFieldValue,
                onValueChange = { incoming ->
                  if (pendingSelectAllOnTapUp && incoming.text == addressFieldValue.text) {
                    pendingSelectAllOnTapUp = false
                    addressFieldValue =
                      incoming.copy(selection = TextRange(0, incoming.text.length))
                  } else {
                    pendingSelectAllOnTapUp = false
                    addressFieldValue = incoming
                    latestTypedAddress = incoming.text
                  }
                },
                singleLine = true,
                textStyle =
                  MaterialTheme.typography.bodySmall.copy(
                    color = MaterialTheme.colorScheme.onSurface
                  ),
                cursorBrush = SolidColor(MaterialTheme.colorScheme.primary),
                keyboardOptions =
                  KeyboardOptions(
                    imeAction = ImeAction.Go,
                    keyboardType = KeyboardType.Uri,
                  ),
                keyboardActions =
                  KeyboardActions(
                    onGo = { submitAddressInput() },
                    onSearch = { submitAddressInput() },
                    onDone = { submitAddressInput() },
                  ),
                modifier =
                  Modifier.fillMaxWidth()
                    .focusRequester(addressFocusRequester)
                    .onFocusChanged { focusState ->
                      if (focusState.isFocused && !isAddressBarFocused) {
                        isAddressBarFocused = true
                        pendingSelectAllOnTapUp = true
                        latestTypedAddress = activeTabUrl
                        addressFieldValue =
                          TextFieldValue(
                            text = activeTabUrl,
                            selection = TextRange(0, activeTabUrl.length),
                          )
                      } else if (!focusState.isFocused && isAddressBarFocused) {
                        isAddressBarFocused = false
                        pendingSelectAllOnTapUp = false
                      }
                    }
                    .testTag("browser_address_bar_input"),
              )
            }
            if (isAddressBarFocused && addressFieldValue.text.isNotEmpty()) {
              IconButton(
                onClick = {
                  pendingSelectAllOnTapUp = false
                  latestTypedAddress = ""
                  addressFieldValue = TextFieldValue(text = "", selection = TextRange.Zero)
                },
                modifier = Modifier.size(28.dp).testTag("browser_address_bar_clear_button"),
              ) {
                Icon(
                  imageVector = Icons.Filled.Close,
                  contentDescription = stringResource(R.string.action_clear),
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

      // 3. Instant Bottom-Right Download FAB with Paired File Format Card (.mkv/.mp4/.jpg/.zip) + Size Card (MB/GB)
      if (activeTab != null && !activeTab.isHomePage) {
        val openDownloadSheet: () -> Unit = {
          showMediaSheet = true
          if (isYouTubeVideoPage) {
            // Instant zero-re-fetch open if cached; only trigger fetch if idle & missing result
            if (activeMediaResult == null && !isDetectingActiveMedia && currentYtVideoId != null) {
              viewModel.onBrowserYouTubeUrlChanged(
                youtubeUrl = "https://www.youtube.com/watch?v=$currentYtVideoId",
                videoId = currentYtVideoId,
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

        val showBadgeCluster = detectedFileSizeText != null || detectedFileExtension != null
        val isProbingAny = isDetectingActiveMedia || activeBadge?.isProbingDirectFile == true

        Row(
          modifier = Modifier.align(Alignment.BottomEnd).padding(16.dp),
          verticalAlignment = Alignment.CenterVertically,
          horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
          AnimatedVisibility(visible = showBadgeCluster) {
            Row(
              verticalAlignment = Alignment.CenterVertically,
              horizontalArrangement = Arrangement.spacedBy(6.dp),
              modifier = Modifier.testTag("browser_fab_badge_cluster"),
            ) {
              if (!detectedFileExtension.isNullOrBlank()) {
                Surface(
                  onClick = openDownloadSheet,
                  shape = RoundedCornerShape(10.dp),
                  color = MaterialTheme.colorScheme.tertiaryContainer,
                  contentColor = MaterialTheme.colorScheme.onTertiaryContainer,
                  border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
                  tonalElevation = 3.dp,
                  shadowElevation = 2.dp,
                  modifier = Modifier.testTag("browser_fab_format_card"),
                ) {
                  Text(
                    text = detectedFileExtension,
                    style = MaterialTheme.typography.labelMedium,
                    fontFamily = FontFamily.Monospace,
                    fontWeight = FontWeight.Bold,
                    maxLines = 1,
                    softWrap = false,
                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
                  )
                }
              }

              if (!detectedFileSizeText.isNullOrBlank()) {
                Surface(
                  onClick = openDownloadSheet,
                  shape = RoundedCornerShape(10.dp),
                  color = MaterialTheme.colorScheme.secondaryContainer,
                  contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
                  border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
                  tonalElevation = 3.dp,
                  shadowElevation = 2.dp,
                  modifier = Modifier.testTag("browser_fab_size_card"),
                ) {
                  Text(
                    text = detectedFileSizeText,
                    style = MaterialTheme.typography.labelMedium,
                    fontWeight = FontWeight.SemiBold,
                    maxLines = 1,
                    softWrap = false,
                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
                  )
                }
              }
            }
          }

          AnimatedVisibility(visible = isProbingAny && !showBadgeCluster && totalDetectedQualities == 0) {
            Surface(
              shape = CircleShape,
              color = MaterialTheme.colorScheme.secondaryContainer,
              tonalElevation = 2.dp,
              modifier = Modifier.testTag("browser_detecting_qualities_pill"),
            ) {
              Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
              ) {
                CircularProgressIndicator(
                  strokeWidth = 2.dp,
                  color = MaterialTheme.colorScheme.onSecondaryContainer,
                  modifier = Modifier.size(13.dp),
                )
                Text(
                  text =
                    stringResource(
                      if (isYouTubeVideoPage) R.string.media_fetcher_fetching_youtube
                      else R.string.media_fetcher_detecting_pill
                    ),
                  style = MaterialTheme.typography.labelSmall,
                  fontWeight = FontWeight.Medium,
                  color = MaterialTheme.colorScheme.onSecondaryContainer,
                )
              }
            }
          }

          FloatingActionButton(
            onClick = openDownloadSheet,
            shape = CircleShape,
            containerColor =
              if (hasDetectedDownload) MaterialTheme.colorScheme.primary
              else MaterialTheme.colorScheme.secondaryContainer,
            contentColor =
              if (hasDetectedDownload) MaterialTheme.colorScheme.onPrimary
              else MaterialTheme.colorScheme.onSecondaryContainer,
            modifier = Modifier.size(56.dp).testTag("browser_media_fetcher_fab"),
          ) {
            if (isProbingAny && !hasDetectedDownload) {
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
      mediaResult = activeMediaResult,
      isLoading = isDetectingActiveMedia || activeBadge?.isProbingDirectFile == true,
      isYouTubePage = isYouTubeVideoPage,
      errorMessage = activeErrorMessage,
      onDismiss = { showMediaSheet = false },
      onRefresh = {
        if (isYouTubeVideoPage && currentYtVideoId != null) {
          viewModel.onBrowserYouTubeUrlChanged(
            youtubeUrl = "https://www.youtube.com/watch?v=$currentYtVideoId",
            videoId = currentYtVideoId,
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
          maxConnections = snapshot.settings.defaultConnections,
          videoId = activeMediaResult?.videoId ?: currentYtVideoId,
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
