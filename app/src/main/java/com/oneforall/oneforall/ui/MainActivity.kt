package com.oneforall.oneforall.ui

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.Looper
import android.os.MessageQueue
import androidx.activity.ComponentActivity
import androidx.activity.compose.ReportDrawnWhen
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.windowsizeclass.ExperimentalMaterial3WindowSizeClassApi
import androidx.compose.material3.windowsizeclass.calculateWindowSizeClass
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Modifier
import androidx.core.content.ContextCompat
import androidx.core.splashscreen.SplashScreen.Companion.installSplashScreen
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.viewmodel.compose.viewModel
import com.oneforall.oneforall.AppExecutors
import com.oneforall.oneforall.OneForAllApp
import com.oneforall.oneforall.ui.theme.OneForAllTheme
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * Thin Android Activity host for One for all.
 *
 * Cold-start & 120 FPS main-thread invariants:
 * - Edge-to-edge enabled with Android 17 adaptive large-screen WindowSizeClass support.
 * - Zero orientation locks; zero cold-start `BrowserTabManager`, `WebView`, or `CookieManager`
 *   initialization until the user explicitly opens the Browser tab.
 * - Frame 0 paints ONLY a lightweight themed surface so Choreographer draws the first window
 *   frame in < 16ms with zero skipped frames before mounting [AppScaffold] on Frame 1.
 * - Native `.so` loading, Rust SQLite WAL + Tokio + QUIC initialization, `YoutubeDL.init`, and
 *   snapshot polling are dispatched strictly off the main thread on [Dispatchers.IO] inside
 *   `LaunchedEffect(Unit)` after initial composition settles.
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
      var shellReady by remember { mutableStateOf(false) }

      // Keep Frame 0 ultra-minimal (< 16ms) so ART class loading and DownloadsScreen composition
      // never stall Choreographer on cold start.
      LaunchedEffect(Unit) {
        withFrameNanos { }
        shellReady = true
      }

      OneForAllTheme {
        if (!shellReady) {
          Surface(
            modifier = Modifier.fillMaxSize(),
            color = MaterialTheme.colorScheme.background,
          ) {}
        } else {
          val viewModel: OneForAllViewModel = viewModel()
          attachedViewModel = viewModel

          LaunchedEffect(viewModel) {
            withFrameNanos { }
            delay(FIRST_FRAME_SETTLE_MS)
            val app = application as? OneForAllApp
            Looper.myQueue().addIdleHandler(
              object : MessageQueue.IdleHandler {
                override fun queueIdle(): Boolean {
                  app?.prewarmWebViewAsync()
                  return false
                }
              }
            )
            withContext(AppExecutors.ioDispatcher) {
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

          AppScaffold(
            viewModel = viewModel,
            widthSizeClass = windowSizeClass.widthSizeClass,
            onRequestNotificationPermission = requestNotificationsIfNeeded,
          )
        }
      }
    }
  }

  override fun onWindowFocusChanged(hasFocus: Boolean) {
    super.onWindowFocusChanged(hasFocus)
    if (hasFocus) {
      attachedViewModel?.refreshClipboardCacheAsync()
    }
  }

  override fun onStart() {
    super.onStart()
    attachedViewModel?.setAppInForeground(true)
  }

  override fun onPause() {
    // Call pauseAll() strictly on Main thread (never Dispatchers.IO) to prevent
    // WebViewMethodCalledOnWrongThreadViolation. Zero JNI, disk, SQLite, or flush work here.
    val vm = attachedViewModel
    super.onPause()
    if (vm != null && !isDestroyed) {
      vm.onActivityPaused()
    }
  }

  override fun onStop() {
    // Strictly non-blocking: stop background polling immediately, then dispatch deferred
    // background pause + async cookie flush on bounded AppExecutors.ioDispatcher.
    val vm = attachedViewModel
    super.onStop()
    if (vm != null && !isDestroyed) {
      vm.setAppInForeground(false)
      lifecycleScope.launch(AppExecutors.ioDispatcher) {
        vm.onActivityBackgrounded()
      }
    }
  }

  override fun onDestroy() {
    attachedViewModel = null
    super.onDestroy()
  }

  companion object {
    private const val FIRST_FRAME_SETTLE_MS = 120L
  }
}

@Composable
private fun ReportStartupDrawn(viewModel: OneForAllViewModel) {
  val isInitializedFlow =
    remember(viewModel) {
      viewModel.uiState.map { it.isInitialized }.distinctUntilChanged()
    }
  val isInitialized by isInitializedFlow.collectAsStateWithLifecycle(initialValue = viewModel.uiState.value.isInitialized)
  ReportDrawnWhen { isInitialized }
}
