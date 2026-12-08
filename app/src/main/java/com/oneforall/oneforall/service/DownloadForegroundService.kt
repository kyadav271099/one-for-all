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
import android.os.Build
import android.os.IBinder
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
 * downloader alive in the background with live speed, progress, and Pause/Resume controls.
 *
 * IPC & lifecycle hygiene:
 * - Deduplicates `startForegroundService` calls via [isServiceRunning] so rapid download enqueues
 *   never trigger overlapping Binder/NotificationManager IPCs.
 * - Gates notification updates on `NativeRustBridge.safeGetStateVersion()` so unchanged snapshots
 *   do zero Binder work.
 * - Uses `START_NOT_STICKY` so Android does not spuriously restart an idle service.
 */
class DownloadForegroundService : Service() {
  private val serviceScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
  private val channelCreated = AtomicBoolean(false)
  private val isInForeground = AtomicBoolean(false)
  private var monitorJob: Job? = null

  override fun onCreate() {
    super.onCreate()
    isServiceRunning.set(true)
    ensureNotificationChannel()
  }

  override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
    ensureNotificationChannel()
    when (intent?.action) {
      ACTION_PAUSE_ALL -> {
        serviceScope.launch {
          (application as? OneForAllApp)?.awaitNativeCoreReady()
          val snap = NativeRustBridge.safeGetSnapshot()
          snap.tasks.filter { it.isActive }.forEach { NativeRustBridge.safePauseResume(it.id) }
          updateNotification(NativeRustBridge.safeGetSnapshot())
        }
      }
      ACTION_RESUME_ALL -> {
        serviceScope.launch {
          (application as? OneForAllApp)?.awaitNativeCoreReady()
          val snap = NativeRustBridge.safeGetSnapshot()
          snap.tasks.filter { it.isPaused }.forEach { NativeRustBridge.safePauseResume(it.id) }
          updateNotification(NativeRustBridge.safeGetSnapshot())
        }
      }
      ACTION_STOP -> {
        stopSelfCleanly()
        return START_NOT_STICKY
      }
      else -> {
        // Always satisfy startForegroundService() contract on first start without redundant re-calls
        if (isInForeground.compareAndSet(false, true)) {
          promoteToForeground(EngineSnapshotDto())
        }
      }
    }

    startProgressMonitor()
    return START_NOT_STICKY
  }

  override fun onBind(intent: Intent?): IBinder? = null

  override fun onDestroy() {
    isServiceRunning.set(false)
    isInForeground.set(false)
    monitorJob?.cancel()
    monitorJob = null
    serviceScope.cancel()
    super.onDestroy()
  }

  private fun startProgressMonitor() {
    if (monitorJob?.isActive == true) return
    monitorJob =
      serviceScope.launch {
        (application as? OneForAllApp)?.awaitNativeCoreReady()
        var idleTicks = 0
        var lastNotifiedVersion = Long.MIN_VALUE
        var lastHasWork = true

        while (isActive) {
          val version = NativeRustBridge.safeGetStateVersion()
          if (version <= 0L || version != lastNotifiedVersion) {
            val snapshot = NativeRustBridge.safeGetSnapshot()
            if (version > 0L) {
              lastNotifiedVersion = version
            }
            val hasActive = snapshot.activeDownloads > 0
            val hasPaused = snapshot.tasks.any { it.isPaused }
            lastHasWork = hasActive || hasPaused

            if (lastHasWork) {
              idleTicks = 0
              updateNotification(snapshot)
            } else {
              idleTicks++
              if (idleTicks >= 3) {
                stopSelfCleanly()
                break
              }
            }
          } else if (lastHasWork) {
            idleTicks = 0
          } else {
            idleTicks++
            if (idleTicks >= 3) {
              stopSelfCleanly()
              break
            }
          }
          delay(1000L)
        }
      }
  }

  private fun promoteToForeground(snapshot: EngineSnapshotDto) {
    val notification = buildNotification(snapshot)
    val serviceType =
      if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
        ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC
      } else {
        0
      }
    runCatching {
      ServiceCompat.startForeground(this, NOTIFICATION_ID, notification, serviceType)
    }.onFailure { err ->
      isInForeground.set(false)
      Log.w(TAG, "startForeground failed: ${err.message}")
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
    monitorJob?.cancel()
    monitorJob = null
    if (isInForeground.compareAndSet(true, false)) {
      runCatching { ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE) }
    }
    runCatching { stopSelf() }
  }

  private fun buildNotification(snapshot: EngineSnapshotDto): Notification {
    val openIntent =
      Intent(this, MainActivity::class.java).apply {
        flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
      }
    val contentPendingIntent =
      PendingIntent.getActivity(
        this,
        0,
        openIntent,
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
      )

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
        actionPendingIntent(ACTION_PAUSE_ALL, 1),
      )
    } else if (pausedTasks.isNotEmpty()) {
      builder.addAction(
        android.R.drawable.ic_media_play,
        getString(R.string.notif_resume_all),
        actionPendingIntent(ACTION_RESUME_ALL, 2),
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

  private fun ensureNotificationChannel() {
    if (!channelCreated.compareAndSet(false, true)) return
    val nm = getSystemService(NotificationManager::class.java) ?: return
    runCatching {
      if (nm.getNotificationChannel(CHANNEL_ID) != null) return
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
      channelCreated.set(false)
      Log.w(TAG, "createNotificationChannel failed: ${err.message}")
    }
  }

  companion object {
    private const val TAG = "DownloadForegroundSvc"
    const val CHANNEL_ID = "oneforall_downloads"
    private const val NOTIFICATION_ID = 4101
    private const val ACTION_SYNC = "com.oneforall.oneforall.action.SYNC"
    private const val ACTION_PAUSE_ALL = "com.oneforall.oneforall.action.PAUSE_ALL"
    private const val ACTION_RESUME_ALL = "com.oneforall.oneforall.action.RESUME_ALL"
    private const val ACTION_STOP = "com.oneforall.oneforall.action.STOP"

    private val isServiceRunning = AtomicBoolean(false)

    fun startOrSync(context: Context) {
      if (isServiceRunning.get()) return
      val appCtx = context.applicationContext
      val intent = Intent(appCtx, DownloadForegroundService::class.java).setAction(ACTION_SYNC)
      runCatching { ContextCompat.startForegroundService(appCtx, intent) }
        .onFailure { err -> Log.w(TAG, "startForegroundService failed: ${err.message}") }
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
