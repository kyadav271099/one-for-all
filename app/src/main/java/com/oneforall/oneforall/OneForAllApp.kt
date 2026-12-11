package com.oneforall.oneforall

import android.app.Application
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Process
import android.util.Log
import com.oneforall.oneforall.bridge.YtDlpEngineBridge
import com.oneforall.oneforall.nativebridge.NativeRustBridge
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch

/**
 * Minimal Android [Application] glue for One for all.
 *
 * Cold-start invariants:
 * - ZERO synchronous JNI calls, ZERO `System.loadLibrary`, ZERO disk I/O, ZERO `WebView`
 *   initialization, ZERO `CookieManager` access, and ZERO `YoutubeDL.init` execute on the main
 *   thread in [onCreate].
 * - Native `.so` loading, Rust SQLite WAL + Tokio + QUIC initialization, and
 *   [YtDlpEngineBridge.ensureInitialized] all run asynchronously on [Dispatchers.IO] at background
 *   thread priority so startup RenderThread frames never drop.
 */
class OneForAllApp : Application() {
  val appScope: CoroutineScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

  private val rustInitStarted = AtomicBoolean(false)
  private val ytDlpWarmupStarted = AtomicBoolean(false)
  private val networkCallbackRegistered = AtomicBoolean(false)
  private val nativeReadyDeferred = CompletableDeferred<Boolean>()

  @Volatile private var connectivityManager: ConnectivityManager? = null
  @Volatile private var networkCallback: ConnectivityManager.NetworkCallback? = null

  override fun onCreate() {
    super.onCreate()
    // Strictly zero blocking work on main thread; dispatch background init on Dispatchers.IO.
    YtDlpEngineBridge.attachApplicationContext(applicationContext)
    NativeRustBridge.initApplicationContext(applicationContext)
    ensureNativeCoreInitialized()
  }

  fun ensureNativeCoreInitialized() {
    if (rustInitStarted.compareAndSet(false, true)) {
      appScope.launch {
        var loaded = false
        val originalPriority =
          runCatching { Process.getThreadPriority(Process.myTid()) }
            .getOrDefault(Process.THREAD_PRIORITY_DEFAULT)
        try {
          // Yield CPU priority to UI/RenderThread during initial .so dlopen & AdBlock/SQLite init
          runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND) }
          loaded = NativeRustBridge.ensureLoaded()
          NativeRustBridge.initApplicationContext(applicationContext)
          if (loaded) {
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
            registerQuicNetworkMigrationCallback()
          } else {
            Log.w(TAG, "Native Rust core not bundled; running in thin UI fallback mode")
          }
        } catch (t: Throwable) {
          Log.e(TAG, "Background native init error: ${t.message}", t)
        } finally {
          runCatching { Process.setThreadPriority(originalPriority) }
          if (!nativeReadyDeferred.isCompleted) {
            nativeReadyDeferred.complete(loaded)
          }
        }
      }
    }

    // Warm up embedded CPython + yt-dlp + QuickJS & 12h nightly auto-update asynchronously off main thread
    if (ytDlpWarmupStarted.compareAndSet(false, true)) {
      appScope.launch {
        runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND) }
        YtDlpEngineBridge.ensureInitialized(applicationContext)
      }
    }
  }

  /**
   * Suspends on [Dispatchers.IO] until background native `.so` loading and `nativeInit()` finish.
   */
  suspend fun awaitNativeCoreReady(): Boolean {
    ensureNativeCoreInitialized()
    return nativeReadyDeferred.await()
  }

  private fun registerQuicNetworkMigrationCallback() {
    if (!networkCallbackRegistered.compareAndSet(false, true)) return
    val cm = getSystemService(ConnectivityManager::class.java) ?: return
    connectivityManager = cm
    val callback =
      object : ConnectivityManager.NetworkCallback() {
        private var lastNotifiedType: Int = -1

        override fun onAvailable(network: Network) {
          val caps = cm.getNetworkCapabilities(network)
          notifyRustNetworkType(classifyNetwork(caps))
          appScope.launch {
            NativeRustBridge.safeOnNetworkAvailable()
          }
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
      .onFailure {
        networkCallbackRegistered.set(false)
        Log.w(TAG, "registerDefaultNetworkCallback failed: ${it.message}")
      }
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
    networkCallback = null
    connectivityManager = null
    if (NativeRustBridge.isLoaded) {
      appScope.launch { NativeRustBridge.safeShutdown() }
    }
    super.onTerminate()
  }

  companion object {
    private const val TAG = "OneForAllApp"
  }
}
