package com.oneforall.oneforall.ui.browser

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.util.LruCache
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import com.oneforall.oneforall.nativebridge.NativeRustBridge
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.withContext
import okhttp3.Request

/**
 * Tiny bounded thumbnail loader & LRU cache (`<= 12` entries, downsampled to `128x128` RGB_565,
 * `< 512 KB` total RAM) shared between the Maglev-style Browser FAB and [BrowserBatchAssetsSection].
 *
 * Uses the singleton bounded [okhttp3.OkHttpClient] from [NativeRustBridge] and strictly honors
 * the top Tor/Orbot switch (`forceTor = true` never touches direct clearnet).
 */
@OptIn(ExperimentalCoroutinesApi::class)
object BrowserThumbnailCache {
  private const val MAX_ENTRIES = 12
  private const val TARGET_PX = 128
  private const val MAX_IMAGE_BYTES = 1_500_000L

  private val ioDispatcher = Dispatchers.IO.limitedParallelism(2)
  private val memoryCache = LruCache<String, ImageBitmap>(MAX_ENTRIES)

  fun get(url: String?, torEnabled: Boolean): ImageBitmap? {
    val clean = url?.trim().orEmpty()
    if (clean.isEmpty()) return null
    return synchronized(memoryCache) { memoryCache.get(cacheKey(clean, torEnabled)) }
  }

  fun evictAll() {
    synchronized(memoryCache) {
      memoryCache.evictAll()
    }
  }

  suspend fun load(url: String?, torEnabled: Boolean): ImageBitmap? {
    val clean = url?.trim().orEmpty()
    if (!clean.startsWith("http://", true) && !clean.startsWith("https://", true)) return null
    val key = cacheKey(clean, torEnabled)
    synchronized(memoryCache) { memoryCache.get(key) }?.let { return it }

    return withContext(ioDispatcher) {
      synchronized(memoryCache) { memoryCache.get(key) }?.let { return@withContext it }
      val bytes = fetchThumbnailBytes(clean, torEnabled) ?: return@withContext null
      val decoded = decodeDownsampledBitmap(bytes) ?: return@withContext null
      val imageBitmap = decoded.asImageBitmap()
      synchronized(memoryCache) { memoryCache.put(key, imageBitmap) }
      imageBitmap
    }
  }

  private fun cacheKey(url: String, torEnabled: Boolean): String =
    "${if (torEnabled) '1' else '0'}|$url"

  private fun fetchThumbnailBytes(url: String, torEnabled: Boolean): ByteArray? {
    val clients =
      if (torEnabled) {
        listOf(
          NativeRustBridge.getSharedHttpClient(forceTor = true),
          NativeRustBridge.getSharedTorHttpFallbackClient(),
        )
      } else {
        listOf(NativeRustBridge.getSharedHttpClient(forceTor = false))
      }
    for (client in clients) {
      val req =
        Request.Builder()
          .url(url)
          .get()
          .header("Accept", "image/webp,image/jpeg,image/png,image/*;q=0.8")
          .build()
      val bytes =
        runCatching {
          client.newCall(req).execute().use { resp ->
            if (!resp.isSuccessful) return@use null
            val body = resp.body ?: return@use null
            val cl = body.contentLength()
            if (cl > MAX_IMAGE_BYTES) return@use null
            val src = body.byteStream()
            val out = java.io.ByteArrayOutputStream(minOf(cl.takeIf { it > 0 }?.toInt() ?: 32_768, 65_536))
            val buf = ByteArray(8_192)
            var total = 0L
            while (true) {
              val read = src.read(buf)
              if (read <= 0) break
              total += read
              if (total > MAX_IMAGE_BYTES) return@use null
              out.write(buf, 0, read)
            }
            out.toByteArray()
          }
        }.getOrNull()
      if (bytes != null && bytes.isNotEmpty()) return bytes
    }
    return null
  }

  private fun decodeDownsampledBitmap(bytes: ByteArray): Bitmap? =
    runCatching {
      val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
      BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
      val outW = bounds.outWidth
      val outH = bounds.outHeight
      if (outW <= 0 || outH <= 0) return@runCatching null

      var sampleSize = 1
      while (outW / (sampleSize * 2) >= TARGET_PX && outH / (sampleSize * 2) >= TARGET_PX) {
        sampleSize *= 2
      }
      val opts =
        BitmapFactory.Options().apply {
          inSampleSize = sampleSize
          inPreferredConfig = Bitmap.Config.RGB_565
        }
      val raw = BitmapFactory.decodeByteArray(bytes, 0, bytes.size, opts) ?: return@runCatching null
      if (raw.width > TARGET_PX || raw.height > TARGET_PX) {
        val scale = TARGET_PX.toFloat() / maxOf(raw.width, raw.height).coerceAtLeast(1)
        val sw = (raw.width * scale).toInt().coerceAtLeast(1)
        val sh = (raw.height * scale).toInt().coerceAtLeast(1)
        val scaled = Bitmap.createScaledBitmap(raw, sw, sh, true)
        if (scaled !== raw) raw.recycle()
        scaled
      } else {
        raw
      }
    }.getOrNull()
}

@Composable
fun rememberThumbnailBitmap(url: String?, torEnabled: Boolean): ImageBitmap? {
  val key = url?.trim().orEmpty()
  var bitmap by
    remember(key, torEnabled) {
      mutableStateOf(BrowserThumbnailCache.get(key, torEnabled))
    }
  LaunchedEffect(key, torEnabled) {
    if (key.isEmpty()) {
      bitmap = null
    } else if (bitmap == null) {
      bitmap = BrowserThumbnailCache.load(key, torEnabled)
    }
  }
  return bitmap
}
