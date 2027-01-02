package com.oneforall.oneforall.ui.browser

import android.content.Context
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.widget.FrameLayout
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.Spring
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.spring
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.scaleIn
import androidx.compose.animation.scaleOut
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsPressedAsState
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
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.input.TextFieldLineLimits
import androidx.compose.foundation.text.input.TextFieldState
import androidx.compose.foundation.text.input.clearText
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
import androidx.compose.material.icons.rounded.Download
import androidx.compose.material3.Badge
import androidx.compose.material3.BadgedBox
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.FloatingActionButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.minimumInteractiveComponentSize
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.toArgb
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.zIndex
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.swiperefreshlayout.widget.SwipeRefreshLayout
import com.oneforall.oneforall.R
import com.oneforall.oneforall.ui.theme.LocalOneForAllSpacing

/**
 * Isolated top browser bar with select-all-on-tap address pill, DuckDuckGo search submission,
 * SSL/Tor security badge, Brave AdBlock shield badge, tab counter, and a slim 2.5dp animated
 * loading progress bar that fades smoothly out at completion.
 */
@Composable
internal fun BrowserTopAddressBar(
  addressFieldState: TextFieldState,
  activeTabUrl: String,
  isLoading: Boolean,
  loadProgress: Int,
  tabCount: Int,
  blockedCount: Int,
  torEnabled: Boolean,
  isSiteAdblockActive: Boolean,
  isAddressBarFocused: Boolean,
  addressFocusRequester: FocusRequester,
  onExitBrowser: () -> Unit,
  onFocusChanged: (Boolean) -> Unit,
  onSubmitAddress: () -> Unit,
  onClearAddress: () -> Unit,
  onToggleAdblock: () -> Unit,
  onOpenTabSwitcher: () -> Unit,
) {
  val spacing = LocalOneForAllSpacing.current

  Surface(
    color = MaterialTheme.colorScheme.surface,
    tonalElevation = 2.dp,
    modifier = Modifier.fillMaxWidth().windowInsetsPadding(WindowInsets.statusBars),
  ) {
    Column(modifier = Modifier.fillMaxWidth()) {
      Row(
        modifier =
          Modifier.fillMaxWidth()
            .height(spacing.topBarHeight)
            .padding(horizontal = 2.dp),
        verticalAlignment = Alignment.CenterVertically,
      ) {
        IconButton(
          onClick = onExitBrowser,
          modifier = Modifier.testTag("browser_exit_to_downloads_button"),
        ) {
          Icon(
            imageVector = Icons.AutoMirrored.Filled.ArrowBack,
            contentDescription = stringResource(R.string.browser_back_to_downloads),
          )
        }

        // Select-all-on-tap address bar pill (DuckDuckGo search + direct URL/onion navigation)
        Surface(
          shape = CircleShape,
          color = MaterialTheme.colorScheme.surfaceContainerHigh,
          modifier =
            Modifier.weight(1f)
              .minimumInteractiveComponentSize()
              .height(38.dp)
              .clip(CircleShape)
              .clickable(enabled = !isAddressBarFocused) {
                addressFocusRequester.requestFocus()
              },
        ) {
          Row(
            modifier = Modifier.fillMaxSize().padding(horizontal = 11.dp),
            verticalAlignment = Alignment.CenterVertically,
          ) {
            Icon(
              imageVector = if (torEnabled) Icons.Filled.Security else Icons.Filled.Lock,
              contentDescription = null,
              tint =
                when {
                  torEnabled -> MaterialTheme.colorScheme.secondary
                  activeTabUrl.startsWith("https://") -> MaterialTheme.colorScheme.tertiary
                  else -> MaterialTheme.colorScheme.onSurfaceVariant
                },
              modifier = Modifier.size(15.dp),
            )
            Spacer(modifier = Modifier.width(6.dp))
            Box(modifier = Modifier.weight(1f), contentAlignment = Alignment.CenterStart) {
              if (addressFieldState.text.isEmpty()) {
                Text(
                  text = stringResource(R.string.browser_url_hint),
                  style = MaterialTheme.typography.bodySmall,
                  color = MaterialTheme.colorScheme.onSurfaceVariant,
                  maxLines = 1,
                  overflow = TextOverflow.Ellipsis,
                )
              }
              BasicTextField(
                state = addressFieldState,
                lineLimits = TextFieldLineLimits.SingleLine,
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
                onKeyboardAction = { onSubmitAddress() },
                modifier =
                  Modifier.fillMaxWidth()
                    .focusRequester(addressFocusRequester)
                    .onFocusChanged { onFocusChanged(it.isFocused) }
                    .testTag("browser_address_bar_input"),
              )
            }
            if (isAddressBarFocused && addressFieldState.text.isNotEmpty()) {
              IconButton(
                onClick = {
                  onClearAddress()
                  addressFieldState.clearText()
                },
                modifier = Modifier.testTag("browser_address_bar_clear_button"),
              ) {
                Icon(
                  imageVector = Icons.Filled.Close,
                  contentDescription = stringResource(R.string.action_clear),
                  modifier = Modifier.size(16.dp),
                )
              }
            }
          }
        }

        // Brave-style Per-Site AdBlock Shield Toggle (48.dp touch target)
        IconButton(
          onClick = onToggleAdblock,
          modifier = Modifier.testTag("browser_adblock_shield_button"),
        ) {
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

        // Tab Switcher Counter Button (48.dp touch target)
        IconButton(
          onClick = onOpenTabSwitcher,
          modifier = Modifier.testTag("browser_tab_switcher_button"),
        ) {
          Surface(
            shape = RoundedCornerShape(6.dp),
            color = MaterialTheme.colorScheme.surface,
            border = BorderStroke(1.6.dp, MaterialTheme.colorScheme.onSurface),
            modifier = Modifier.size(22.dp),
          ) {
            Box(contentAlignment = Alignment.Center) {
              Text(
                text = tabCount.coerceAtLeast(1).toString(),
                style = MaterialTheme.typography.labelSmall,
                fontWeight = FontWeight.Bold,
              )
            }
          }
        }
      }

      // Isolated leaf so 1% WebView load progress updates only redraw the 2.5dp bar
      BrowserLoadProgressLeaf(isLoading = isLoading, loadProgress = loadProgress)
    }
  }
}

@Composable
private fun BrowserLoadProgressLeaf(
  isLoading: Boolean,
  loadProgress: Int,
) {
  if (!isLoading || loadProgress >= 100) return
  val targetProgress =
    if (loadProgress > 0) (loadProgress / 100f).coerceIn(0.05f, 1f) else 0.08f
  LinearProgressIndicator(
    progress = { targetProgress },
    modifier = Modifier.fillMaxWidth().height(2.5.dp),
  )
}

/**
 * Isolated `AndroidView` hosting [TopOnlySwipeRefreshLayout] so top-bar/FAB/badge/banner
 * recompositions never touch or recompose the live Chromium `WebView`.
 */
@Composable
internal fun BrowserWebViewHost(
  activeWebView: OneForAllWebView?,
  isVisible: Boolean,
  isRefreshing: Boolean,
  onRefresh: () -> Unit,
  modifier: Modifier = Modifier,
) {
  val spinnerPrimary = MaterialTheme.colorScheme.primary.toArgb()
  val spinnerBg = MaterialTheme.colorScheme.surfaceContainerHigh.toArgb()

  AndroidView(
    factory = { ctx ->
      TopOnlySwipeRefreshLayout(ctx).apply {
        setColorSchemeColors(spinnerPrimary)
        setProgressBackgroundColorSchemeColor(spinnerBg)
        setOnRefreshListener { onRefresh() }
        setOnChildScrollUpCallback { _, _ ->
          val wv = attachedWebView
          !(isHostVisible && wv != null && wv.isReadyForPullRefresh())
        }
      }
    },
    update = { swipeLayout ->
      swipeLayout.setColorSchemeColors(spinnerPrimary)
      swipeLayout.setProgressBackgroundColorSchemeColor(spinnerBg)
      swipeLayout.isHostVisible = isVisible && activeWebView != null
      swipeLayout.isEnabled = isVisible && activeWebView != null
      swipeLayout.attachWebView(activeWebView)
      if (swipeLayout.isRefreshing != (isVisible && isRefreshing)) {
        swipeLayout.isRefreshing = isVisible && isRefreshing
      }
    },
    onRelease = { swipeLayout ->
      swipeLayout.setOnRefreshListener(null)
      swipeLayout.isHostVisible = false
      swipeLayout.hideWebViewSafely()
    },
    modifier =
      modifier
        .fillMaxSize()
        .zIndex(if (isVisible) 0f else -1f)
        .graphicsLayer { alpha = if (isVisible) 1f else 0f }
        .testTag("browser_pull_to_refresh"),
  )
}

/**
 * Material 3 Expressive floating download pill cluster with spring enter/exit animations,
 * crisp Format (`.MP4`/`.WEBM`/`.MKV`/`.JPG`) + Size cards, probing pill, and tactile FAB press scale.
 */
@Composable
internal fun BrowserFloatingDownloadPill(
  visible: Boolean,
  isYouTubeVideoPage: Boolean,
  isProbingAny: Boolean,
  hasDetectedDownload: Boolean,
  totalDetectedQualities: Int,
  detectedFileExtension: String?,
  detectedFileSizeText: String?,
  onOpenSheet: () -> Unit,
  modifier: Modifier = Modifier,
  thumbnailUrl: String? = null,
  torEnabled: Boolean = false,
) {
  val interactionSource = remember { MutableInteractionSource() }
  val isPressed by interactionSource.collectIsPressedAsState()
  val fabScale by
    animateFloatAsState(
      targetValue = if (isPressed) 0.92f else 1f,
      animationSpec = spring(dampingRatio = 0.55f, stiffness = Spring.StiffnessMedium),
      label = "browser_fab_press_scale",
    )
  val thumbBitmap = rememberThumbnailBitmap(url = thumbnailUrl, torEnabled = torEnabled)

  val showBadgeCluster = !detectedFileSizeText.isNullOrBlank() || !detectedFileExtension.isNullOrBlank()

  AnimatedVisibility(
    visible = visible,
    enter = fadeIn(tween(180)) + scaleIn(spring(dampingRatio = 0.72f, stiffness = Spring.StiffnessMedium)),
    exit = fadeOut(tween(140)) + scaleOut(tween(140), targetScale = 0.85f),
    modifier = modifier,
  ) {
    Row(
      modifier = Modifier.padding(16.dp),
      verticalAlignment = Alignment.CenterVertically,
      horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
      AnimatedVisibility(
        visible = showBadgeCluster,
        enter = fadeIn(tween(180)) + scaleIn(spring(dampingRatio = 0.78f, stiffness = Spring.StiffnessMediumLow)),
        exit = fadeOut(tween(120)) + scaleOut(tween(120), targetScale = 0.9f),
      ) {
        Row(
          verticalAlignment = Alignment.CenterVertically,
          horizontalArrangement = Arrangement.spacedBy(6.dp),
          modifier = Modifier.testTag("browser_fab_badge_cluster"),
        ) {
          if (!detectedFileExtension.isNullOrBlank()) {
            Surface(
              onClick = onOpenSheet,
              shape = RoundedCornerShape(10.dp),
              color = MaterialTheme.colorScheme.tertiaryContainer,
              contentColor = MaterialTheme.colorScheme.onTertiaryContainer,
              border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
              tonalElevation = 3.dp,
              shadowElevation = 0.dp,
              modifier =
                Modifier.minimumInteractiveComponentSize()
                  .testTag("browser_fab_format_card"),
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
              onClick = onOpenSheet,
              shape = RoundedCornerShape(10.dp),
              color = MaterialTheme.colorScheme.secondaryContainer,
              contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
              border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
              tonalElevation = 3.dp,
              shadowElevation = 0.dp,
              modifier =
                Modifier.minimumInteractiveComponentSize()
                  .testTag("browser_fab_size_card"),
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

      AnimatedVisibility(
        visible = isProbingAny && !showBadgeCluster && totalDetectedQualities == 0,
        enter = fadeIn(tween(180)) + scaleIn(spring(dampingRatio = 0.8f, stiffness = Spring.StiffnessMediumLow)),
        exit = fadeOut(tween(120)) + scaleOut(tween(120), targetScale = 0.9f),
      ) {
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

      if (thumbBitmap != null) {
        val maglevShape = RoundedCornerShape(16.dp)
        Box(
          modifier =
            Modifier.size(56.dp)
              .graphicsLayer {
                scaleX = fabScale
                scaleY = fabScale
              },
        ) {
          Surface(
            onClick = onOpenSheet,
            interactionSource = interactionSource,
            shape = maglevShape,
            color = MaterialTheme.colorScheme.surfaceContainerHigh,
            border = BorderStroke(2.dp, MaterialTheme.colorScheme.primary),
            tonalElevation = 3.dp,
            shadowElevation = 0.dp,
            modifier =
              Modifier.fillMaxSize()
                .testTag("browser_media_fetcher_fab"),
          ) {
            Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
              Image(
                bitmap = thumbBitmap,
                contentDescription = stringResource(R.string.media_fetcher_fab_cd),
                contentScale = ContentScale.Crop,
                modifier = Modifier.fillMaxSize().clip(maglevShape),
              )
              Box(
                modifier =
                  Modifier.fillMaxSize()
                    .background(Color.Black.copy(alpha = 0.35f)),
              )
              Icon(
                imageVector = Icons.Rounded.Download,
                contentDescription = null,
                tint = Color.White,
                modifier = Modifier.size(24.dp),
              )
            }
          }
          if (totalDetectedQualities > 0) {
            Badge(
              containerColor = MaterialTheme.colorScheme.primary,
              contentColor = MaterialTheme.colorScheme.onPrimary,
              modifier = Modifier.align(Alignment.TopEnd),
            ) {
              Text(if (totalDetectedQualities > 99) "99+" else "$totalDetectedQualities")
            }
          }
        }
      } else {
        FloatingActionButton(
          onClick = onOpenSheet,
          interactionSource = interactionSource,
          shape = CircleShape,
          containerColor =
            if (hasDetectedDownload) MaterialTheme.colorScheme.primary
            else MaterialTheme.colorScheme.secondaryContainer,
          contentColor =
            if (hasDetectedDownload) MaterialTheme.colorScheme.onPrimary
            else MaterialTheme.colorScheme.onSecondaryContainer,
          modifier =
            Modifier.size(56.dp)
              .graphicsLayer {
                scaleX = fabScale
                scaleY = fabScale
              }
              .testTag("browser_media_fetcher_fab"),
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
                  Badge { Text(if (totalDetectedQualities > 99) "99+" else "$totalDetectedQualities") }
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
}

/**
 * Compact bottom browser navigation bar with 48.dp touch targets, tonal elevation,
 * and `navigationBars` inset padding.
 */
@Composable
internal fun BrowserBottomNavBar(
  canGoBack: Boolean,
  canGoForward: Boolean,
  canReload: Boolean,
  canBookmark: Boolean,
  isLoading: Boolean,
  isBookmarked: Boolean,
  torEnabled: Boolean,
  onGoBack: () -> Unit,
  onGoForward: () -> Unit,
  onGoHome: () -> Unit,
  onToggleOrbot: () -> Unit,
  onToggleBookmark: () -> Unit,
  onReloadOrStop: () -> Unit,
) {
  Surface(
    color = MaterialTheme.colorScheme.surfaceContainer,
    tonalElevation = 2.dp,
    modifier = Modifier.fillMaxWidth().windowInsetsPadding(WindowInsets.navigationBars),
  ) {
    Row(
      modifier = Modifier.fillMaxWidth().height(50.dp).padding(horizontal = 4.dp),
      horizontalArrangement = Arrangement.SpaceEvenly,
      verticalAlignment = Alignment.CenterVertically,
    ) {
      IconButton(
        onClick = onGoBack,
        enabled = canGoBack,
        modifier = Modifier.testTag("browser_nav_back"),
      ) {
        Icon(
          imageVector = Icons.AutoMirrored.Filled.ArrowBack,
          contentDescription = stringResource(R.string.browser_nav_back),
        )
      }
      IconButton(
        onClick = onGoForward,
        enabled = canGoForward,
        modifier = Modifier.testTag("browser_nav_forward"),
      ) {
        Icon(
          imageVector = Icons.AutoMirrored.Filled.ArrowForward,
          contentDescription = stringResource(R.string.browser_nav_forward),
        )
      }
      IconButton(
        onClick = onGoHome,
        modifier = Modifier.testTag("browser_nav_home"),
      ) {
        Icon(
          imageVector = Icons.Filled.Home,
          contentDescription = stringResource(R.string.browser_nav_home),
        )
      }
      // Orbot Quick Toggle Pill (48.dp touch target via minimumInteractiveComponentSize)
      Box(
        contentAlignment = Alignment.Center,
        modifier =
          Modifier.minimumInteractiveComponentSize()
            .clip(CircleShape)
            .clickable(onClick = onToggleOrbot)
            .testTag("browser_orbot_toggle"),
      ) {
        Surface(
          shape = CircleShape,
          color =
            if (torEnabled) MaterialTheme.colorScheme.secondaryContainer
            else MaterialTheme.colorScheme.surfaceContainerHigh,
          modifier = Modifier.height(30.dp),
        ) {
          Row(
            modifier = Modifier.padding(horizontal = 9.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(4.dp),
          ) {
            Icon(
              imageVector = Icons.Filled.Security,
              contentDescription = stringResource(R.string.orbot_label),
              tint =
                if (torEnabled) MaterialTheme.colorScheme.onSecondaryContainer
                else MaterialTheme.colorScheme.onSurfaceVariant,
              modifier = Modifier.size(14.dp),
            )
            Text(
              text = if (torEnabled) "Tor ON" else "Tor",
              style = MaterialTheme.typography.labelSmall,
              fontWeight = FontWeight.SemiBold,
            )
          }
        }
      }
      IconButton(
        onClick = onToggleBookmark,
        enabled = canBookmark,
        modifier = Modifier.testTag("browser_bookmark_button"),
      ) {
        Icon(
          imageVector = if (isBookmarked) Icons.Filled.Star else Icons.Outlined.StarBorder,
          contentDescription =
            stringResource(
              if (isBookmarked) R.string.browser_bookmark_remove
              else R.string.browser_bookmark_add
            ),
          tint =
            if (isBookmarked) MaterialTheme.colorScheme.primary
            else MaterialTheme.colorScheme.onSurfaceVariant,
        )
      }
      IconButton(
        onClick = onReloadOrStop,
        enabled = canReload,
        modifier = Modifier.testTag("browser_reload_button"),
      ) {
        Icon(
          imageVector = if (isLoading) Icons.Filled.Close else Icons.Filled.Refresh,
          contentDescription =
            stringResource(
              if (isLoading) R.string.browser_nav_stop
              else R.string.browser_nav_reload
            ),
        )
      }
    }
  }
}

/**
 * [SwipeRefreshLayout] subclass that strictly checks top-of-page state at `ACTION_DOWN` so
 * dragging down from mid-page (or inside an inner scrollable container) never triggers refresh.
 */
internal class TopOnlySwipeRefreshLayout(context: Context) : SwipeRefreshLayout(context) {
  private val container = FrameLayout(context)
  private var downY: Float = 0f

  @Volatile var isHostVisible: Boolean = true

  var attachedWebView: OneForAllWebView? = null
    private set

  init {
    addView(
      container,
      ViewGroup.LayoutParams(
        ViewGroup.LayoutParams.MATCH_PARENT,
        ViewGroup.LayoutParams.MATCH_PARENT,
      ),
    )
  }

  fun attachWebView(webView: OneForAllWebView?) {
    if (webView == null) {
      hideWebViewSafely()
      return
    }
    if (webView.parent !== container) {
      (webView.parent as? ViewGroup)?.removeView(webView)
      container.addView(
        webView,
        FrameLayout.LayoutParams(
          FrameLayout.LayoutParams.MATCH_PARENT,
          FrameLayout.LayoutParams.MATCH_PARENT,
        ),
      )
    }
    for (i in 0 until container.childCount) {
      val child = container.getChildAt(i)
      val isActive = child === webView
      if (isActive) {
        if (child.visibility != View.VISIBLE) child.visibility = View.VISIBLE
        if (child.alpha != 1f) child.alpha = 1f
        if (!child.isEnabled) child.isEnabled = true
        child.isFocusable = true
        child.isFocusableInTouchMode = true
        child.importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_AUTO
      } else {
        // Keep inactive tab WebViews attached (alpha=0f, never View.INVISIBLE / removeAllViews)
        // so Chromium Viz GPU mailboxes stay intact across rapid tab switches.
        if (child.alpha != 0f) child.alpha = 0f
        if (child.isEnabled) child.isEnabled = false
        child.isFocusable = false
        child.isFocusableInTouchMode = false
        child.importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS
      }
    }
    if (container.childCount > 1 && container.getChildAt(container.childCount - 1) !== webView) {
      container.bringChildToFront(webView)
    }
    attachedWebView = webView
  }

  /**
   * Detaches reference cleanly without toggling `View.INVISIBLE`, calling `removeAllViews()`, or
   * destructive `webView.onPause()` mid-frame (`SharedImageManager::ProduceSkia` mailbox safe).
   */
  fun hideWebViewSafely() {
    attachedWebView = null
  }

  override fun dispatchTouchEvent(ev: MotionEvent): Boolean {
    if (!isHostVisible) return false
    val wv = attachedWebView
    if (wv != null) {
      when (ev.actionMasked) {
        MotionEvent.ACTION_DOWN -> {
          downY = ev.y
          wv.beginTouchGesture(wv.canStartPullRefreshNow())
        }
        MotionEvent.ACTION_MOVE -> {
          if (ev.y < downY || !wv.canStartPullRefreshNow()) {
            wv.cancelPullRefreshGesture()
          }
        }
      }
    }
    val handled = super.dispatchTouchEvent(ev)
    if (wv != null && (ev.actionMasked == MotionEvent.ACTION_UP || ev.actionMasked == MotionEvent.ACTION_CANCEL)) {
      wv.cancelPullRefreshGesture()
    }
    return handled
  }
}
