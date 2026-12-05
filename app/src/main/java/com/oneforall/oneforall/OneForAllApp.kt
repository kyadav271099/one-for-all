package com.oneforall.oneforall

import android.app.Application
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.util.Log
import com.oneforall.oneforall.nativebridge.NativeRustBridge
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch

/**
 * Minimal Android [Application] glue for One for all.
 *
 * Cold-start invariant: WebView is NEVER touched or initialized here. Rust SQLite + Tokio +
 * QUIC initialization is dispatched asynchronously on [Dispatchers.IO] so Activity launch is
 * instantaneous.
 */
class OneForAllApp : Application() {
  val appScope: CoroutineScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

  private val rustInitStarted = AtomicBoolean(false)
  private var connectivityManager: ConnectivityManager? = null
  private var networkCallback: ConnectivityManager.NetworkCallback? = null

  override fun onCreate() {
    super.onCreate()
    ensureNativeCoreInitialized()
    registerQuicNetworkMigrationCallback()
  }

  fun ensureNativeCoreInitialized() {
    if (!rustInitStarted.compareAndSet(false, true)) return
    appScope.launch {
      val dbFile = File(filesDir, "oneforall_state.sqlite")
      val cacheRoot = File(cacheDir, "oneforall_rust").apply { mkdirs() }
      val toolsRoot = File(applicationInfo.nativeLibraryDir)
      val rc =
        NativeRustBridge.safeInit(
          dbPath = dbFile.absolutePath,
          cacheDir = cacheRoot.absolutePath,
          toolsDir = toolsRoot.absolutePath,
        )
      Log.i(TAG, "Rust core background init finished (rc=$rc)")
    }
  }

  private fun registerQuicNetworkMigrationCallback() {
    val cm = getSystemService(ConnectivityManager::class.java) ?: return
    connectivityManager = cm
    val callback =
      object : ConnectivityManager.NetworkCallback() {
        private var lastNotifiedType: Int = -1

        override fun onAvailable(network: Network) {
          val caps = cm.getNetworkCapabilities(network)
          notifyRustNetworkType(classifyNetwork(caps))
        }

        override fun onCapabilitiesChanged(
          network: Network,
          networkCapabilities: NetworkCapabilities,
        ) {
          notifyRustNetworkType(classifyNetwork(networkCapabilities))
        }

        private fun notifyRustNetworkType(networkType: Int) {
          if (networkType == lastNotifiedType) return
          lastNotifiedType = networkType
          appScope.launch {
            NativeRustBridge.safeOnNetworkChanged(networkType)
          }
        }
      }
    networkCallback = callback
    runCatching { cm.registerDefaultNetworkCallback(callback) }
      .onFailure { Log.w(TAG, "registerDefaultNetworkCallback failed: ${it.message}") }
  }

  private fun classifyNetwork(caps: NetworkCapabilities?): Int {
    if (caps == null) return NativeRustBridge.NETWORK_UNKNOWN
    return when {
      caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN) -> NativeRustBridge.NETWORK_VPN
      caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> NativeRustBridge.NETWORK_WIFI
      caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> NativeRustBridge.NETWORK_CELLULAR
      caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> NativeRustBridge.NETWORK_ETHERNET
      else -> NativeRustBridge.NETWORK_UNKNOWN
    }
  }

  override fun onTerminate() {
    networkCallback?.let { cb ->
      runCatching { connectivityManager?.unregisterNetworkCallback(cb) }
    }
    NativeRustBridge.safeShutdown()
    super.onTerminate()
  }

  companion object {
    private const val TAG = "OneForAllApp"
  }
}
