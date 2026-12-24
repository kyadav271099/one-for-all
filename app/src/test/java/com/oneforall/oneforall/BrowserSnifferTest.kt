package com.oneforall.oneforall

import com.oneforall.oneforall.ui.OneForAllViewModel
import com.oneforall.oneforall.ui.browser.BrowserTabManager
import com.oneforall.oneforall.ui.browser.buildDefaultMediaBaseName
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class BrowserSnifferTest {
  @Test
  fun sanitizeMediaRequestHeadersStripsPoisonedAndKeepsSafeHeaders() {
    val raw =
      linkedMapOf(
        "range" to "bytes=0-10485759",
        "If-Range" to "\"abc123\"",
        "IF-MODIFIED-SINCE" to "Wed, 21 Oct 2026 07:28:00 GMT",
        "If-None-Match" to "W/\"etag\"",
        "Content-Range" to "bytes 0-10485759/52428800",
        "X-Custom-Junk" to "drop-me",
        "cookie" to "sid=xyz",
        "Referer" to "http://exampleonion.onion/watch",
        "origin" to "http://exampleonion.onion",
        "User-Agent" to "Mozilla/5.0 Chrome/159.0.0.0",
        "accept" to "*/*",
      )

    val clean = BrowserTabManager.sanitizeMediaRequestHeaders(raw)

    assertEquals(5, clean.size)
    assertEquals("sid=xyz", clean["Cookie"])
    assertEquals("http://exampleonion.onion/watch", clean["Referer"])
    assertEquals("http://exampleonion.onion", clean["Origin"])
    assertEquals("Mozilla/5.0 Chrome/159.0.0.0", clean["User-Agent"])
    assertEquals("*/*", clean["Accept"])
    assertFalse(clean.keys.any { it.equals("Range", ignoreCase = true) })
    assertFalse(clean.keys.any { it.equals("If-Range", ignoreCase = true) })
    assertFalse(clean.keys.any { it.equals("If-Modified-Since", ignoreCase = true) })
    assertFalse(clean.keys.any { it.equals("If-None-Match", ignoreCase = true) })
    assertFalse(clean.keys.any { it.equals("Content-Range", ignoreCase = true) })
    assertFalse(clean.keys.any { it.equals("X-Custom-Junk", ignoreCase = true) })
  }

  @Test
  fun parseContentRangeTotalBytesReturnsTotalAfterSlash() {
    assertEquals(
      52_428_800L,
      BrowserTabManager.parseContentRangeTotalBytes("bytes 0-10485759/52428800"),
    )
    assertEquals(
      52_428_800L,
      BrowserTabManager.parseContentRangeTotalBytes("BYTES 10485760-52428799/52428800"),
    )
    assertEquals(
      1024L,
      BrowserTabManager.parseContentRangeTotalBytes("bytes */1024"),
    )
    assertEquals(0L, BrowserTabManager.parseContentRangeTotalBytes("bytes 0-10485759/*"))
    assertEquals(0L, BrowserTabManager.parseContentRangeTotalBytes("invalid"))
    assertEquals(0L, BrowserTabManager.parseContentRangeTotalBytes(null))
  }

  @Test
  fun canonicalizeMediaUrlCoalescesRangeSlicesAndPreservesGvsParams() {
    val slice1 =
      BrowserTabManager.canonicalizeMediaUrl(
        "http://test1234.onion/media/video.mp4?token=keep&range=0-10485759&cb=111#t=0"
      )
    val slice2 =
      BrowserTabManager.canonicalizeMediaUrl(
        "http://test1234.onion/media/video.mp4?token=keep&bytes=10485760-52428799&_=222#t=30"
      )
    assertEquals("http://test1234.onion/media/video.mp4?token=keep", slice1)
    assertEquals(slice1, slice2)

    val gvs =
      "https://rr1---sn-test.googlevideo.com/videoplayback?itag=137&range=0-999&t=abc#frag"
    assertEquals(
      "https://rr1---sn-test.googlevideo.com/videoplayback?itag=137&range=0-999&t=abc",
      BrowserTabManager.canonicalizeMediaUrl(gvs),
    )
  }

  @Test
  fun onionUrlHostDetectsOnionAndRejectsClearnet() {
    assertTrue(BrowserTabManager.isOnionUrlHost("http://abc123.onion/video.mp4"))
    assertTrue(BrowserTabManager.isOnionUrlHost("HTTP://SUB.ABC123.ONION:8080/watch?v=1"))
    assertFalse(BrowserTabManager.isOnionUrlHost("https://example.com/abc.onion.mp4"))
    assertFalse(BrowserTabManager.isOnionUrlHost("https://www.youtube.com/watch?v=12345678901"))
  }

  @Test
  fun shouldRestartFromZeroMatchesIntegrityAndContainerErrors() {
    assertTrue(
      OneForAllViewModel.shouldRestartFromZeroOnRetry(
        "Server returned an HTML error page instead of video data"
      )
    )
    assertTrue(
      OneForAllViewModel.shouldRestartFromZeroOnRetry(
        "MP4 container rejected: truncated or missing moov box"
      )
    )
    assertTrue(
      OneForAllViewModel.shouldRestartFromZeroOnRetry(
        "Invalid Content-Range header from .onion server"
      )
    )
    assertFalse(
      OneForAllViewModel.shouldRestartFromZeroOnRetry(
        "Orbot SOCKS5 proxy at 127.0.0.1:9050 is unreachable"
      )
    )
    assertFalse(OneForAllViewModel.shouldRestartFromZeroOnRetry("Connection reset by peer"))
    assertFalse(OneForAllViewModel.shouldRestartFromZeroOnRetry(null))
  }

  @Test
  fun blockedCorsHeadersEchoConcreteOriginCaseInsensitively() {
    val origin =
      BrowserTabManager.findRequestHeaderIgnoreCase(
        mapOf("origin" to "https://www.youtube.com"),
        "Origin",
      )
    assertEquals("https://www.youtube.com", origin)

    val headers = BrowserTabManager.buildBlockedCorsHeaders(origin)
    assertEquals("https://www.youtube.com", headers["Access-Control-Allow-Origin"])
    assertEquals("true", headers["Access-Control-Allow-Credentials"])
    assertEquals("GET, POST, OPTIONS, HEAD", headers["Access-Control-Allow-Methods"])
    assertEquals(
      "x-goog-visitor-id, content-type, authorization, x-youtube-client-name, x-youtube-client-version, x-goog-authuser",
      headers["Access-Control-Allow-Headers"],
    )
    assertEquals("86400", headers["Access-Control-Max-Age"])
    assertEquals("Origin, Access-Control-Request-Headers", headers["Vary"])
    assertEquals("no-store", headers["Cache-Control"])

    val echoed =
      BrowserTabManager.buildBlockedCorsHeaders(
        origin = origin,
        requestHeaders = "x-goog-visitor-id, x-custom-header",
      )
    assertEquals("x-goog-visitor-id, x-custom-header", echoed["Access-Control-Allow-Headers"])
  }

  @Test
  fun blockedCorsHeadersFallbackToWildcardWithoutCredentials() {
    for (missing in listOf(null, "", "   ", "null", "NULL")) {
      val headers = BrowserTabManager.buildBlockedCorsHeaders(missing)
      assertEquals("*", headers["Access-Control-Allow-Origin"])
      assertNull(headers["Access-Control-Allow-Credentials"])
      assertEquals("GET, POST, OPTIONS, HEAD", headers["Access-Control-Allow-Methods"])
      assertEquals(
        "x-goog-visitor-id, content-type, authorization, x-youtube-client-name, x-youtube-client-version, x-goog-authuser",
        headers["Access-Control-Allow-Headers"],
      )
      assertEquals("86400", headers["Access-Control-Max-Age"])
      assertEquals("Origin, Access-Control-Request-Headers", headers["Vary"])
      assertEquals("no-store", headers["Cache-Control"])
    }
  }

  @Test
  fun buildDefaultMediaBaseNamePreservesPunctuationAndLongTitles() {
    val title =
      "K/DA - POP/STARS (ft. Madison Beer, (G)I-DLE, Jaira Burns) | Official Music Video: Don't Stop the Beat [Extended Remastered Version 2026]"
    assertTrue(title.length > 100)
    assertEquals(title, buildDefaultMediaBaseName("  $title.\n", null))
  }
}
