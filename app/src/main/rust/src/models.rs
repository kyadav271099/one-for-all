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
pub const DEFAULT_MAX_FILENAME_STEM_CHARS: usize = 140;

pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Authoritative filename sanitizer and word-boundary truncator for all downloads.
/// Preserves commas, apostrophes, parentheses, brackets, hyphens, periods, `+`, `&`, and spaces;
/// maps `|` and `:` to `" - "` (collapsing `" - - "` -> `" - "`); maps `/` and `\` to `"-"` when
/// sandwiched between alphanumeric characters (e.g. `K/DA` -> `K-DA`, `POP/STARS` -> `POP-STARS`)
/// or space otherwise; strips double quotes `"` and illegal filesystem/control characters;
/// preserves quality suffixes (`_2160p`) and extensions (`.mp4`/`.webm`/`.m4a`/`.video.part`).
pub fn sanitize_download_filename(raw: &str, max_stem_chars: usize) -> String {
    let trimmed_raw = raw.trim();
    if trimmed_raw.is_empty() {
        return String::new();
    }

    let chars: Vec<char> = trimmed_raw
        .chars()
        .map(|c| match c {
            '\u{2019}' | '\u{2018}' | '\u{02BC}' => '\'',
            _ => c,
        })
        .collect();
    let mut cleaned = String::with_capacity(trimmed_raw.len() + 16);

    for (idx, &ch) in chars.iter().enumerate() {
        if ch == '\0' || ch.is_control() {
            continue;
        }
        match ch {
            '"' | '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{00AB}' | '\u{00BB}' | '`'
            | '*' | '?' | '<' | '>' => continue,
            '|' | ':' => cleaned.push_str(" - "),
            '/' | '\\' => {
                let prev_alnum = idx > 0 && chars[idx - 1].is_alphanumeric();
                let next_alnum = idx + 1 < chars.len() && chars[idx + 1].is_alphanumeric();
                if prev_alnum && next_alnum {
                    cleaned.push('-');
                } else {
                    cleaned.push(' ');
                }
            }
            c if c.is_whitespace() => {
                if !cleaned.ends_with(' ') {
                    cleaned.push(' ');
                }
            }
            c => cleaned.push(c),
        }
    }

    // Collapse runs of whitespace and repeated " - - " dash separators cleanly.
    let mut collapsed = String::with_capacity(cleaned.len());
    let mut prev_space = false;
    for ch in cleaned.chars() {
        if ch == ' ' {
            if !prev_space {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(ch);
            prev_space = false;
        }
    }
    while collapsed.contains(" - - ") {
        collapsed = collapsed.replace(" - - ", " - ");
    }
    collapsed = collapsed.replace(" - ,", ",");
    collapsed = collapsed.replace(" ,", ",");

    let cleaned = collapsed.trim().trim_matches('.').to_string();
    if cleaned.is_empty() {
        return String::new();
    }

    let (stem_raw, ext_suffix) = split_filename_and_extension(&cleaned);
    let (base_part, quality_suffix) = split_trailing_quality_suffix(stem_raw);

    let max_base = max_stem_chars
        .saturating_sub(quality_suffix.chars().count())
        .max(12);
    // Reserve 16 bytes inside Linux/Android NAME_MAX (255) for ` (99)` + `.mux.tmp`.
    let max_base_bytes = 239usize
        .saturating_sub(ext_suffix.len())
        .saturating_sub(quality_suffix.len())
        .max(24);
    let truncated_base = truncate_utf8_clean(base_part, max_base, max_base_bytes);
    let balanced_base = strip_unclosed_delimiters(&truncated_base);

    let final_base = balanced_base
        .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '-' | '_' | '.' | ','))
        .trim_start_matches(|c: char| c.is_whitespace() || c == '.' || c == '-');

    let mut out = String::with_capacity(
        final_base.len() + quality_suffix.len() + ext_suffix.len(),
    );
    if !final_base.is_empty() {
        out.push_str(final_base);
    }
    if !quality_suffix.is_empty() {
        if out.is_empty() {
            out.push_str(quality_suffix.trim_start_matches('_'));
        } else {
            out.push_str(quality_suffix);
        }
    }
    if out.is_empty() {
        return String::new();
    }
    out.push_str(ext_suffix);
    out
}

fn split_filename_and_extension(name: &str) -> (&str, &str) {
    let lower = name.to_ascii_lowercase();
    for compound in [".video.part", ".audio.part", ".tar.gz", ".tar.xz", ".tar.bz2"] {
        if lower.ends_with(compound) && name.len() > compound.len() {
            let idx = name.len() - compound.len();
            if name.is_char_boundary(idx) {
                return (&name[..idx], &name[idx..]);
            }
        }
    }

    if let Some(dot_idx) = name.rfind('.') {
        let ext = &name[dot_idx + 1..];
        if dot_idx > 0
            && !ext.is_empty()
            && ext.len() <= 10
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return (&name[..dot_idx], &name[dot_idx..]);
        }
    }
    (name, "")
}

/// Detects a trailing quality or stream tag like `_2160p`, `_1080p60`, `_720p`, `_480p`,
/// `_128kbps`, `_direct`, `_hls_stream`, `_hls`, `_dash`, `_source`, `_orig`, or `_original`
/// so UTF-8 truncation and balanced-delimiter cleanup preserve the suffix intact.
pub(crate) fn split_trailing_quality_suffix(stem: &str) -> (&str, &str) {
    let lower = stem.to_ascii_lowercase();
    for multi in ["_hls_stream", "_dash_stream"] {
        if lower.ends_with(multi) && stem.len() > multi.len() {
            let idx = stem.len() - multi.len();
            if stem.is_char_boundary(idx) {
                return (&stem[..idx], &stem[idx..]);
            }
        }
    }
    if let Some(us_idx) = stem.rfind('_') {
        let tail = &stem[us_idx + 1..];
        if !tail.is_empty() && tail.len() <= 12 && looks_like_quality_token(tail) {
            return (&stem[..us_idx], &stem[us_idx..]);
        }
    }
    (stem, "")
}

fn looks_like_quality_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    if let Some(pos_p) = lower.find('p') {
        let digits_before = &lower[..pos_p];
        let after = &lower[pos_p + 1..];
        if !digits_before.is_empty()
            && digits_before.len() <= 4
            && digits_before.chars().all(|c| c.is_ascii_digit())
            && (after.is_empty() || after.chars().all(|c| c.is_ascii_digit()))
        {
            return true;
        }
    }
    if let Some(num) = lower.strip_suffix("kbps") {
        if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    matches!(
        lower.as_str(),
        "4k" | "8k" | "hd" | "fhd" | "uhd" | "audio" | "hls" | "dash" | "direct" | "source" | "orig" | "original"
    )
}

fn truncate_utf8_clean(input: &str, max_chars: usize, max_bytes: usize) -> String {
    let char_count = input.chars().count();
    if char_count <= max_chars && input.len() <= max_bytes {
        return input.to_string();
    }
    let char_cut_byte = input
        .char_indices()
        .nth(max_chars)
        .map(|(i, _)| i)
        .unwrap_or(input.len());
    let mut cut_byte = char_cut_byte.min(max_bytes).min(input.len());
    while cut_byte > 0 && !input.is_char_boundary(cut_byte) {
        cut_byte -= 1;
    }
    let slice = &input[..cut_byte];

    // If the cut already lands on a clean word boundary, preserve the full word.
    let ends_on_word_boundary = input[cut_byte..]
        .chars()
        .next()
        .map(|c| c.is_whitespace() || c == '-' || c == '_')
        .unwrap_or(true);
    if ends_on_word_boundary {
        return slice.to_string();
    }

    // Snap back cleanly to a space or hyphen within the back half to avoid mid-word cuts.
    let min_keep_bytes = cut_byte / 2;
    if let Some(sep_idx) = slice.rfind(|c: char| c.is_whitespace() || c == '-' || c == '_') {
        if sep_idx >= min_keep_bytes {
            return slice[..sep_idx].to_string();
        }
    }
    slice.to_string()
}

fn strip_unclosed_delimiters(input: &str) -> String {
    let mut stack: Vec<(char, usize)> = Vec::new();
    let mut earliest_unmatched_close: Option<usize> = None;

    for (idx, ch) in input.char_indices() {
        match ch {
            '(' | '[' | '{' => stack.push((ch, idx)),
            ')' => {
                if stack.last().map(|(c, _)| *c == '(').unwrap_or(false) {
                    stack.pop();
                } else if earliest_unmatched_close.is_none() {
                    earliest_unmatched_close = Some(idx);
                }
            }
            ']' => {
                if stack.last().map(|(c, _)| *c == '[').unwrap_or(false) {
                    stack.pop();
                } else if earliest_unmatched_close.is_none() {
                    earliest_unmatched_close = Some(idx);
                }
            }
            '}' => {
                if stack.last().map(|(c, _)| *c == '{').unwrap_or(false) {
                    stack.pop();
                } else if earliest_unmatched_close.is_none() {
                    earliest_unmatched_close = Some(idx);
                }
            }
            _ => {}
        }
    }

    if let Some(&(_, first_open_idx)) = stack.first() {
        let prefix = input[..first_open_idx].trim();
        if !prefix.is_empty() {
            return prefix.to_string();
        }
    }

    if earliest_unmatched_close.is_some() {
        return input
            .chars()
            .filter(|c| !matches!(c, '(' | ')' | '[' | ']' | '{' | '}'))
            .collect();
    }

    input.to_string()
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
    #[serde(default)]
    pub current_byte: u64,
    #[serde(default)]
    pub cumulative_downloaded_bytes: u64,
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
    #[serde(default)]
    pub eta_seconds: Option<u64>,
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
    #[serde(default)]
    pub internal_hidden: bool,
    #[serde(default)]
    pub parent_task_id: Option<String>,
    #[serde(default)]
    pub child_task_id: Option<String>,
    #[serde(default)]
    pub storage_path: Option<String>,
    #[serde(default)]
    pub youtube_video_id: Option<String>,
    #[serde(default)]
    pub active_connections: u16,
    #[serde(default)]
    pub target_connections: u16,
    #[serde(default)]
    pub avg_speed_bps: u64,
    #[serde(default)]
    pub speed_history_bps: Vec<u64>,
}

impl DownloadTask {
    /// Returns the active disk path written by workers (`.video.part` for unmuxed adaptive
    /// parent tasks while `final_path` holds the clean user-facing `.mp4` path).
    pub fn active_disk_path(&self) -> &str {
        self.storage_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.final_path)
    }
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
    #[serde(default = "default_true")]
    pub continue_downloads_screen_off: bool,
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
            continue_downloads_screen_off: true,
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
        let _ = self.sanitize_and_report_ua_migration();
    }

    /// Sanitizes settings and automatically migrates legacy built-in User-Agent entries
    /// (e.g., Chrome Android/Desktop < 159 or old Firefox/Edge/Safari built-ins) to canonical
    /// preset IDs while leaving every user-entered custom User-Agent untouched.
    /// Returns `true` when `active_http_ua` or `active_https_ua` was migrated.
    pub fn sanitize_and_report_ua_migration(&mut self) -> bool {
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
        let http_migrated =
            migrate_legacy_ua_selection(&mut self.active_http_ua, &self.custom_user_agents);
        let https_migrated =
            migrate_legacy_ua_selection(&mut self.active_https_ua, &self.custom_user_agents);
        self.adblock_disabled_domains.iter_mut().for_each(|d| {
            *d = d.trim().to_ascii_lowercase();
        });
        self.adblock_disabled_domains.retain(|d| !d.is_empty());
        self.adblock_disabled_domains.sort();
        self.adblock_disabled_domains.dedup();
        http_migrated || https_migrated
    }
}

fn parse_trailing_major(s: &str, prefix: &str) -> Option<u32> {
    let rest = s.strip_prefix(prefix)?.trim();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u32>().ok()
}

fn parse_token_major(s: &str, token: &str) -> Option<u32> {
    let start = s.find(token)? + token.len();
    let digits: String = s[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u32>().ok()
}

fn migrate_legacy_ua_selection(field: &mut String, custom_agents: &[CustomUserAgent]) -> bool {
    const CANONICAL_IDS: &[&str] = &[
        "chrome_android",
        "chrome_desktop",
        "tor_browser",
        "firefox_android",
        "firefox_desktop",
        "brave",
        "edge",
        "safari",
    ];
    let trimmed = field.trim();
    if trimmed.is_empty() {
        *field = "chrome_android".to_string();
        return true;
    }
    if CANONICAL_IDS.contains(&trimmed) {
        return false;
    }
    // Never overwrite any user-created custom User-Agent entry.
    if custom_agents
        .iter()
        .any(|ua| ua.id == trimmed || ua.name.eq_ignore_ascii_case(trimmed))
    {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let migrated_id: Option<&str> = if lower == "chrome android"
        || parse_trailing_major(&lower, "chrome_android_")
            .map(|v| v < 159)
            .unwrap_or(false)
        || parse_trailing_major(&lower, "chrome android ")
            .map(|v| v < 159)
            .unwrap_or(false)
        || parse_trailing_major(&lower, "chrome_")
            .map(|v| v < 159)
            .unwrap_or(false)
    {
        Some("chrome_android")
    } else if lower == "chrome desktop"
        || parse_trailing_major(&lower, "chrome_desktop_")
            .map(|v| v < 159)
            .unwrap_or(false)
        || parse_trailing_major(&lower, "chrome desktop ")
            .map(|v| v < 159)
            .unwrap_or(false)
    {
        Some("chrome_desktop")
    } else if lower == "firefox android"
        || parse_trailing_major(&lower, "firefox_android_")
            .map(|v| v < 162)
            .unwrap_or(false)
        || parse_trailing_major(&lower, "firefox android ")
            .map(|v| v < 162)
            .unwrap_or(false)
    {
        Some("firefox_android")
    } else if lower == "firefox desktop"
        || parse_trailing_major(&lower, "firefox_desktop_")
            .map(|v| v < 162)
            .unwrap_or(false)
        || parse_trailing_major(&lower, "firefox desktop ")
            .map(|v| v < 162)
            .unwrap_or(false)
    {
        Some("firefox_desktop")
    } else if lower == "microsoft edge"
        || lower == "edge android"
        || parse_trailing_major(&lower, "edge_android_")
            .map(|v| v < 159)
            .unwrap_or(false)
        || parse_trailing_major(&lower, "edge android ")
            .map(|v| v < 159)
            .unwrap_or(false)
    {
        Some("edge")
    } else if lower == "brave"
        || lower == "brave android"
        || parse_trailing_major(&lower, "brave_android_")
            .map(|v| v < 159)
            .unwrap_or(false)
        || parse_trailing_major(&lower, "brave android ")
            .map(|v| v < 159)
            .unwrap_or(false)
    {
        Some("brave")
    } else if lower == "safari"
        || lower == "safari ios"
        || parse_trailing_major(&lower, "safari_ios_")
            .map(|v| v < 27)
            .unwrap_or(false)
    {
        Some("safari")
    } else if trimmed.contains("Android 15; Pixel 9")
        && trimmed.contains("Mobile Safari/537.36")
        && !trimmed.contains("Edg")
        && parse_token_major(trimmed, "Chrome/")
            .map(|v| v < 159)
            .unwrap_or(false)
    {
        Some("chrome_android")
    } else if trimmed.contains("Windows NT 10.0; Win64; x64")
        && trimmed.contains("Safari/537.36")
        && parse_token_major(trimmed, "Chrome/")
            .map(|v| v < 159)
            .unwrap_or(false)
    {
        if trimmed.contains("Edg/") {
            Some("edge")
        } else {
            Some("chrome_desktop")
        }
    } else if trimmed.contains("Android 15; Mobile; rv:")
        && parse_token_major(trimmed, "Firefox/")
            .map(|v| v < 162)
            .unwrap_or(false)
    {
        Some("firefox_android")
    } else if trimmed.contains("X11; Linux x86_64; rv:")
        && parse_token_major(trimmed, "Firefox/")
            .map(|v| v < 162)
            .unwrap_or(false)
    {
        Some("firefox_desktop")
    } else if trimmed.contains("Macintosh; Intel Mac OS X 14_7_4")
        && trimmed.contains("Version/18.3 Safari/605.1.15")
    {
        Some("safari")
    } else {
        None
    };

    if let Some(target) = migrated_id {
        if field.as_str() != target {
            *field = target.to_string();
            return true;
        }
    }
    false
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
