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

/**
 * Thin Android Activity host for One for all.
 *
 * Cold-start & 120 FPS main-thread invariants:
 * - Edge-to-edge enabled with Android 17 adaptive large-screen WindowSizeClass support
 * - Zero orientation locks; zero cold-start WebView or CookieManager initialization
 * - Zero synchronous JNI, disk, database, or CookieManager.flush() calls on onCreate/onPause/onStop
 * - Reports fully drawn via [ReportDrawnWhen] as soon as `uiState.isInitialized` turns true so
 *   Android 17 ART and startup profilers record the exact first interactive frame.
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

      // Defer native .so loading, Rust init, and snapshot polling until AFTER the first Compose
      // frame draws so Choreographer renders frame 0 without CPU/IO contention.
      LaunchedEffect(viewModel) {
        withFrameNanos { }
        viewModel.startEngineAfterFirstFrame()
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
    // Strictly non-blocking: offloads browser cookie flush & state sync to Dispatchers.IO
    attachedViewModel?.onActivityPaused()
    super.onPause()
  }

  override fun onStop() {
    // Offloads browser pause + async CookieManager.flush() to Dispatchers.IO (only if browser opened)
    attachedViewModel?.onActivityBackgrounded()
    super.onStop()
  }

  override fun onDestroy() {
    attachedViewModel = null
    super.onDestroy()
  }
}

@Composable
private fun ReportStartupDrawn(viewModel: OneForAllViewModel) {
  val uiState by viewModel.uiState.collectAsStateWithLifecycle()
  ReportDrawnWhen { uiState.isInitialized }
}
