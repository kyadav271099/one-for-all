package com.oneforall.oneforall.ui

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.material3.windowsizeclass.ExperimentalMaterial3WindowSizeClassApi
import androidx.compose.material3.windowsizeclass.calculateWindowSizeClass
import androidx.core.content.ContextCompat
import androidx.core.splashscreen.SplashScreen.Companion.installSplashScreen
import androidx.lifecycle.viewmodel.compose.viewModel
import com.oneforall.oneforall.ui.theme.OneForAllTheme

/**
 * Thin Android Activity host for One for all.
 *
 * - Edge-to-edge enabled with Android 17 adaptive large-screen WindowSizeClass support
 * - Zero orientation locks; zero cold-start WebView initialization
 */
class MainActivity : ComponentActivity() {
  @OptIn(ExperimentalMaterial3WindowSizeClassApi::class)
  override fun onCreate(savedInstanceState: Bundle?) {
    installSplashScreen()
    super.onCreate(savedInstanceState)
    enableEdgeToEdge()

    setContent {
      val windowSizeClass = calculateWindowSizeClass(this)
      val viewModel: OneForAllViewModel = viewModel()

      val notificationPermissionLauncher =
        rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { _ -> }

      val requestNotificationsIfNeeded = {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
          val granted =
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) ==
              PackageManager.PERMISSION_GRANTED
          if (!granted) {
            notificationPermissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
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
}
