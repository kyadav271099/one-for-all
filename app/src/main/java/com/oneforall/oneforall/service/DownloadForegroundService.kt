package com.oneforall.oneforall.service

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import com.oneforall.oneforall.OneForAllApp
import com.oneforall.oneforall.R
import com.oneforall.oneforall.nativebridge.EngineSnapshotDto
import com.oneforall.oneforall.nativebridge.NativeRustBridge
import com.oneforall.oneforall.ui.Formatters
import com.oneforall.oneforall.ui.MainActivity
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch

/**
 * Thin Android [Service] (`foregroundServiceType="dataSync"`) keeping the Rust native
 * downloader alive with unrestricted background network sockets, [PowerManager.PARTIAL_WAKE_LOCK],
 * and low-latency [WifiManager.WifiLock] protection while active downloads are running.
 *
 * Lifecycle & resource-safety invariants:
 * - Uses an in-process [AtomicBoolean] guard (`isServiceRunning`) — NEVER calls deprecated
 *   `ActivityManager.getRunningServices`.
 * - Immediately promotes to `FOREGROUND_SERVICE_TYPE_DATA_SYNC` in [onStartCommand].
 * - Acquires both `PARTIAL_WAKE_LOCK` (`OneForAll:DownloadWakeLock`) and `WifiLock`
 *   (`WIFI_MODE_FULL_LOW_LATENCY` on API 29+, `WIFI_MODE_FULL_HIGH_PERF` fallback) while active
 *   downloads (`Downloading` / `Verifying`) > 0.
 * - Releases BOTH locks deterministically inside [releaseLocks] when active downloads drop to 0
 *   and inside [onDestroy] (`try/finally` with `if (lock.isHeld) lock.release()`).
 */
class DownloadForegroundService : Service() {
  private val serviceScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
  private val isInForeground = AtomicBoolean(false)
  private val idleTicksCounter = AtomicInteger(0)
  private val lockGuard = Any()

  private var monitorJob: Job? = null
  private var wakeLock: PowerManager.WakeLock? = null
  private var wifiLock: WifiManager.WifiLock? = null
  private var lastWakeAcquireMs: Long = 0L

  private val contentPendingIntent: PendingIntent by lazy {
    val openIntent =
      Intent(this, MainActivity::class.java).apply {
        flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
      }
    PendingIntent.getActivity(
      this,
      0,
      openIntent,
      PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
    )
  }

  private val pauseAllPendingIntent: PendingIntent by lazy {
    actionPendingIntent(ACTION_PAUSE_ALL, 1)
  }

  private val resumeAllPendingIntent: PendingIntent by lazy {
    actionPendingIntent(ACTION_RESUME_ALL, 2)
  }

  override fun onCreate() {
    super.onCreate()
    isServiceRunning.set(true)
    activeInstance = this
    ensureNotificationChannelOnce()
  }

  override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
    ensureNotificationChannelOnce()
    val action = intent?.action

    if (action == ACTION_STOP) {
      stopSelfCleanly()
      return START_NOT_STICKY
    }

    // Always satisfy startForegroundService() immediately with dataSync foreground priority.
    ensureForegroundPromoted(EngineSnapshotDto())

    when (action) {
      ACTION_PAUSE_ALL -> {
        serviceScope.launch {
          (application as? OneForAllApp)?.awaitNativeCoreReady()
          val snap = NativeRustBridge.safeGetSnapshot()
          snap.tasks.filter { it.isActive }.forEach { NativeRustBridge.safePauseResume(it.id) }
          val updated = NativeRustBridge.safeGetSnapshot()
          if (countActiveDownloads(updated) == 0) {
            releaseLocks("user paused all")
          }
          updateNotification(updated)
        }
      }
      ACTION_RESUME_ALL -> {
        idleTicksCounter.set(0)
        acquireLocksIfNeeded("resume all")
        serviceScope.launch {
          (application as? OneForAllApp)?.awaitNativeCoreReady()
          val snap = NativeRustBridge.safeGetSnapshot()
          snap.tasks.filter { it.isPaused }.forEach { NativeRustBridge.safePauseResume(it.id) }
          updateNotification(NativeRustBridge.safeGetSnapshot())
        }
      }
      else -> {
        idleTicksCounter.set(0)
        acquireLocksIfNeeded("download active")
      }
    }

    startProgressMonitor()
    return START_NOT_STICKY
  }

  override fun onBind(intent: Intent?): IBinder? = null

  override fun onDestroy() {
    try {
      activeInstance = null
      isServiceRunning.set(false)
      isInForeground.set(false)
      monitorJob?.cancel()
      monitorJob = null
      serviceScope.cancel()
    } finally {
      releaseLocks("onDestroy")
    }
    super.onDestroy()
  }

  internal fun onSyncRequested() {
    idleTicksCounter.set(0)
    ensureForegroundPromoted(EngineSnapshotDto())
    acquireLocksIfNeeded("sync requested")
    startProgressMonitor()
  }

  private fun countActiveDownloads(snapshot: EngineSnapshotDto): Int {
    val taskActiveCount = snapshot.tasks.count { it.isActive }
    return maxOf(snapshot.activeDownloads, taskActiveCount)
  }

  private fun startProgressMonitor() {
    if (monitorJob?.isActive == true) return
    monitorJob =
      serviceScope.launch {
        (application as? OneForAllApp)?.awaitNativeCoreReady()
        // Allow initial startForeground() Binder transaction to settle before first notify() update
        delay(250L)
        var lastNotifiedVersion = Long.MIN_VALUE
        var lastActiveCount = 1
        var lastHasPaused = false

        while (isActive) {
          val version = NativeRustBridge.safeGetStateVersion()
          if (version <= 0L || version != lastNotifiedVersion) {
            val snapshot = NativeRustBridge.safeGetSnapshot()
            if (version > 0L) {
              lastNotifiedVersion = version
            }
            val activeCount = countActiveDownloads(snapshot)
            val hasPaused = snapshot.tasks.any { it.isPaused }
            lastActiveCount = activeCount
            lastHasPaused = hasPaused

            if (activeCount > 0) {
              idleTicksCounter.set(0)
              acquireLocksIfNeeded("active=$activeCount")
              updateNotification(snapshot)
            } else {
              // Release WakeLock + WifiLock immediately whenever active downloads drop to 0
              releaseLocks("active downloads = 0")
              if (hasPaused) {
                idleTicksCounter.set(0)
                updateNotification(snapshot)
              } else if (idleTicksCounter.incrementAndGet() >= IDLE_SHUTDOWN_TICKS) {
                stopSelfCleanly()
                break
              }
            }
          } else if (lastActiveCount > 0) {
            idleTicksCounter.set(0)
            refreshWakeLockIfNeeded()
          } else if (lastHasPaused) {
            idleTicksCounter.set(0)
          } else if (idleTicksCounter.incrementAndGet() >= IDLE_SHUTDOWN_TICKS) {
            stopSelfCleanly()
            break
          }
          delay(1000L)
        }
      }
  }

  private fun ensureForegroundPromoted(snapshot: EngineSnapshotDto) {
    if (!isInForeground.compareAndSet(false, true)) return
    val notification = buildNotification(snapshot)
    val serviceType =
      if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
        ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC
      } else {
        0
      }
    runCatching {
      ServiceCompat.startForeground(this, NOTIFICATION_ID, notification, serviceType)
      Log.i(TAG, "Foreground dataSync mode activated (notifId=$NOTIFICATION_ID)")
    }.onFailure { err ->
      isInForeground.set(false)
      Log.w(TAG, "startForeground failed: ${err.message}")
    }
  }

  private fun acquireLocksIfNeeded(reason: String) {
    synchronized(lockGuard) {
      var newlyAcquired = false
      val nowMs = android.os.SystemClock.elapsedRealtime()

      val currentWake = wakeLock
      if (currentWake == null || !currentWake.isHeld) {
        runCatching {
          val pm = applicationContext.getSystemService(PowerManager::class.java)
          if (pm != null) {
            val wl =
              currentWake
                ?: pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, WAKE_LOCK_TAG).apply {
                  setReferenceCounted(false)
                }
            wl.acquire(WAKE_LOCK_TIMEOUT_MS)
            wakeLock = wl
            lastWakeAcquireMs = nowMs
            newlyAcquired = true
          }
        }.onFailure { err ->
          Log.w(TAG, "Failed to acquire WakeLock: ${err.message}")
        }
      }

      val currentWifi = wifiLock
      if (currentWifi == null || !currentWifi.isHeld) {
        runCatching {
          val wm = applicationContext.getSystemService(WifiManager::class.java)
          if (wm != null) {
            val lockMode =
              if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                WifiManager.WIFI_MODE_FULL_LOW_LATENCY
              } else {
                @Suppress("DEPRECATION")
                WifiManager.WIFI_MODE_FULL_HIGH_PERF
              }
            val wfl =
              currentWifi
                ?: wm.createWifiLock(lockMode, WIFI_LOCK_TAG).apply {
                  setReferenceCounted(false)
                }
            wfl.acquire()
            wifiLock = wfl
            newlyAcquired = true
          }
        }.onFailure { err ->
          Log.w(TAG, "Failed to acquire WifiLock: ${err.message}")
        }
      }

      if (newlyAcquired) {
        Log.i(
          TAG,
          "Acquired WakeLock=${wakeLock?.isHeld == true} & WifiLock=${wifiLock?.isHeld == true} ($reason)",
        )
      }
    }
  }

  private fun refreshWakeLockIfNeeded() {
    synchronized(lockGuard) {
      val wl = wakeLock ?: return
      val nowMs = android.os.SystemClock.elapsedRealtime()
      if (!wl.isHeld || (nowMs - lastWakeAcquireMs) >= WAKE_LOCK_REFRESH_INTERVAL_MS) {
        runCatching {
          wl.acquire(WAKE_LOCK_TIMEOUT_MS)
          lastWakeAcquireMs = nowMs
        }
      }
    }
  }

  private fun releaseLocks(reason: String) {
    synchronized(lockGuard) {
      var releasedWake = false
      var releasedWifi = false

      val wl = wakeLock
      if (wl != null) {
        try {
          if (wl.isHeld) {
            wl.release()
            releasedWake = true
          }
        } catch (err: Throwable) {
          Log.w(TAG, "WakeLock release warning: ${err.message}")
        } finally {
          wakeLock = null
          lastWakeAcquireMs = 0L
        }
      }

      val wfl = wifiLock
      if (wfl != null) {
        try {
          if (wfl.isHeld) {
            wfl.release()
            releasedWifi = true
          }
        } catch (err: Throwable) {
          Log.w(TAG, "WifiLock release warning: ${err.message}")
        } finally {
          wifiLock = null
        }
      }

      if (releasedWake || releasedWifi) {
        Log.i(
          TAG,
          "Released WakeLock=$releasedWake & WifiLock=$releasedWifi ($reason)",
        )
      }
    }
  }

  private fun updateNotification(snapshot: EngineSnapshotDto) {
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
      val granted =
        ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) ==
          PackageManager.PERMISSION_GRANTED
      if (!granted) return
    }
    val nm = getSystemService(NotificationManager::class.java) ?: return
    runCatching {
      nm.notify(NOTIFICATION_ID, buildNotification(snapshot))
    }.onFailure { err ->
      Log.w(TAG, "NotificationManager.notify failed: ${err.message}")
    }
  }

  private fun stopSelfCleanly() {
    isServiceRunning.set(false)
    activeInstance = null
    monitorJob?.cancel()
    monitorJob = null
    try {
      releaseLocks("stopping foreground service")
    } finally {
      if (isInForeground.compareAndSet(true, false)) {
        runCatching {
          ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
          Log.i(TAG, "Exited foreground dataSync mode")
        }
      }
      runCatching { stopSelf() }
    }
  }

  private fun buildNotification(snapshot: EngineSnapshotDto): Notification {
    val activeTasks = snapshot.tasks.filter { it.isActive }
    val pausedTasks = snapshot.tasks.filter { it.isPaused }
    val isDownloading = activeTasks.isNotEmpty()

    val title =
      if (isDownloading) {
        getString(
          R.string.notif_downloading_title,
          activeTasks.size,
          Formatters.formatSpeed(snapshot.totalSpeedBps),
        )
      } else {
        getString(R.string.notif_paused_title)
      }

    val totalBytes = activeTasks.sumOf { it.totalBytes.coerceAtLeast(0L) }
    val downloadedBytes = activeTasks.sumOf { it.downloadedBytes.coerceAtLeast(0L) }
    val subtitle =
      when {
        activeTasks.size == 1 -> activeTasks.first().name
        activeTasks.size > 1 ->
          "${Formatters.formatBytes(downloadedBytes)} / ${Formatters.formatBytes(totalBytes)}"
        pausedTasks.isNotEmpty() -> "${pausedTasks.size} paused"
        else -> getString(R.string.app_name)
      }

    val builder =
      NotificationCompat.Builder(this, CHANNEL_ID)
        .setSmallIcon(android.R.drawable.stat_sys_download)
        .setContentTitle(title)
        .setContentText(subtitle)
        .setContentIntent(contentPendingIntent)
        .setOnlyAlertOnce(true)
        .setOngoing(isDownloading)
        .setPriority(NotificationCompat.PRIORITY_LOW)
        .setCategory(NotificationCompat.CATEGORY_PROGRESS)
        .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)

    if (isDownloading) {
      if (totalBytes > 0L) {
        val pct = ((downloadedBytes * 100L) / totalBytes).toInt().coerceIn(0, 100)
        builder.setProgress(100, pct, false)
      } else {
        builder.setProgress(0, 0, true)
      }
      builder.addAction(
        android.R.drawable.ic_media_pause,
        getString(R.string.notif_pause_all),
        pauseAllPendingIntent,
      )
    } else if (pausedTasks.isNotEmpty()) {
      builder.addAction(
        android.R.drawable.ic_media_play,
        getString(R.string.notif_resume_all),
        resumeAllPendingIntent,
      )
    }

    return builder.build()
  }

  private fun actionPendingIntent(action: String, requestCode: Int): PendingIntent {
    val intent = Intent(this, DownloadForegroundService::class.java).setAction(action)
    return PendingIntent.getService(
      this,
      requestCode,
      intent,
      PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
    )
  }

  private fun ensureNotificationChannelOnce() {
    if (!channelRegistered.compareAndSet(false, true)) return
    val nm = getSystemService(NotificationManager::class.java) ?: return
    runCatching {
      val channel =
        NotificationChannel(
          CHANNEL_ID,
          getString(R.string.notif_channel_downloads),
          NotificationManager.IMPORTANCE_LOW,
        ).apply {
          description = getString(R.string.notif_channel_downloads_desc)
          setShowBadge(false)
        }
      nm.createNotificationChannel(channel)
    }.onFailure { err ->
      channelRegistered.set(false)
      Log.w(TAG, "createNotificationChannel failed: ${err.message}")
    }
  }

  companion object {
    private const val TAG = "DownloadFgService"
    const val CHANNEL_ID = "oneforall_downloads"
    private const val NOTIFICATION_ID = 4101
    private const val WAKE_LOCK_TAG = "OneForAll:DownloadWakeLock"
    private const val WIFI_LOCK_TAG = "OneForAll:DownloadWifiLock"
    private const val WAKE_LOCK_TIMEOUT_MS = 4L * 60L * 60L * 1000L // 4h safety cap, auto-refreshed
    private const val WAKE_LOCK_REFRESH_INTERVAL_MS = 2L * 60L * 60L * 1000L
    private const val IDLE_SHUTDOWN_TICKS = 3

    private const val ACTION_SYNC = "com.oneforall.oneforall.action.SYNC"
    private const val ACTION_PAUSE_ALL = "com.oneforall.oneforall.action.PAUSE_ALL"
    private const val ACTION_RESUME_ALL = "com.oneforall.oneforall.action.RESUME_ALL"
    private const val ACTION_STOP = "com.oneforall.oneforall.action.STOP"

    // In-process running guard (never calls deprecated ActivityManager.getRunningServices)
    private val isServiceRunning = AtomicBoolean(false)
    private val channelRegistered = AtomicBoolean(false)

    @Volatile private var activeInstance: DownloadForegroundService? = null

    fun startOrSync(context: Context) {
      if (isServiceRunning.compareAndSet(false, true)) {
        val appCtx = context.applicationContext
        val intent = Intent(appCtx, DownloadForegroundService::class.java).setAction(ACTION_SYNC)
        runCatching {
          ContextCompat.startForegroundService(appCtx, intent)
          Log.i(TAG, "Requested startForegroundService for active download")
        }.onFailure { err ->
          isServiceRunning.set(false)
          Log.w(TAG, "startForegroundService failed: ${err.message}")
        }
      } else {
        // Service is already running (or starting): re-arm locks & monitor if already instantiated
        activeInstance?.onSyncRequested()
      }
    }

    fun stop(context: Context) {
      if (!isServiceRunning.get()) return
      val appCtx = context.applicationContext
      val intent = Intent(appCtx, DownloadForegroundService::class.java).setAction(ACTION_STOP)
      runCatching { appCtx.startService(intent) }
        .onFailure { err -> Log.w(TAG, "stop service intent failed: ${err.message}") }
    }
  }
}
