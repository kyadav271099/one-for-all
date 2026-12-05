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
          "Mozilla/5.0 (Linux; Android 15; Pixel 9; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/134.0.6998.135 Mobile Safari/537.36",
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
    assertTrue(resolved.contains("Chrome/134.0.6998.135"))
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
}
