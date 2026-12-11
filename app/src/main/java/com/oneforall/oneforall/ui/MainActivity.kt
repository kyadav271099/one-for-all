package com.oneforall.oneforall.ui

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.ReportDrawnWhen
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.material3.windowsizeclass.ExperimentalMaterial3WindowSizeClassApi
import androidx.compose.material3.windowsizeclass.calculateWindowSizeClass
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.runtime.withFrameNanos
import androidx.core.content.ContextCompat
import androidx.core.splashscreen.SplashScreen.Companion.installSplashScreen
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import com.oneforall.oneforall.ui.theme.OneForAllTheme
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext

/**
 * Thin Android Activity host for One for all.
 *
 * Cold-start & 120 FPS main-thread invariants:
 * - Edge-to-edge enabled with Android 17 adaptive large-screen WindowSizeClass support.
 * - Zero orientation locks; zero cold-start WebView or CookieManager initialization.
 * - Zero synchronous JNI, disk, database, or CookieManager.flush() calls on onCreate/onPause/onStop.
 * - Defers native `.so` loading, Rust init, and snapshot polling strictly past frame 0 onto
 *   [Dispatchers.IO] via `LaunchedEffect(Unit)` so Choreographer renders the initial shell cleanly.
 */
class MainActivity : ComponentActivity() {
  private var attachedViewModel: OneForAllViewModel? = null

  @OptIn(ExperimentalMaterial3WindowSizeClassApi::class)
  override fun onCreate(savedInstanceState: Bundle?) {
    installSplashScreen()
    super.onCreate(savedInstanceState)
    enableEdgeToEdge()

    setContent {
      val windowSizeClass = calculateWindowSizeClass(this)
      val viewModel: OneForAllViewModel = viewModel()
      attachedViewModel = viewModel

      // Defer ViewModel polling and native startup hooks strictly past the first drawn Compose
      // frame onto Dispatchers.IO so ART/RenderThread finish frame 0 with zero CPU contention.
      LaunchedEffect(Unit) {
        withFrameNanos { }
        withFrameNanos { }
        delay(FIRST_FRAME_SETTLE_MS)
        withContext(Dispatchers.IO) {
          viewModel.startEngineAfterFirstFrame()
        }
      }

      // Isolated composable scope so 250ms download ticks never recompose MainActivity/Theme
      ReportStartupDrawn(viewModel = viewModel)

      val notificationPermissionLauncher =
        rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { _ -> }

      val requestNotificationsIfNeeded =
        remember(this, notificationPermissionLauncher) {
          {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
              val granted =
                ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) ==
                  PackageManager.PERMISSION_GRANTED
              if (!granted) {
                notificationPermissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
              }
            }
          }
        }

      OneForAllTheme {
        AppScaffold(
          viewModel = viewModel,
          widthSizeClass = windowSizeClass.widthSizeClass,
          onRequestNotificationPermission = requestNotificationsIfNeeded,
        )
      }
    }
  }

  override fun onPause() {
    // Strictly non-blocking: zero JNI, zero pauseTimers(), zero CookieManager.flush() on main thread.
    attachedViewModel?.onActivityPaused()
    super.onPause()
  }

  override fun onStop() {
    // Strictly non-blocking: lightweight media pause + debounced Dispatchers.IO cookie flush.
    attachedViewModel?.onActivityBackgrounded()
    super.onStop()
  }

  override fun onDestroy() {
    attachedViewModel = null
    super.onDestroy()
  }

  companion object {
    private const val FIRST_FRAME_SETTLE_MS = 280L
  }
}

@Composable
private fun ReportStartupDrawn(viewModel: OneForAllViewModel) {
  val uiState by viewModel.uiState.collectAsStateWithLifecycle()
  ReportDrawnWhen { uiState.isInitialized }
}
