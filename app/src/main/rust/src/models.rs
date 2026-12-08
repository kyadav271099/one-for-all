use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const DEFAULT_DOWNLOAD_DIR: &str = "/storage/emulated/0/Download/One for all";
pub const DEFAULT_CONNECTIONS: u8 = 16;
pub const MIN_CONNECTIONS: u8 = 1;
pub const MAX_CONNECTIONS: u8 = 32;
/// `0` denotes fully adaptive 4-tier block sizing (`16 KiB` / `180 KiB` / `64 KiB..2 MiB`).
pub const ADAPTIVE_PIECE_SIZE_AUTO: u64 = 0;
pub const DEFAULT_ORBOT_SOCKS_HOST: &str = "127.0.0.1";
pub const DEFAULT_ORBOT_SOCKS_PORT: u16 = 9050;
pub const DEFAULT_ORBOT_HTTP_PORT: u16 = 8118;

pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadProtocol {
    #[default]
    #[serde(
        rename = "http",
        alias = "Http",
        alias = "HTTP",
        alias = "https",
        alias = "HTTPS",
        alias = ""
    )]
    Http,
    #[serde(
        rename = "hls",
        alias = "Hls",
        alias = "HLS",
        alias = "m3u8",
        alias = "M3U8"
    )]
    Hls,
    #[serde(
        rename = "youtube",
        alias = "you_tube",
        alias = "YouTube",
        alias = "YOUTUBE",
        alias = "yt"
    )]
    YouTube,
    #[serde(
        rename = "torrent",
        alias = "Torrent",
        alias = "TORRENT",
        alias = "bittorrent",
        alias = "magnet"
    )]
    Torrent,
    #[serde(
        rename = "aria2",
        alias = "Aria2",
        alias = "ARIA2",
        alias = "aria2c"
    )]
    Aria2,
    #[serde(rename = "ed2k", alias = "Ed2k", alias = "ED2K")]
    Ed2k,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStatus {
    Downloading,
    Paused,
    Completed,
    Failed,
    Verifying,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentStatus {
    Active,
    Connecting,
    Stolen,
    Completed,
    Retrying,
    Idle,
}

impl SegmentStatus {
    pub fn as_u8(self) -> u8 {
        match self {
            SegmentStatus::Active => 0,
            SegmentStatus::Connecting => 1,
            SegmentStatus::Stolen => 2,
            SegmentStatus::Completed => 3,
            SegmentStatus::Retrying => 4,
            SegmentStatus::Idle => 5,
        }
    }

    pub fn from_u8(value: u8) -> Self {
        match value {
            0 => SegmentStatus::Active,
            1 => SegmentStatus::Connecting,
            2 => SegmentStatus::Stolen,
            3 => SegmentStatus::Completed,
            4 => SegmentStatus::Retrying,
            _ => SegmentStatus::Idle,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksumAlgorithm {
    None,
    Auto,
    Crc32,
    Md5,
    Sha1,
    Sha256,
    Crc32c,
    Blake3,
    Sha512,
}

impl ChecksumAlgorithm {
    pub fn cpp_abi_code(self) -> Option<i32> {
        match self {
            ChecksumAlgorithm::Crc32 => Some(0),
            ChecksumAlgorithm::Md5 => Some(1),
            ChecksumAlgorithm::Sha1 => Some(2),
            ChecksumAlgorithm::Sha256 => Some(3),
            ChecksumAlgorithm::Crc32c => Some(4),
            ChecksumAlgorithm::Blake3 | ChecksumAlgorithm::Auto => Some(5),
            ChecksumAlgorithm::Sha512 => Some(6),
            ChecksumAlgorithm::None => None,
        }
    }

    pub fn infer_from_hex(hex: &str) -> Self {
        match hex.trim().len() {
            8 => ChecksumAlgorithm::Crc32,
            32 => ChecksumAlgorithm::Md5,
            40 => ChecksumAlgorithm::Sha1,
            64 => ChecksumAlgorithm::Sha256,
            128 => ChecksumAlgorithm::Sha512,
            _ => ChecksumAlgorithm::None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputedChecksums {
    pub crc32: Option<String>,
    #[serde(default)]
    pub crc32c: Option<String>,
    pub md5: Option<String>,
    pub sha1: Option<String>,
    pub sha256: Option<String>,
    #[serde(default)]
    pub blake3: Option<String>,
    #[serde(default)]
    pub sha512: Option<String>,
}

impl ComputedChecksums {
    pub fn digest_for(&self, algo: ChecksumAlgorithm) -> Option<&str> {
        match algo {
            ChecksumAlgorithm::Crc32 => self.crc32.as_deref(),
            ChecksumAlgorithm::Crc32c => self.crc32c.as_deref(),
            ChecksumAlgorithm::Md5 => self.md5.as_deref(),
            ChecksumAlgorithm::Sha1 => self.sha1.as_deref(),
            ChecksumAlgorithm::Sha256 => self.sha256.as_deref(),
            ChecksumAlgorithm::Blake3 | ChecksumAlgorithm::Auto => {
                self.blake3.as_deref().or(self.crc32c.as_deref()).or(self.sha256.as_deref())
            }
            ChecksumAlgorithm::Sha512 => self.sha512.as_deref(),
            ChecksumAlgorithm::None => None,
        }
    }
}

/// Live telemetry counters for the 4-Tier Adaptive Merkle & Composable Verification Engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrityTelemetry {
    #[serde(default = "default_tier_id")]
    pub tier_id: String,
    #[serde(default = "default_protocol_name")]
    pub active_protocol_name: String,
    #[serde(default)]
    pub repair_unit_bytes: u64,
    #[serde(default)]
    pub verified_blocks: u64,
    #[serde(default)]
    pub repaired_blocks: u64,
    #[serde(default)]
    pub bytes_saved_by_pinpoint_repair: u64,
    #[serde(default)]
    pub etag_guard_active: bool,
    #[serde(default)]
    pub zero_reread_crc32c_verified: bool,
    #[serde(default)]
    pub version_change_detected: bool,
    #[serde(default)]
    pub active_mirror_url: Option<String>,
}

fn default_tier_id() -> String {
    "tier4_http_composable".to_string()
}

fn default_protocol_name() -> String {
    "Tier 4 · HTTP Composable + ETag Guard".to_string()
}

impl Default for IntegrityTelemetry {
    fn default() -> Self {
        Self {
            tier_id: default_tier_id(),
            active_protocol_name: default_protocol_name(),
            repair_unit_bytes: 0,
            verified_blocks: 0,
            repaired_blocks: 0,
            bytes_saved_by_pinpoint_repair: 0,
            etag_guard_active: false,
            zero_reread_crc32c_verified: false,
            version_change_detected: false,
            active_mirror_url: None,
        }
    }
}

/// Verification & smart auto-repair lifecycle status for post-download checksum validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostChecksumStatus {
    Verified,
    Mismatch,
    AutoRepairing,
    RepairedAndVerified,
    RepairFailed,
    Skipped,
}

/// Detailed telemetry for the Ultra-Fast Post-Download Checksum Verification & 3-Stage Auto-Repair Engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PostChecksumReport {
    pub algorithm_used: String,
    #[serde(default)]
    pub expected_hash: Option<String>,
    #[serde(default)]
    pub computed_hash: Option<String>,
    #[serde(default)]
    pub verification_time_ms: u64,
    #[serde(default)]
    pub throughput_mbps: f64,
    pub status: PostChecksumStatus,
    #[serde(default)]
    pub repair_stage_used: Option<String>,
    #[serde(default)]
    pub repaired_bytes: u64,
    #[serde(default)]
    pub repair_attempts: u32,
    #[serde(default)]
    pub detail_message: Option<String>,
    #[serde(default)]
    pub zero_reread: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PieceHashManifest {
    pub piece_size_bytes: u64,
    pub algorithm: ChecksumAlgorithm,
    pub piece_hashes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFileEntry {
    pub index: usize,
    pub relative_path: String,
    pub size_bytes: u64,
    pub downloaded_bytes: u64,
    pub selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentProgress {
    pub connection_index: u8,
    pub start_byte: u64,
    pub end_byte: u64,
    pub downloaded_bytes: u64,
    pub speed_bps: u64,
    pub status: SegmentStatus,
    pub retry_count: u32,
    pub last_error: Option<String>,
}

impl SegmentProgress {
    pub fn total_bytes(&self) -> u64 {
        if self.end_byte >= self.start_byte {
            self.end_byte - self.start_byte + 1
        } else {
            0
        }
    }

    pub fn current_offset(&self) -> u64 {
        self.start_byte.saturating_add(self.downloaded_bytes)
    }

    pub fn remaining_bytes(&self) -> u64 {
        let total = self.total_bytes();
        total.saturating_sub(self.downloaded_bytes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingMuxStatus {
    Pending,
    Muxing,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingMux {
    pub video_path: String,
    pub audio_path: String,
    pub output_path: String,
    pub video_task_id: String,
    pub audio_task_id: String,
    pub status: PendingMuxStatus,
    #[serde(default)]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnqueueResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl EnqueueResponse {
    pub fn success(task_id: String) -> Self {
        Self {
            ok: true,
            task_id: Some(task_id),
            error: None,
        }
    }

    pub fn failure(err: impl Into<String>) -> Self {
        Self {
            ok: false,
            task_id: None,
            error: Some(err.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadTask {
    pub id: String,
    pub name: String,
    pub url: String,
    pub final_path: String,
    pub protocol: DownloadProtocol,
    pub status: DownloadStatus,
    pub total_bytes: u64,
    pub downloaded_bytes: u64,
    pub speed_bps: u64,
    pub duration_secs: u64,
    pub created_at_epoch: u64,
    pub completed_at_epoch: Option<u64>,
    pub max_connections: u8,
    pub supports_range: bool,
    #[serde(default)]
    pub custom_headers: HashMap<String, String>,
    pub expected_checksum: Option<String>,
    #[serde(default = "default_checksum_algo_none")]
    pub expected_checksum_algo: ChecksumAlgorithm,
    #[serde(default)]
    pub computed_checksums: ComputedChecksums,
    #[serde(default)]
    pub piece_manifest: Option<PieceHashManifest>,
    #[serde(default)]
    pub integrity: IntegrityTelemetry,
    #[serde(default)]
    pub post_checksum_report: Option<PostChecksumReport>,
    #[serde(default)]
    pub pending_mux: Option<PendingMux>,
    #[serde(default)]
    pub files: Vec<TaskFileEntry>,
    #[serde(default)]
    pub segments: Vec<SegmentProgress>,
    #[serde(default)]
    pub error_message: Option<String>,
}

fn default_checksum_algo_none() -> ChecksumAlgorithm {
    ChecksumAlgorithm::None
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomUserAgent {
    pub id: String,
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackerSubscription {
    pub id: String,
    pub name: String,
    pub url: String,
    pub enabled: bool,
    pub last_updated_epoch: u64,
    pub tracker_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserFavorite {
    pub id: String,
    pub title: String,
    pub url: String,
    pub favicon_path: Option<String>,
    pub created_at_epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkType {
    Wifi,
    Cellular,
    Ethernet,
    Vpn,
    Unknown,
}

impl NetworkType {
    pub fn from_code(code: i32) -> Self {
        match code {
            1 => NetworkType::Wifi,
            2 => NetworkType::Cellular,
            3 => NetworkType::Ethernet,
            4 => NetworkType::Vpn,
            _ => NetworkType::Unknown,
        }
    }
}

/// Persisted user configuration. Strictly restores the user's exact last saved settings
/// with zero global preset profiles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    pub default_download_dir: String,
    pub default_connections: u8,
    pub max_concurrent_downloads: u8,
    #[serde(default = "default_true")]
    pub quic_enabled: bool,
    pub orbot_enabled: bool,
    pub orbot_socks_host: String,
    pub orbot_socks_port: u16,
    pub orbot_http_port: u16,
    pub active_http_ua: String,
    pub active_https_ua: String,
    pub custom_user_agents: Vec<CustomUserAgent>,
    pub auto_checksum_algo: ChecksumAlgorithm,
    /// `0` = automatic 4-tier adaptive block sizing (`16 KiB` .. `2 MiB`).
    #[serde(default)]
    pub piece_size_bytes: u64,
    #[serde(default = "default_true")]
    pub adaptive_integrity_enabled: bool,
    #[serde(default = "default_true")]
    pub etag_if_range_guard: bool,
    #[serde(default = "default_true")]
    pub cross_mirror_failover_repair: bool,
    #[serde(default = "default_true")]
    pub post_checksum_enabled: bool,
    #[serde(default = "default_checksum_algo_auto")]
    pub post_checksum_algo: ChecksumAlgorithm,
    #[serde(default = "default_true")]
    pub post_checksum_auto_repair: bool,
    #[serde(default = "default_max_post_repair_attempts")]
    pub post_checksum_max_repair_attempts: u32,
    #[serde(default = "default_true")]
    pub post_checksum_always_compute_blake3: bool,
    pub aria2_enabled: bool,
    pub yt_dlp_enabled: bool,
    pub ed2k_enabled: bool,
    pub adblock_global_enabled: bool,
    pub adblock_disabled_domains: Vec<String>,
    pub torrent_tracker_subscriptions: Vec<TrackerSubscription>,
    pub custom_trackers: Vec<String>,
    pub favorites: Vec<BrowserFavorite>,
}

fn default_true() -> bool {
    true
}

fn default_checksum_algo_auto() -> ChecksumAlgorithm {
    ChecksumAlgorithm::Auto
}

fn default_max_post_repair_attempts() -> u32 {
    2
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            default_download_dir: DEFAULT_DOWNLOAD_DIR.to_string(),
            default_connections: DEFAULT_CONNECTIONS,
            max_concurrent_downloads: 3,
            quic_enabled: true,
            orbot_enabled: false,
            orbot_socks_host: DEFAULT_ORBOT_SOCKS_HOST.to_string(),
            orbot_socks_port: DEFAULT_ORBOT_SOCKS_PORT,
            orbot_http_port: DEFAULT_ORBOT_HTTP_PORT,
            active_http_ua: "chrome_android".to_string(),
            active_https_ua: "chrome_android".to_string(),
            custom_user_agents: Vec::new(),
            auto_checksum_algo: ChecksumAlgorithm::Auto,
            piece_size_bytes: ADAPTIVE_PIECE_SIZE_AUTO,
            adaptive_integrity_enabled: true,
            etag_if_range_guard: true,
            cross_mirror_failover_repair: true,
            post_checksum_enabled: true,
            post_checksum_algo: ChecksumAlgorithm::Auto,
            post_checksum_auto_repair: true,
            post_checksum_max_repair_attempts: 2,
            post_checksum_always_compute_blake3: true,
            aria2_enabled: true,
            yt_dlp_enabled: true,
            ed2k_enabled: true,
            adblock_global_enabled: true,
            adblock_disabled_domains: Vec::new(),
            torrent_tracker_subscriptions: Vec::new(),
            custom_trackers: Vec::new(),
            favorites: Vec::new(),
        }
    }
}

impl AppSettings {
    pub fn sanitize(&mut self) {
        self.default_connections = self
            .default_connections
            .clamp(MIN_CONNECTIONS, MAX_CONNECTIONS);
        self.max_concurrent_downloads = self.max_concurrent_downloads.clamp(1, 16);
        self.post_checksum_max_repair_attempts =
            self.post_checksum_max_repair_attempts.clamp(1, 5);
        if self.default_download_dir.trim().is_empty() {
            self.default_download_dir = DEFAULT_DOWNLOAD_DIR.to_string();
        }
        if self.orbot_socks_host.trim().is_empty() {
            self.orbot_socks_host = DEFAULT_ORBOT_SOCKS_HOST.to_string();
        }
        if self.orbot_socks_port == 0 {
            self.orbot_socks_port = DEFAULT_ORBOT_SOCKS_PORT;
        }
        if self.orbot_http_port == 0 {
            self.orbot_http_port = DEFAULT_ORBOT_HTTP_PORT;
        }
        // Reset legacy fixed 4 MB piece setting to 0 (automatic 4-tier adaptive sizing)
        if self.piece_size_bytes == 4 * 1024 * 1024 {
            self.piece_size_bytes = ADAPTIVE_PIECE_SIZE_AUTO;
        }
        self.adblock_disabled_domains.iter_mut().for_each(|d| {
            *d = d.trim().to_ascii_lowercase();
        });
        self.adblock_disabled_domains.retain(|d| !d.is_empty());
        self.adblock_disabled_domains.sort();
        self.adblock_disabled_domains.dedup();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineSnapshot {
    pub engine_version: String,
    pub initialized: bool,
    pub active_downloads: u32,
    pub total_speed_bps: u64,
    pub quic_enabled: bool,
    pub tor_socks5h_enabled: bool,
    pub adblock_rules_loaded: u32,
    pub network_generation: u64,
    pub network_type: NetworkType,
    pub tasks: Vec<DownloadTask>,
    pub settings: AppSettings,
}
