package com.oneforall.oneforall.ui.browser

import android.os.SystemClock
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.Spring
import androidx.compose.animation.core.spring
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Download
import androidx.compose.material.icons.rounded.MusicNote
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.util.VelocityTracker
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.zIndex
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.oneforall.oneforall.R
import com.oneforall.oneforall.ui.BrowserDownloadBannerState
import com.oneforall.oneforall.ui.OneForAllViewModel
import kotlin.math.abs
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

private const val BANNER_AUTO_DISMISS_MS = 3500L
private const val HORIZONTAL_FLING_THRESHOLD_PX_PER_SEC = 900f
private const val UPWARD_FLING_THRESHOLD_PX_PER_SEC = -700f

/**
 * Isolated banner host collecting ONLY [OneForAllViewModel.browserDownloadBanner] so showing,
 * dragging, or auto-dismissing the top floating banner never recomposes `BrowserWebViewHost`
 * or the browser address bar.
 */
@Composable
fun BraveDownloadStartedBannerHost(
  viewModel: OneForAllViewModel,
  onViewDownloads: () -> Unit,
  modifier: Modifier = Modifier,
) {
  val banner by viewModel.browserDownloadBanner.collectAsStateWithLifecycle()
  BraveDownloadStartedBanner(
    banner = banner,
    onDismiss = viewModel::dismissBrowserDownloadBanner,
    onViewDownloads = { id ->
      viewModel.dismissBrowserDownloadBanner(id)
      onViewDownloads()
    },
    modifier = modifier,
  )
}

/**
 * Brave-browser-style top floating "Download started" notification pill.
 *
 * - Floats over the top of the webpage (`zIndex(20f)`) without shifting WebView layout.
 * - Auto-dismisses after 3.5 seconds, pausing cleanly while the user touches or drags it.
 * - Supports instant zero-latency swipe-to-dismiss left, right, or upward with velocity detection.
 */
@Composable
fun BraveDownloadStartedBanner(
  banner: BrowserDownloadBannerState?,
  onDismiss: (Long) -> Unit,
  onViewDownloads: (Long) -> Unit,
  modifier: Modifier = Modifier,
) {
  var lastBanner by remember { mutableStateOf(banner) }
  if (banner != null) {
    lastBanner = banner
  }

  AnimatedVisibility(
    visible = banner != null,
    enter =
      slideInVertically(
        animationSpec =
          spring(
            dampingRatio = 0.78f,
            stiffness = Spring.StiffnessMediumLow,
          ),
        initialOffsetY = { -it },
      ) + fadeIn(animationSpec = tween(durationMillis = 180)),
    exit =
      slideOutVertically(
        animationSpec = tween(durationMillis = 160),
        targetOffsetY = { -it },
      ) + fadeOut(animationSpec = tween(durationMillis = 140)),
    modifier =
      modifier
        .fillMaxWidth()
        .zIndex(20f)
        .padding(horizontal = 12.dp, vertical = 8.dp),
  ) {
    val active = banner ?: lastBanner ?: return@AnimatedVisibility
    Box(modifier = Modifier.fillMaxWidth(), contentAlignment = Alignment.TopCenter) {
      BraveDownloadStartedBannerCard(
        banner = active,
        isLive = banner != null,
        onDismiss = onDismiss,
        onViewDownloads = onViewDownloads,
      )
    }
  }
}

@Composable
private fun BraveDownloadStartedBannerCard(
  banner: BrowserDownloadBannerState,
  isLive: Boolean,
  onDismiss: (Long) -> Unit,
  onViewDownloads: (Long) -> Unit,
) {
  val density = LocalDensity.current
  val scope = rememberCoroutineScope()
  val dismissThresholdXPx = with(density) { 72.dp.toPx() }
  val dismissThresholdYPx = with(density) { 36.dp.toPx() }
  val flyOffXPx = with(density) { 360.dp.toPx() }
  val flyOffYPx = with(density) { -120.dp.toPx() }

  val offsetX = remember(banner.id) { Animatable(0f) }
  val offsetY = remember(banner.id) { Animatable(0f) }
  var isDragging by remember(banner.id) { mutableStateOf(false) }
  var isDismissing by remember(banner.id) { mutableStateOf(false) }
  var remainingMs by remember(banner.id) { mutableLongStateOf(BANNER_AUTO_DISMISS_MS) }

  LaunchedEffect(banner.id, isLive, isDragging, isDismissing) {
    if (!isLive || isDragging || isDismissing) return@LaunchedEffect
    val startedAt = SystemClock.uptimeMillis()
    try {
      delay(remainingMs.coerceAtLeast(0L))
      remainingMs = 0L
      isDismissing = true
      onDismiss(banner.id)
    } finally {
      val elapsed = (SystemClock.uptimeMillis() - startedAt).coerceAtLeast(0L)
      remainingMs = (remainingMs - elapsed).coerceAtLeast(0L)
    }
  }

  val dismissHintCd = stringResource(R.string.banner_download_dismiss_cd)
  val subtitle =
    if (banner.detailText.isNotEmpty()) "${banner.fileName} · ${banner.detailText}"
    else banner.fileName

  Surface(
    shape = RoundedCornerShape(16.dp),
    color = MaterialTheme.colorScheme.surfaceContainerHigh,
    tonalElevation = 6.dp,
    shadowElevation = 8.dp,
    border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.65f)),
    modifier =
      Modifier.widthIn(max = 520.dp)
        .fillMaxWidth()
        .semantics { contentDescription = dismissHintCd }
        .graphicsLayer {
          translationX = offsetX.value
          translationY = offsetY.value.coerceAtMost(0f)
          val xProgress = (abs(offsetX.value) / (dismissThresholdXPx * 1.8f)).coerceIn(0f, 1f)
          val yProgress = (abs(offsetY.value.coerceAtMost(0f)) / (dismissThresholdYPx * 2.0f)).coerceIn(0f, 1f)
          alpha = (1f - maxOf(xProgress, yProgress)).coerceIn(0.15f, 1f)
        }
        .pointerInput(banner.id) {
          val velocityTracker = VelocityTracker()
          detectDragGestures(
            onDragStart = {
              isDragging = true
              velocityTracker.resetTracking()
            },
            onDragCancel = {
              isDragging = false
              scope.launch { offsetX.animateTo(0f, spring(dampingRatio = Spring.DampingRatioMediumBouncy, stiffness = Spring.StiffnessMediumLow)) }
              scope.launch { offsetY.animateTo(0f, spring(dampingRatio = Spring.DampingRatioMediumBouncy, stiffness = Spring.StiffnessMediumLow)) }
            },
            onDrag = { change, dragAmount ->
              change.consume()
              velocityTracker.addPosition(change.uptimeMillis, change.position)
              scope.launch { offsetX.snapTo(offsetX.value + dragAmount.x) }
              scope.launch { offsetY.snapTo((offsetY.value + dragAmount.y).coerceAtMost(0f)) }
            },
            onDragEnd = {
              isDragging = false
              val velocity = velocityTracker.calculateVelocity()
              val vx = velocity.x
              val vy = velocity.y
              val curX = offsetX.value
              val curY = offsetY.value

              val dismissHorizontal =
                abs(curX) >= dismissThresholdXPx ||
                  (abs(vx) >= HORIZONTAL_FLING_THRESHOLD_PX_PER_SEC && abs(curX) >= 8f)
              val dismissUpward =
                curY <= -dismissThresholdYPx ||
                  (vy <= UPWARD_FLING_THRESHOLD_PX_PER_SEC && curY <= -6f)

              if ((dismissHorizontal || dismissUpward) && !isDismissing) {
                isDismissing = true
                scope.launch {
                  if (dismissHorizontal) {
                    val targetX = if (curX != 0f) if (curX > 0f) flyOffXPx else -flyOffXPx else if (vx >= 0f) flyOffXPx else -flyOffXPx
                    offsetX.animateTo(targetX, tween(durationMillis = 120))
                  } else {
                    offsetY.animateTo(flyOffYPx, tween(durationMillis = 120))
                  }
                  onDismiss(banner.id)
                }
              } else {
                scope.launch {
                  offsetX.animateTo(
                    0f,
                    spring(dampingRatio = Spring.DampingRatioMediumBouncy, stiffness = Spring.StiffnessMediumLow),
                  )
                }
                scope.launch {
                  offsetY.animateTo(
                    0f,
                    spring(dampingRatio = Spring.DampingRatioMediumBouncy, stiffness = Spring.StiffnessMediumLow),
                  )
                }
              }
            },
          )
        }
        .testTag("brave_download_started_banner"),
  ) {
    Row(
      modifier = Modifier.fillMaxWidth().padding(start = 12.dp, end = 6.dp, top = 8.dp, bottom = 8.dp),
      verticalAlignment = Alignment.CenterVertically,
      horizontalArrangement = Arrangement.Start,
    ) {
      Box(
        contentAlignment = Alignment.Center,
        modifier =
          Modifier.size(36.dp)
            .clip(CircleShape)
            .background(MaterialTheme.colorScheme.primaryContainer),
      ) {
        Icon(
          imageVector = if (banner.isAudioOnly) Icons.Rounded.MusicNote else Icons.Rounded.Download,
          contentDescription = null,
          tint = MaterialTheme.colorScheme.onPrimaryContainer,
          modifier = Modifier.size(20.dp),
        )
      }

      Spacer(modifier = Modifier.width(12.dp))

      Column(
        modifier = Modifier.weight(1f),
        verticalArrangement = Arrangement.spacedBy(1.dp),
      ) {
        Text(
          text = stringResource(R.string.banner_download_started),
          style = MaterialTheme.typography.titleSmall,
          fontWeight = FontWeight.SemiBold,
          color = MaterialTheme.colorScheme.onSurface,
          maxLines = 1,
          overflow = TextOverflow.Ellipsis,
        )
        Text(
          text = subtitle,
          style = MaterialTheme.typography.bodySmall,
          color = MaterialTheme.colorScheme.onSurfaceVariant,
          maxLines = 1,
          overflow = TextOverflow.Ellipsis,
          modifier = Modifier.testTag("brave_download_started_banner_detail"),
        )
      }

      Spacer(modifier = Modifier.width(4.dp))

      TextButton(
        onClick = {
          if (!isDismissing) {
            isDismissing = true
            onViewDownloads(banner.id)
          }
        },
        contentPadding = PaddingValues(horizontal = 12.dp, vertical = 8.dp),
        modifier = Modifier.testTag("brave_download_started_banner_view_button"),
      ) {
        Text(
          text = stringResource(R.string.banner_action_view),
          style = MaterialTheme.typography.labelLarge,
          fontWeight = FontWeight.Bold,
        )
      }
    }
  }
}
