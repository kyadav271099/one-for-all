package com.oneforall.oneforall

import com.oneforall.oneforall.nativebridge.AppSettingsDto
import com.oneforall.oneforall.nativebridge.CustomUserAgentDto
import com.oneforall.oneforall.nativebridge.EngineSnapshotDto
import com.oneforall.oneforall.nativebridge.NativeRustBridge
import com.oneforall.oneforall.ui.browser.BrowserTabManager
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class NativeBridgeTest {
  @Test
  fun snapshotJsonDeserializesCleanly() {
    val payload =
      """{"engine_version":"1.0.0","initialized":true,"active_downloads":3,"total_speed_bps":1048576,"quic_enabled":true,"tor_socks5h_enabled":false,"adblock_rules_loaded":42000,"network_generation":2}"""
    val dto = NativeRustBridge.json.decodeFromString<EngineSnapshotDto>(payload)
    assertEquals("1.0.0", dto.engineVersion)
    assertTrue(dto.initialized)
    assertEquals(3, dto.activeDownloads)
    assertEquals(1048576L, dto.totalSpeedBps)
    assertEquals(2L, dto.networkGeneration)
  }

  @Test
  fun cleanChromeUserAgentStripsWebViewMarkersForProtonDrive() {
    val customWithWv =
      CustomUserAgentDto(
        id = "custom_wv",
        name = "Dirty WebView",
        value =
          "Mozilla/5.0 (Linux; Android 10; K; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/159.0.0.0 Mobile Safari/537.36",
      )
    val settings =
      AppSettingsDto(
        activeHttpsUa = "custom_wv",
        customUserAgents = listOf(customWithWv),
      )
    val resolved =
      BrowserTabManager.resolveCleanChromeUserAgent("https://drive.proton.me/u/1", settings)
    assertFalse(resolved.contains("; wv)"))
    assertFalse(resolved.contains("Version/4.0"))
    assertTrue(resolved.contains("Chrome/159.0.0.0"))
  }

  @Test
  fun december2026UserAgentPresetsResolveAndPreserveSafariVersion() {
    val mobile =
      BrowserTabManager.resolveCleanChromeUserAgent(
        "https://example.com",
        AppSettingsDto(activeHttpsUa = "chrome_android"),
      )
    assertEquals(
      "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Mobile Safari/537.36",
      mobile,
    )

    val desktop =
      BrowserTabManager.resolveCleanChromeUserAgent(
        "https://example.com",
        AppSettingsDto(activeHttpsUa = "chrome_desktop"),
      )
    assertEquals(
      "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36",
      desktop,
    )

    val edge =
      BrowserTabManager.resolveCleanChromeUserAgent(
        "https://example.com",
        AppSettingsDto(activeHttpsUa = "edge"),
      )
    assertTrue(edge.contains("Chrome/159.0.0.0"))
    assertTrue(edge.contains("EdgA/159.0.0.0"))

    val ffMobile =
      BrowserTabManager.resolveCleanChromeUserAgent(
        "https://example.com",
        AppSettingsDto(activeHttpsUa = "firefox_android"),
      )
    assertTrue(ffMobile.contains("Firefox/162.0"))

    val ffDesktop =
      BrowserTabManager.resolveCleanChromeUserAgent(
        "https://example.com",
        AppSettingsDto(activeHttpsUa = "firefox_desktop"),
      )
    assertTrue(ffDesktop.contains("Firefox/162.0"))

    val safari =
      BrowserTabManager.resolveCleanChromeUserAgent(
        "https://example.com",
        AppSettingsDto(activeHttpsUa = "safari"),
      )
    assertTrue(safari.contains("Version/27.3"))
  }

  @Test
  fun legacyUserAgentMigratesWhileCustomUserAgentStaysUntouched() {
    val custom =
      CustomUserAgentDto(
        id = "my_custom_1",
        name = "Custom Browser",
        value = "MyCustomClient/2.1 (Android)",
      )
    val migrated =
      BrowserTabManager.normalizeLegacyUaSelection("Chrome Android " + 134, listOf(custom))
    assertEquals("chrome_android", migrated)

    val preserved =
      BrowserTabManager.normalizeLegacyUaSelection("my_custom_1", listOf(custom))
    assertEquals("my_custom_1", preserved)
  }

  @Test
  fun lazyBrowserTabManagerStartsWithZeroInitializedTabs() {
    val manager = BrowserTabManager()
    assertFalse(manager.state.value.initialized)
    assertTrue(manager.state.value.tabs.isEmpty())
    assertEquals(null, manager.getActiveWebView())
  }

  @Test
  fun adaptiveIntegrityTelemetryAndChecksumsDeserializeCleanly() {
    val payload =
      """{
        "engine_version":"1.0.0",
        "initialized":true,
        "tasks":[{
          "id":"task-1",
          "name":"archive.iso",
          "url":"https://cdn.example.com/archive.iso",
          "final_path":"/storage/emulated/0/Download/One for all/archive.iso",
          "protocol":"http",
          "status":"completed",
          "total_bytes":1073741824,
          "downloaded_bytes":1073741824,
          "computed_checksums":{
            "crc32c":"e3069283",
            "blake3":"af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
            "sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
          },
          "integrity":{
            "tier_id":"tier1_blake3_bao",
            "active_protocol_name":"Tier 1 · BLAKE3 / BAO 16 KiB Merkle",
            "repair_unit_bytes":16384,
            "verified_blocks":65536,
            "repaired_blocks":2,
            "bytes_saved_by_pinpoint_repair":8355840,
            "etag_guard_active":true,
            "zero_reread_crc32c_verified":true,
            "version_change_detected":false,
            "active_mirror_url":"https://mirror.example.org/archive.iso"
          }
        }],
        "settings":{
          "auto_checksum_algo":"auto",
          "piece_size_bytes":0,
          "adaptive_integrity_enabled":true,
          "etag_if_range_guard":true,
          "cross_mirror_failover_repair":true
        }
      }"""
    val snapshot = NativeRustBridge.json.decodeFromString<EngineSnapshotDto>(payload)
    assertEquals(1, snapshot.tasks.size)
    val task = snapshot.tasks.first()
    assertEquals("e3069283", task.computedChecksums.crc32c)
    assertEquals(
      "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
      task.computedChecksums.blake3,
    )
    assertEquals("tier1_blake3_bao", task.integrity.tierId)
    assertEquals(16384L, task.integrity.repairUnitBytes)
    assertEquals(65536L, task.integrity.verifiedBlocks)
    assertEquals(2L, task.integrity.repairedBlocks)
    assertEquals(8355840L, task.integrity.bytesSavedByPinpointRepair)
    assertTrue(task.integrity.etagGuardActive)
    assertTrue(task.integrity.zeroRereadCrc32cVerified)
    assertFalse(task.integrity.versionChangeDetected)
    assertEquals("https://mirror.example.org/archive.iso", task.integrity.activeMirrorUrl)
    assertEquals("auto", snapshot.settings.autoChecksumAlgo)
    assertEquals(0L, snapshot.settings.pieceSizeBytes)
    assertTrue(snapshot.settings.adaptiveIntegrityEnabled)
    assertTrue(snapshot.settings.etagIfRangeGuard)
    assertTrue(snapshot.settings.crossMirrorFailoverRepair)
    assertEquals(
      "16 KiB",
      com.oneforall.oneforall.ui.Formatters.formatBinaryBlockSize(task.integrity.repairUnitBytes),
    )
    assertEquals(
      "BLAKE3 Bao · 16 KiB Merkle",
      com.oneforall.oneforall.ui.Formatters.formatNegotiatedProtocolBadge(
        task.integrity.tierId,
        task.integrity.activeProtocolName,
      ),
    )
  }

  @Test
  fun postChecksumReportAndSettingsDeserializeCleanly() {
    val payload =
      """{
        "engine_version":"1.0.0",
        "initialized":true,
        "tasks":[{
          "id":"task-2",
          "name":"firmware.bin",
          "url":"https://cdn.example.com/firmware.bin",
          "final_path":"/storage/emulated/0/Download/One for all/firmware.bin",
          "protocol":"http",
          "status":"completed",
          "total_bytes":524288000,
          "downloaded_bytes":524288000,
          "post_checksum_report":{
            "algorithm_used":"sha256",
            "expected_hash":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "computed_hash":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "verification_time_ms":312,
            "throughput_mbps":1602.5,
            "status":"repaired_and_verified",
            "repair_stage_used":"stage2_risk_scored_segments",
            "repaired_bytes":33554432,
            "repair_attempts":1,
            "detail_message":"Repaired 33554432 bytes via stage2_risk_scored_segments",
            "zero_reread":false
          }
        }],
        "settings":{
          "post_checksum_enabled":true,
          "post_checksum_algo":"blake3",
          "post_checksum_auto_repair":true,
          "post_checksum_max_repair_attempts":3,
          "post_checksum_always_compute_blake3":true
        }
      }"""
    val snapshot = NativeRustBridge.json.decodeFromString<EngineSnapshotDto>(payload)
    val report = snapshot.tasks.first().postChecksumReport
    assertTrue(report != null)
    assertEquals("sha256", report!!.algorithmUsed)
    assertEquals("repaired_and_verified", report.status)
    assertEquals("stage2_risk_scored_segments", report.repairStageUsed)
    assertEquals(33554432L, report.repairedBytes)
    assertEquals(1, report.repairAttempts)
    assertEquals(312L, report.verificationTimeMs)
    assertFalse(report.zeroReread)
    assertTrue(snapshot.settings.postChecksumEnabled)
    assertEquals("blake3", snapshot.settings.postChecksumAlgo)
    assertTrue(snapshot.settings.postChecksumAutoRepair)
    assertEquals(3, snapshot.settings.postChecksumMaxRepairAttempts)
    assertTrue(snapshot.settings.postChecksumAlwaysComputeBlake3)
  }

  @Test
  fun postChecksumFormattersProduceExpectedDisplayLabels() {
    assertEquals(
      "CRC32C (0ms In-Flight)",
      com.oneforall.oneforall.ui.Formatters.formatChecksumAlgorithmLabel("crc32c", zeroReread = true),
    )
    assertEquals(
      "BLAKE3 (NEON)",
      com.oneforall.oneforall.ui.Formatters.formatChecksumAlgorithmLabel("blake3", zeroReread = false),
    )
    assertEquals(
      "SHA-256",
      com.oneforall.oneforall.ui.Formatters.formatChecksumAlgorithmLabel("sha256", zeroReread = false),
    )
    assertEquals(
      "Verified in <1 ms · 0-Re-Read",
      com.oneforall.oneforall.ui.Formatters.formatVerificationSpeedSummary(0L, 0.0, zeroReread = true),
    )
    assertEquals(
      "Verified in 42 ms · 2,410 MB/s",
      com.oneforall.oneforall.ui.Formatters.formatVerificationSpeedSummary(42L, 2410.2, zeroReread = false),
    )
    assertEquals(
      "Risk-Scored Segment Repair",
      com.oneforall.oneforall.ui.Formatters.formatRepairStageLabel("stage2_risk_scored_segments"),
    )
    assertEquals(
      "SHA-256 / BLAKE3",
      com.oneforall.oneforall.ui.Formatters.hintChecksumFormatLabel(
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
      ),
    )
    assertEquals(
      "BLAKE3",
      com.oneforall.oneforall.ui.Formatters.hintChecksumFormatLabel(
        "blake3:af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
      ),
    )
    assertEquals(
      "CRC32 / CRC32C",
      com.oneforall.oneforall.ui.Formatters.hintChecksumFormatLabel("e3069283"),
    )
  }

  @Test
  fun binarySnapshotReaderDecodesLittleEndianFrameAndMergesProgress() {
    val reader = com.oneforall.oneforall.nativebridge.NativeSnapshotReader()
    val buf = java.nio.ByteBuffer.allocateDirect(4096).order(java.nio.ByteOrder.LITTLE_ENDIAN)

    fun writeStr(s: String) {
      val bytes = s.toByteArray(Charsets.UTF_8)
      buf.putShort(bytes.size.toShort())
      buf.put(bytes)
    }

    // Header (20 bytes)
    buf.putInt(com.oneforall.oneforall.nativebridge.NativeSnapshotReader.SNAPSHOT_MAGIC)
    buf.putShort(com.oneforall.oneforall.nativebridge.NativeSnapshotReader.SNAPSHOT_FORMAT_VERSION.toShort())
    buf.putShort(com.oneforall.oneforall.nativebridge.NativeSnapshotReader.FLAG_ENGINE_INITIALIZED.toShort())
    buf.putLong(42L)
    buf.putInt(1)

    // Task record (46 fixed bytes + 5 u16-length UTF-8 strings)
    buf.put(0.toByte()) // downloading
    buf.put(2.toByte()) // youtube
    buf.putShort(16.toShort()) // active conns
    buf.putLong(50_000_000L) // downloaded
    buf.putLong(100_000_000L) // total
    buf.putLong(12_500_000L) // speed_bps
    buf.putLong(4L) // eta_secs
    buf.putLong(1_700_000_000_000L) // created_at_ms
    buf.put(0.toByte()) // is_hidden_child
    buf.put(0.toByte()) // is_muxing
    writeStr("vid_123")
    writeStr("4K Sample — 日本語.mkv")
    writeStr("/storage/emulated/0/Download/One for all/4K Sample.mkv")
    writeStr("https://www.youtube.com/watch?v=Mmw-PpWhKFg")
    writeStr("")
    buf.flip()

    val frame = reader.decodeFromBuffer(buf)
    assertTrue(frame != null)
    assertTrue(frame!!.initialized)
    assertFalse(frame.contendedRetry)
    assertEquals(42L, frame.versionSeq)
    assertEquals(1, frame.tasks.size)
    val rec = frame.tasks.first()
    assertEquals("vid_123", rec.id)
    assertEquals("4K Sample — 日本語.mkv", rec.name)
    assertEquals("downloading", rec.status)
    assertEquals("youtube", rec.protocol)
    assertEquals(16, rec.activeConnections)
    assertEquals(50_000_000L, rec.downloadedBytes)
    assertEquals(100_000_000L, rec.totalBytes)
    assertEquals(12_500_000L, rec.speedBps)
    assertEquals(4L, rec.etaSeconds)
    assertEquals(1_700_000_000L, rec.createdAtEpoch)
    assertEquals(null, rec.errorMessage)

    // Verify merge preserves segment & checksum fields without JSON parsing
    val existingSegment =
      com.oneforall.oneforall.nativebridge.SegmentProgressDto(connectionIndex = 0, status = "active")
    val existing =
      EngineSnapshotDto(
        initialized = true,
        tasks =
          listOf(
            com.oneforall.oneforall.nativebridge.DownloadTaskDto(
              id = "vid_123",
              name = "4K Sample — 日本語.mkv",
              url = rec.url,
              finalPath = rec.finalPath,
              protocol = "youtube",
              status = "downloading",
              totalBytes = 100_000_000L,
              downloadedBytes = 10_000_000L,
              segments = listOf(existingSegment),
            )
          ),
      )
    val merged = reader.tryMergeIntoSnapshot(existing, frame)
    assertTrue(merged != null)
    assertEquals(1, merged!!.activeDownloads)
    assertEquals(12_500_000L, merged.totalSpeedBps)
    assertEquals(50_000_000L, merged.tasks.first().downloadedBytes)
    assertEquals(1, merged.tasks.first().segments.size)

    // Structural change (status flip) returns null to trigger a single full snapshot sync
    val completedFrame = frame.copy(tasks = listOf(rec.copy(status = "completed")))
    assertEquals(null, reader.tryMergeIntoSnapshot(merged, completedFrame))
  }

  @Test
  fun binarySnapshotReaderRejectsInvalidMagic() {
    val reader = com.oneforall.oneforall.nativebridge.NativeSnapshotReader()
    val buf = java.nio.ByteBuffer.allocateDirect(64).order(java.nio.ByteOrder.LITTLE_ENDIAN)
    buf.putInt(0xDEADBEEF.toInt())
    buf.putShort(1.toShort())
    buf.putShort(1.toShort())
    buf.putLong(1L)
    buf.putInt(0)
    buf.flip()
    assertEquals(null, reader.decodeFromBuffer(buf))
  }
}
