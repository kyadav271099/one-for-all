package com.oneforall.oneforall.service

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.PowerManager
import android.provider.Settings
import android.util.Log

/**
 * Minimal Android framework glue for checking and requesting Android Doze / OEM battery
 * optimization exemption so background downloads continue reliably when the screen turns off.
 */
object BatteryOptimizationHelper {
  private const val TAG = "BatteryOptHelper"

  fun isIgnoringBatteryOptimizations(context: Context): Boolean =
    runCatching {
      val pm = context.applicationContext.getSystemService(PowerManager::class.java)
      pm?.isIgnoringBatteryOptimizations(context.packageName) ?: false
    }.getOrDefault(false)

  fun launchRequestIgnoreBatteryOptimizations(context: Context) {
    val pkgUri = Uri.parse("package:${context.packageName}")
    val directIntent =
      Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, pkgUri).apply {
        if (context !is Activity) {
          addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
      }
    val launchedDirect =
      runCatching {
        context.startActivity(directIntent)
        true
      }.onFailure { err ->
        Log.w(TAG, "Direct battery optimization dialog unavailable: ${err.message}")
      }.getOrDefault(false)

    if (!launchedDirect) {
      val fallbackIntent =
        Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS).apply {
          if (context !is Activity) {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
          }
        }
      runCatching { context.startActivity(fallbackIntent) }
        .onFailure { err ->
          Log.w(TAG, "Fallback battery optimization settings unavailable: ${err.message}")
        }
    }
  }
}
