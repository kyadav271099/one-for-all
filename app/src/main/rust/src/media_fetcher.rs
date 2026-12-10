use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use futures_util::future::join_all;
use log::{info, warn};
use parking_lot::{Mutex, RwLock};
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    LAST_MODIFIED, USER_AGENT,
};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::watch;
use url::Url;

use crate::hls_downloader::{
    is_hls_mime, is_hls_url, looks_like_m3u8_body, probe_hls_playlist, verify_hls_variant_playable,
    HlsError,
};
use crate::models::{AppSettings, DownloadProtocol};
use crate::network::{is_onion_url, resolve_user_agent_for_url, NetworkManager};
use crate::protocols::{parse_ed2k_uri, run_supervised_tool, ProtocolError};
use crate::storage::{
    enforce_preserved_extension, extract_preserved_extension, normalize_extension,
};

const INNERTUBE_PLAYER_ENDPOINT: &str =
    "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const INNERTUBE_VISITOR_ENDPOINT: &str =
    "https://www.youtube.com/youtubei/v1/visitor_id?prettyPrint=false";
const SW_JS_DATA_ENDPOINT: &str = "https://www.youtube.com/sw.js_data";
const DEFAULT_YT_SIGNATURE_TIMESTAMP: u64 = 20793;
const MEDIA_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const PROBED_METADATA_TTL: Duration = Duration::from_secs(5 * 60);
const VISITOR_DATA_TTL: Duration = Duration::from_secs(20 * 60);
const TV_STS_CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const MAX_MEDIA_CACHE_ENTRIES: usize = 64;
const MAX_PROBED_METADATA_ENTRIES: usize = 128;
const MAX_FALLBACK_ENTRIES: usize = 64;
const ANDROID_VR_MAX_SPC_ROLLS: usize = 3;
const VERIFY_PROBE_WINDOW_BYTES: u64 = 4_095; // 4 KiB HTTP range probe window (0-4095)
const VERIFY_TAIL_MIN_CLEN_BYTES: u64 = 131_072; // Probe 75% tail whenever clen > 128 KiB
const MAX_VALID_VISITOR_DATA_BYTES: usize = 512;
const MAX_SHORT_VISITOR_DATA_BYTES: usize = 120;
const MIN_VALID_YT_STS: u64 = 18_000;
const MAX_VALID_YT_STS: u64 = 39_999;

/// Process-global 20-minute TTL cache for clean `WEB` `visitorData` (NEVER sent to mobile clients).
static WEB_VISITOR_DATA_CACHE: OnceLock<RwLock<Option<(String, Instant)>>> = OnceLock::new();

fn web_visitor_cache() -> &'static RwLock<Option<(String, Instant)>> {
    WEB_VISITOR_DATA_CACHE.get_or_init(|| RwLock::new(None))
}

pub const ANDROID_VR_YT_USER_AGENT: &str =
    "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip";
pub const ANDROID_VR_Q2_VERSION: &str = "1.62.27";
pub const ANDROID_VR_Q2_USER_AGENT: &str =
    "com.google.android.apps.youtube.vr.oculus/1.62.27 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip";
pub const ANDROID_VR_LEGACY_VERSION: &str = "1.56.21";
pub const ANDROID_VR_LEGACY_USER_AGENT: &str =
    "com.google.android.apps.youtube.vr.oculus/1.56.21 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip";
pub const IOS_YT_USER_AGENT: &str =
    "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_1 like Mac OS X;)";
pub const ANDROID_YT_USER_AGENT: &str =
    "com.google.android.youtube/20.10.38 (Linux; U; Android 15; Pixel 9 Pro) gzip";
pub const TV_YT_USER_AGENT: &str = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version";
pub const MWEB_YT_USER_AGENT: &str =
    "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Mobile Safari/537.36";
pub const WEB_SAFARI_YT_USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.6 Safari/605.1.15";
pub const WEB_YT_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

static CPN_NONCE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

/// Generates a randomized 16-char YouTube Client Playback Nonce (`cpn`) per InnerTube attempt.
fn generate_random_cpn() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x1234_5678_9ABC_DEF0);
    let seq = CPN_NONCE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    let mut state = now_ns ^ seq.rotate_left(17) ^ 0xA5A5_5A5A_F0F0_0F0F;
    if state == 0 {
        state = 0xDEAD_BEEF_CAFE_BABE;
    }
    let mut out = String::with_capacity(16);
    for _ in 0..16 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let idx = (state as usize) & 63;
        out.push(ALPHABET[idx] as char);
    }
    out
}

/// Dual-point verification outcome distinguishing true full-range streams from
/// ~60-second GVS-capped unauthenticated streams (`HeadOnlyCapped60s`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyTier {
    FullRangeVerified,
    HeadOnlyCapped60s,
    Rejected,
}

impl VerifyTier {
    pub fn as_str(self) -> &'static str {
        match self {
            VerifyTier::FullRangeVerified => "FullRangeVerified",
            VerifyTier::HeadOnlyCapped60s => "HeadOnlyCapped60s",
            VerifyTier::Rejected => "Rejected",
        }
    }
}

fn is_valid_visitor_data_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '%' | '=')
}

/// Validates a YouTube `visitorData` token (URL-safe base64 / percent-encoded protobuf, 16..=512 bytes)
/// so HTML/JSON fragments or malformed strings can NEVER poison InnerTube requests.
pub fn sanitize_visitor_data(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .trim();
    if trimmed.len() < 16 || trimmed.len() > MAX_VALID_VISITOR_DATA_BYTES {
        return None;
    }
    if !trimmed.chars().all(is_valid_visitor_data_char) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Validates a short (~48-char, 16..=120 byte) clean YouTube `visitorData` token suitable for
/// sharing across `ANDROID_VR`, `IOS`, `ANDROID`, and `TVHTML5` without tripping HTTP 400.
pub fn sanitize_short_visitor_data(raw: &str) -> Option<String> {
    let clean = sanitize_visitor_data(raw)?;
    if clean.len() <= MAX_SHORT_VISITOR_DATA_BYTES {
        Some(clean)
    } else {
        None
    }
}

/// Strictly validates YouTube `signatureTimestamp` (`sts`) to the 5-digit range `18_000..=39_999`,
/// rejecting bogus 8-digit WebView numbers (e.g. `20789001`).
pub fn sanitize_youtube_sts(raw: Option<u64>) -> Option<u64> {
    raw.filter(|&v| (MIN_VALID_YT_STS..=MAX_VALID_YT_STS).contains(&v))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SniffedMediaInput {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub cookie: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default, alias = "po_token")]
    pub pot: Option<String>,
    #[serde(default)]
    pub visitor_data: Option<String>,
    #[serde(default)]
    pub video_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub duration_secs: Option<u64>,
    #[serde(default)]
    pub thumbnail_url: Option<String>,
    #[serde(default, alias = "signature_timestamp")]
    pub sts: Option<u64>,
    #[serde(default)]
    pub client_version: Option<String>,
    #[serde(default)]
    pub hls_manifest_url: Option<String>,
    #[serde(default, alias = "playerJsUrl")]
    pub player_js_url: Option<String>,
    #[serde(default)]
    pub formats: Vec<Value>,
    #[serde(default)]
    pub adaptive_formats: Vec<Value>,
}

/// Accepts BOTH legacy `["https://..."]` JSON arrays and structured sniffed objects
/// `[{"url":"...","mime_type":"...","referer":"...","origin":"...","cookie":"...","user_agent":"..."}]`
/// as well as full WebView `/youtubei/v1/player` session JSON objects.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum SniffedMediaEntry {
    Structured(SniffedMediaInput),
    RawUrl(String),
}

impl SniffedMediaEntry {
    pub fn into_input(self) -> SniffedMediaInput {
        match self {
            SniffedMediaEntry::Structured(item) => item,
            SniffedMediaEntry::RawUrl(url) => SniffedMediaInput {
                url,
                ..SniffedMediaInput::default()
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaStreamFormat {
    pub itag: Option<u32>,
    pub url: String,
    pub audio_url: Option<String>,
    #[serde(default)]
    pub paired_audio_url: Option<String>,
    #[serde(default)]
    pub paired_audio_mime: Option<String>,
    #[serde(default)]
    pub paired_audio_bytes: u64,
    pub mime_type: String,
    pub container: String,
    pub quality_label: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<u32>,
    pub bitrate_bps: u64,
    pub content_length_bytes: u64,
    pub size_mb: f64,
    pub is_progressive: bool,
    pub has_video: bool,
    pub has_audio: bool,
    pub needs_ffmpeg_mux: bool,
    #[serde(default)]
    pub is_hls: bool,
    #[serde(default)]
    pub protocol: DownloadProtocol,
    pub codec: Option<String>,
    #[serde(default)]
    pub required_headers: HashMap<String, String>,
    #[serde(default)]
    pub is_capped_fallback: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaFetchResult {
    pub source_url: String,
    pub extractor: String,
    pub video_id: Option<String>,
    pub title: String,
    pub author: Option<String>,
    pub thumbnail_url: Option<String>,
    pub duration_secs: u64,
    pub progressive_streams: Vec<MediaStreamFormat>,
    pub adaptive_video_streams: Vec<MediaStreamFormat>,
    pub adaptive_audio_streams: Vec<MediaStreamFormat>,
    pub error: Option<String>,
}

impl MediaFetchResult {
    fn has_any_streams(&self) -> bool {
        !self.progressive_streams.is_empty()
            || !self.adaptive_video_streams.is_empty()
            || !self.adaptive_audio_streams.is_empty()
    }
}

/// Compact native URL metadata probe result returned by `nativeProbeDownloadUrl` so the
/// "Add Download" paste-link sheet immediately shows real filename, locked extension, size,
/// MIME type, range support, and YouTube quality options.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UrlProbeResult {
    pub ok: bool,
    pub is_media_page: bool,
    pub title: String,
    pub filename: String,
    pub base_name: String,
    pub extension: String,
    pub mime_type: String,
    pub total_bytes: u64,
    pub supports_range: bool,
    pub resolved_url: String,
    pub formats: Vec<MediaStreamFormat>,
    pub error: Option<String>,
}

/// 5-minute TTL cached HTTP/HTTPS/Tor probe metadata populated by `nativeProbeDownloadUrl`
/// and indexed under BOTH `original_url` and `resolved_url` so `SegmentEngine` skips
/// redundant initial `HTTP 206` probing completely at `t = 0ms`.
#[derive(Debug, Clone)]
pub struct ProbedDownloadInfo {
    pub original_url: String,
    pub resolved_url: String,
    pub filename: String,
    pub mime_type: String,
    pub total_bytes: u64,
    pub supports_range: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub probed_at: Instant,
}

/// Resolved fallback target returned to `SegmentEngine` when a `googlevideo.com` stream hits 403.
#[derive(Debug, Clone)]
pub struct YouTubeFallbackStream {
    pub url: String,
    pub protocol: DownloadProtocol,
    pub headers: HashMap<String, String>,
    pub is_hls: bool,
    pub description: String,
}

#[derive(Clone)]
struct YouTubeFallbackBundle {
    hls_manifest_url: Option<String>,
    hls_headers: HashMap<String, String>,
    hls_variants: Vec<MediaStreamFormat>,
    sniffed_video: Vec<MediaStreamFormat>,
    sniffed_audio: Vec<MediaStreamFormat>,
    pot: Option<String>,
    cached_at: Instant,
}

/// Live WebView-sniffed YouTube playback session (`po_token`/`pot=`, `visitor_data`, `sts`,
/// `client_version`, cookies, UA, `hls_manifest_url`, and cleaned `googlevideo.com/videoplayback`
/// streams) used to merge authenticated streams before cache lookup and self-heal mid-download
/// HTTP 403s in `SegmentEngine`.
#[derive(Debug, Clone)]
pub struct WebViewYouTubeSession {
    pub video_id: Option<String>,
    pub title: Option<String>,
    pub author: Option<String>,
    pub duration_secs: u64,
    pub thumbnail_url: Option<String>,
    pub pot: Option<String>,
    pub cookie: Option<String>,
    pub user_agent: Option<String>,
    pub visitor_data: Option<String>,
    pub sts: Option<u64>,
    pub client_version: Option<String>,
    pub hls_manifest_url: Option<String>,
    pub player_js_url: Option<String>,
    pub progressive: Vec<MediaStreamFormat>,
    pub adaptive_video: Vec<MediaStreamFormat>,
    pub adaptive_audio: Vec<MediaStreamFormat>,
    pub max_duration_secs: u64,
    pub updated_at: Instant,
}

impl WebViewYouTubeSession {
    fn has_useful_data(&self) -> bool {
        self.pot.is_some()
            || self.hls_manifest_url.is_some()
            || self.visitor_data.is_some()
            || self.sts.is_some()
            || self.player_js_url.is_some()
            || !self.progressive.is_empty()
            || !self.adaptive_video.is_empty()
            || !self.adaptive_audio.is_empty()
    }
}

struct CachedMediaEntry {
    result: MediaFetchResult,
    cached_at: Instant,
}

struct CachedHlsEntry {
    outcome: SingleProbeOutcome,
    cached_at: Instant,
}

struct InflightGuard<'a, T: Clone> {
    inflight: &'a DashMap<String, watch::Receiver<T>>,
    key: String,
    tx: watch::Sender<T>,
    final_value: Option<T>,
}

impl<T: Clone> InflightGuard<'_, T> {
    fn finish(mut self, value: T) {
        self.final_value = Some(value);
    }
}

impl<T: Clone> Drop for InflightGuard<'_, T> {
    fn drop(&mut self) {
        self.inflight.remove(&self.key);
        if let Some(val) = self.final_value.take() {
            let _ = self.tx.send(val);
        }
    }
}

struct InnerTubeClientProfile {
    profile_id: &'static str,
    name: &'static str,
    version: &'static str,
    client_header_id: &'static str,
    user_agent: &'static str,
    is_mobile: bool,
    include_third_party_embed: bool,
    include_sts: bool,
    allow_webview_client_version: bool,
    allow_webview_user_agent: bool,
    extra_client_fields: fn() -> Value,
}

/// Bulletproof 5-Stage YouTube InnerTube Extraction Ladder (stops immediately at FIRST
/// `FullRangeVerified` direct stream OR first+last segment-verified HLS manifest; NEVER stops
/// early on `HeadOnlyCapped60s`):
/// - Stage 1: `MWEB` (`2.20260201.01.00`, live WebView `poToken` + `visitorData` + `sts` + `Cookie` + batched V8 decipher)
/// - Stage 2: `ANDROID_VR` multi-roll `&spc=` escape (`1.65.10` Quest 3, `1.62.27` Quest 2, `1.56.21` Quest 3, up to 3 isolated `visitorData` rolls per profile)
/// - Stage 3: `IOS` (`20.10.4`) & `WEB_SAFARI` (`WEB` `2.20260201.01.00`, macOS Safari UA) — parses `hlsManifestUrl` master `.m3u8` + verifies first & last segment
/// - Stage 4: `TVHTML5` (`7.20250923.13.00`, `WATCH`) & `TVHTML5_SIMPLY_EMBEDDED_PLAYER` (`2.0`) with live 5-digit `sts` + batched V8 decipher
/// - Stage 5 (orchestrated after loop): On-demand WebView `poToken` mint fallback -> Stage 1 retry once.
const INNERTUBE_PROFILES: &[InnerTubeClientProfile] = &[
    InnerTubeClientProfile {
        profile_id: "MWEB",
        name: "MWEB",
        version: "2.20260201.01.00",
        client_header_id: "2",
        user_agent: MWEB_YT_USER_AGENT,
        is_mobile: false,
        include_third_party_embed: false,
        include_sts: true,
        allow_webview_client_version: true,
        allow_webview_user_agent: true,
        extra_client_fields: || {
            json!({
                "hl": "en",
                "gl": "US"
            })
        },
    },
    InnerTubeClientProfile {
        profile_id: "ANDROID_VR",
        name: "ANDROID_VR",
        version: "1.65.10",
        client_header_id: "28",
        user_agent: ANDROID_VR_YT_USER_AGENT,
        is_mobile: true,
        include_third_party_embed: false,
        include_sts: false,
        allow_webview_client_version: false,
        allow_webview_user_agent: false,
        extra_client_fields: || {
            json!({
                "deviceMake": "Oculus",
                "deviceModel": "Quest 3",
                "osName": "Android",
                "osVersion": "12L",
                "androidSdkVersion": 32,
                "hl": "en",
                "gl": "US"
            })
        },
    },
    InnerTubeClientProfile {
        profile_id: "ANDROID_VR_Q2",
        name: "ANDROID_VR",
        version: ANDROID_VR_Q2_VERSION,
        client_header_id: "28",
        user_agent: ANDROID_VR_Q2_USER_AGENT,
        is_mobile: true,
        include_third_party_embed: false,
        include_sts: false,
        allow_webview_client_version: false,
        allow_webview_user_agent: false,
        extra_client_fields: || {
            json!({
                "deviceMake": "Oculus",
                "deviceModel": "Quest 2",
                "osName": "Android",
                "osVersion": "12L",
                "androidSdkVersion": 32,
                "hl": "en",
                "gl": "US"
            })
        },
    },
    InnerTubeClientProfile {
        profile_id: "ANDROID_VR_LEGACY",
        name: "ANDROID_VR",
        version: ANDROID_VR_LEGACY_VERSION,
        client_header_id: "28",
        user_agent: ANDROID_VR_LEGACY_USER_AGENT,
        is_mobile: true,
        include_third_party_embed: false,
        include_sts: false,
        allow_webview_client_version: false,
        allow_webview_user_agent: false,
        extra_client_fields: || {
            json!({
                "deviceMake": "Oculus",
                "deviceModel": "Quest 3",
                "osName": "Android",
                "osVersion": "12L",
                "androidSdkVersion": 32,
                "hl": "en",
                "gl": "US"
            })
        },
    },
    InnerTubeClientProfile {
        profile_id: "IOS",
        name: "IOS",
        version: "20.10.4",
        client_header_id: "5",
        user_agent: IOS_YT_USER_AGENT,
        is_mobile: true,
        include_third_party_embed: false,
        include_sts: false,
        allow_webview_client_version: false,
        allow_webview_user_agent: false,
        extra_client_fields: || {
            json!({
                "deviceMake": "Apple",
                "deviceModel": "iPhone16,2",
                "osName": "iPhone",
                "osVersion": "18.3.1.22D72",
                "hl": "en",
                "gl": "US"
            })
        },
    },
    InnerTubeClientProfile {
        profile_id: "WEB_SAFARI",
        name: "WEB",
        version: "2.20260201.01.00",
        client_header_id: "1",
        user_agent: WEB_SAFARI_YT_USER_AGENT,
        is_mobile: false,
        include_third_party_embed: false,
        include_sts: true,
        allow_webview_client_version: false,
        allow_webview_user_agent: false,
        extra_client_fields: || {
            json!({
                "browserName": "Safari",
                "browserVersion": "17.6",
                "osName": "Macintosh",
                "osVersion": "10_15_7",
                "platform": "DESKTOP",
                "hl": "en",
                "gl": "US"
            })
        },
    },
    InnerTubeClientProfile {
        profile_id: "TVHTML5",
        name: "TVHTML5",
        version: "7.20250923.13.00",
        client_header_id: "7",
        user_agent: TV_YT_USER_AGENT,
        is_mobile: false,
        include_third_party_embed: false,
        include_sts: true,
        allow_webview_client_version: false,
        allow_webview_user_agent: false,
        extra_client_fields: || {
            json!({
                "clientScreen": "WATCH",
                "hl": "en",
                "gl": "US"
            })
        },
    },
    InnerTubeClientProfile {
        profile_id: "TVHTML5_SIMPLY_EMBEDDED_PLAYER",
        name: "TVHTML5_SIMPLY_EMBEDDED_PLAYER",
        version: "2.0",
        client_header_id: "85",
        user_agent: TV_YT_USER_AGENT,
        is_mobile: false,
        include_third_party_embed: true,
        include_sts: true,
        allow_webview_client_version: false,
        allow_webview_user_agent: false,
        extra_client_fields: || {
            json!({
                "clientScreen": "EMBED",
                "hl": "en",
                "gl": "US"
            })
        },
    },
    InnerTubeClientProfile {
        profile_id: "ANDROID",
        name: "ANDROID",
        version: "20.10.38",
        client_header_id: "3",
        user_agent: ANDROID_YT_USER_AGENT,
        is_mobile: true,
        include_third_party_embed: false,
        include_sts: false,
        allow_webview_client_version: false,
        allow_webview_user_agent: false,
        extra_client_fields: || {
            json!({
                "deviceMake": "Google",
                "deviceModel": "Pixel 9 Pro",
                "osName": "Android",
                "osVersion": "15",
                "androidSdkVersion": 35,
                "hl": "en",
                "gl": "US"
            })
        },
    },
];

/// Returns true if `url_str` targets Google/YouTube's GVS video CDN (`googlevideo.com`).
pub fn is_googlevideo_url(url_str: &str) -> bool {
    Url::parse(url_str.trim())
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .map(|host| host == "googlevideo.com" || host.ends_with(".googlevideo.com"))
        .unwrap_or_else(|| url_str.to_ascii_lowercase().contains("googlevideo.com"))
}

/// Extracts the YouTube client parameter (`c=IOS`, `c=ANDROID`, `c=ANDROID_VR`, `c=WEB`, etc.)
/// from either query parameters or `/c/<CLIENT>/` manifest path segments.
pub fn detect_googlevideo_client(url_str: &str) -> Option<String> {
    let parsed = Url::parse(url_str.trim()).ok()?;
    for (k, v) in parsed.query_pairs() {
        if k.eq_ignore_ascii_case("c") && !v.trim().is_empty() {
            return Some(v.trim().to_ascii_uppercase());
        }
    }
    let segs: Vec<&str> = parsed.path_segments()?.collect();
    for pair in segs.windows(2) {
        if pair[0].eq_ignore_ascii_case("c") && !pair[1].is_empty() {
            return Some(pair[1].to_ascii_uppercase());
        }
    }
    None
}

pub fn is_mobile_yt_client(client_name: &str) -> bool {
    matches!(
        client_name.to_ascii_uppercase().as_str(),
        "IOS" | "IOS_MUSIC" | "ANDROID" | "ANDROID_VR" | "ANDROID_MUSIC"
    )
}

pub fn is_mobile_googlevideo_url(url_str: &str) -> bool {
    if !is_googlevideo_url(url_str) {
        return false;
    }
    detect_googlevideo_client(url_str)
        .map(|c| is_mobile_yt_client(&c))
        .unwrap_or(false)
}

pub fn user_agent_for_yt_client(client_name: &str) -> &'static str {
    match client_name.to_ascii_uppercase().as_str() {
        "IOS" | "IOS_MUSIC" => IOS_YT_USER_AGENT,
        "ANDROID_VR" => ANDROID_VR_YT_USER_AGENT,
        "ANDROID" | "ANDROID_MUSIC" => ANDROID_YT_USER_AGENT,
        "TVHTML5" => TV_YT_USER_AGENT,
        "MWEB" => MWEB_YT_USER_AGENT,
        _ => WEB_YT_USER_AGENT,
    }
}

/// Strips poisoned web `Referer` / `Origin` / `Sec-*` / `Cookie` headers on mobile InnerTube
/// streams (`c=IOS`, `c=ANDROID`, `c=ANDROID_VR`) where GVS returns HTTP 403 whenever web headers
/// are sent, leaving ONLY the exact matching mobile `User-Agent`, `Accept: */*`, and
/// `Accept-Encoding: identity`. For `c=WEB` / `c=MWEB` WebView-sniffed streams, preserves
/// `Origin`, `Referer`, `Cookie`, and `User-Agent` alongside `Accept: */*` and
/// `Accept-Encoding: identity`. Always strips any caller-supplied `Range` header so GVS uses
/// native `&range=` query parameters exclusively.
pub fn sanitize_youtube_stream_headers(
    url_str: &str,
    headers: &HashMap<String, String>,
) -> HashMap<String, String> {
    if !is_googlevideo_url(url_str) {
        return headers.clone();
    }

    let client_tag = detect_googlevideo_client(url_str);
    let is_mobile = client_tag
        .as_deref()
        .map(is_mobile_yt_client)
        .unwrap_or(false);

    if is_mobile {
        let client_name = client_tag.as_deref().unwrap_or("IOS");
        let expected_ua = user_agent_for_yt_client(client_name);
        let mut clean = HashMap::with_capacity(3);
        // Preserve caller UA only if it genuinely matches the mobile client; otherwise enforce exact mobile UA
        let caller_ua = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
            .map(|(_, v)| v.trim())
            .filter(|v| {
                if client_name.starts_with("IOS") {
                    v.contains("com.google.ios.youtube")
                } else if client_name == "ANDROID_VR" {
                    v.contains("youtube.vr")
                } else {
                    v.contains("com.google.android.youtube")
                }
            });
        clean.insert(
            "User-Agent".to_string(),
            caller_ua.unwrap_or(expected_ua).to_string(),
        );
        clean.insert("Accept".to_string(), "*/*".to_string());
        clean.insert("Accept-Encoding".to_string(), "identity".to_string());
        return clean;
    }

    // Non-mobile (TVHTML5 / WEB / MWEB): keep valid session headers (User-Agent, Cookie, Origin/Referer for web)
    let is_tv = client_tag
        .as_deref()
        .map(|c| c.starts_with("TVHTML5"))
        .unwrap_or(false);
    let mut cleaned = HashMap::with_capacity(headers.len() + 3);
    for (k, v) in headers {
        let lower = k.trim().to_ascii_lowercase();
        let val = v.trim();
        if lower.is_empty() || val.is_empty() {
            continue;
        }
        // Always manage Range via GVS `&range=` query param and force identity encoding
        if lower == "range" || lower == "accept-encoding" {
            continue;
        }
        if is_tv && (lower == "origin" || lower == "referer" || lower.starts_with("sec-")) {
            continue;
        }
        cleaned.insert(k.clone(), val.to_string());
    }
    if !cleaned.keys().any(|k| k.eq_ignore_ascii_case("user-agent")) {
        let ua = client_tag
            .as_deref()
            .map(user_agent_for_yt_client)
            .unwrap_or(WEB_YT_USER_AGENT);
        cleaned.insert("User-Agent".to_string(), ua.to_string());
    }
    if !cleaned.keys().any(|k| k.eq_ignore_ascii_case("accept")) {
        cleaned.insert("Accept".to_string(), "*/*".to_string());
    }
    cleaned.insert("Accept-Encoding".to_string(), "identity".to_string());
    cleaned
}

/// Detects whether a `googlevideo.com/videoplayback` URL refers to an audio-only track.
pub fn is_youtube_audio_stream_url(url_str: &str) -> bool {
    if let Ok(parsed) = Url::parse(url_str.trim()) {
        for (k, v) in parsed.query_pairs() {
            if k == "mime" && v.to_ascii_lowercase().starts_with("audio/") {
                return true;
            }
            if k == "itag" {
                if let Ok(itag) = v.parse::<u32>() {
                    if let Some(meta) = lookup_youtube_itag(itag) {
                        return meta.has_audio && !meta.has_video;
                    }
                }
            }
        }
    }
    false
}

/// Native Rust YouTube InnerTube + browser-sniffed stream extractor with fresh `visitorData`,
/// `IOS` HLS manifest expansion, `ANDROID_VR` / `TVHTML5` fallback ladder, in-flight HLS
/// probe deduplication, and 403 self-healing fallback lookup for `SegmentEngine`.
pub struct MediaFetcher {
    network: Arc<NetworkManager>,
    tools_dir: PathBuf,
    cache: DashMap<String, CachedMediaEntry>,
    cache_lookup_index: DashMap<String, String>,
    hls_probe_cache: DashMap<String, CachedHlsEntry>,
    inflight: DashMap<String, watch::Receiver<bool>>,
    hls_inflight: DashMap<String, watch::Receiver<Option<SingleProbeOutcome>>>,
    sw_visitor_data: RwLock<Option<(String, Instant)>>,
    client_visitor_data: DashMap<String, (String, Instant)>,
    youtube_fallbacks: DashMap<String, YouTubeFallbackBundle>,
    webview_sessions: DashMap<String, WebViewYouTubeSession>,
    latest_webview_session: RwLock<Option<WebViewYouTubeSession>>,
    stream_to_video_id: DashMap<String, String>,
    probed_metadata_cache: DashMap<String, ProbedDownloadInfo>,
    n_sig_cache: DashMap<(String, String), String>,
    tv_sts_cache: RwLock<Option<(u64, Instant)>>,
    active_fetch_epoch: AtomicU64,
    active_fetch_cancel: Mutex<Option<watch::Sender<bool>>>,
}

impl MediaFetcher {
    pub fn new(network: Arc<NetworkManager>, tools_dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            network,
            tools_dir: tools_dir.to_path_buf(),
            cache: DashMap::new(),
            cache_lookup_index: DashMap::new(),
            hls_probe_cache: DashMap::new(),
            inflight: DashMap::new(),
            hls_inflight: DashMap::new(),
            sw_visitor_data: RwLock::new(None),
            client_visitor_data: DashMap::new(),
            youtube_fallbacks: DashMap::new(),
            webview_sessions: DashMap::new(),
            latest_webview_session: RwLock::new(None),
            stream_to_video_id: DashMap::new(),
            probed_metadata_cache: DashMap::new(),
            n_sig_cache: DashMap::new(),
            tv_sts_cache: RwLock::new(None),
            active_fetch_epoch: AtomicU64::new(0),
            active_fetch_cancel: Mutex::new(None),
        })
    }

    /// Looks up valid (5-minute TTL) probed HTTP/HTTPS/Tor metadata by either `original_url` or
    /// `resolved_url` so `SegmentEngine` can skip initial `HTTP 206` probing completely.
    pub fn lookup_probed_metadata(&self, url: &str) -> Option<ProbedDownloadInfo> {
        let key = url.trim();
        if key.is_empty() {
            return None;
        }
        if let Some(entry) = self.probed_metadata_cache.get(key) {
            if entry.probed_at.elapsed() < PROBED_METADATA_TTL {
                return Some(entry.value().clone());
            }
        }
        self.probed_metadata_cache.remove(key);
        None
    }

    fn store_probed_metadata(&self, info: ProbedDownloadInfo) {
        if self.probed_metadata_cache.len() >= MAX_PROBED_METADATA_ENTRIES {
            let expired: Vec<String> = self
                .probed_metadata_cache
                .iter()
                .filter(|e| e.value().probed_at.elapsed() >= PROBED_METADATA_TTL)
                .map(|e| e.key().clone())
                .collect();
            for k in expired {
                self.probed_metadata_cache.remove(&k);
            }
        }
        let orig = info.original_url.clone();
        let resolved = info.resolved_url.clone();
        self.probed_metadata_cache.insert(orig.clone(), info.clone());
        if !resolved.is_empty() && resolved != orig {
            self.probed_metadata_cache.insert(resolved, info);
        }
    }

    /// Starts a new YouTube extraction epoch and immediately signals any stale in-flight
    /// YouTube client ladder (e.g. from a previous SPA video) to abort cleanly.
    fn begin_youtube_fetch_epoch(&self) -> (u64, watch::Receiver<bool>) {
        let epoch = self.active_fetch_epoch.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let (tx, rx) = watch::channel(false);
        let mut guard = self.active_fetch_cancel.lock();
        if let Some(prev_tx) = guard.replace(tx) {
            let _ = prev_tx.send(true);
        }
        (epoch, rx)
    }

    /// Cancels any active YouTube extraction ladder immediately when the user switches videos
    /// or tabs (invoked via JNI `nativeCancelActiveMediaFetch`).
    pub fn cancel_active_youtube_fetch(&self) {
        let _ = self.begin_youtube_fetch_epoch();
    }

    #[inline]
    fn is_youtube_fetch_cancelled(&self, epoch: u64, cancel_rx: &watch::Receiver<bool>) -> bool {
        *cancel_rx.borrow() || self.active_fetch_epoch.load(Ordering::Acquire) != epoch
    }

    pub fn has_ffmpeg_binary(&self) -> bool {
        self.tools_dir.join("ffmpeg").is_file()
    }

    pub fn lookup_video_id_for_url(&self, url: &str) -> Option<String> {
        if let Some(vid) = extract_youtube_video_id(url) {
            return Some(vid);
        }
        let key = canonical_googlevideo_lookup_key(url);
        self.stream_to_video_id.get(&key).map(|e| e.value().clone())
    }

    /// Returns a live WebView-sniffed `googlevideo.com` stream (with `pot=` and WebView
    /// `Cookie` / `User-Agent` / `Origin` / `Referer` preserved) for the requested video ID
    /// (or latest active WebView session) so `SegmentEngine` can self-heal HTTP 403s
    /// immediately without extra network round-trips.
    pub fn get_webview_fallback_stream(
        &self,
        video_id: Option<&str>,
        is_audio: bool,
        failed_url: Option<&str>,
    ) -> Option<YouTubeFallbackStream> {
        let session = self.lookup_webview_session(video_id, failed_url)?;
        let failed_key = failed_url.map(canonical_googlevideo_lookup_key);
        let failed_itag = failed_url.and_then(|u| extract_query_param_u64(u, "itag").map(|v| v as u32));
        let failed_has_pot = failed_url
            .and_then(|u| extract_query_param_str(u, "pot"))
            .is_some();

        let candidates: Vec<&MediaStreamFormat> = if is_audio {
            session.adaptive_audio.iter().collect()
        } else {
            session
                .adaptive_video
                .iter()
                .chain(session.progressive.iter())
                .collect()
        };

        let pick_usable = |s: &MediaStreamFormat| -> bool {
            let same_stream = failed_key
                .as_deref()
                .map(|fk| canonical_googlevideo_lookup_key(&s.url) == fk)
                .unwrap_or(false);
            if !same_stream {
                return true;
            }
            // Same stream is still an upgrade if WebView session has a `pot=` token missing from failed_url
            !failed_has_pot && (s.url.contains("pot=") || session.pot.is_some())
        };

        // Prefer exact same itag from WebView session first, then highest-quality usable WebView stream
        let chosen = failed_itag
            .and_then(|it| {
                candidates
                    .iter()
                    .copied()
                    .find(|s| s.itag == Some(it) && pick_usable(*s))
            })
            .or_else(|| candidates.iter().copied().find(|s| pick_usable(*s)))?;

        let final_url = append_pot_if_missing(&chosen.url, session.pot.as_deref());
        let mut raw_headers = chosen.required_headers.clone();
        if !is_mobile_googlevideo_url(&final_url) {
            if let Some(ref c) = session.cookie {
                raw_headers
                    .entry("Cookie".to_string())
                    .or_insert_with(|| c.clone());
            }
            if let Some(ref ua) = session.user_agent {
                raw_headers
                    .entry("User-Agent".to_string())
                    .or_insert_with(|| ua.clone());
            }
        }
        let clean_headers = sanitize_youtube_stream_headers(&final_url, &raw_headers);

        Some(YouTubeFallbackStream {
            url: final_url,
            protocol: DownloadProtocol::YouTube,
            headers: clean_headers,
            is_hls: false,
            description: format!(
                "Live WebView {} stream ({}, pot={})",
                if is_audio { "audio" } else { "video" },
                chosen.quality_label,
                session.pot.is_some()
            ),
        })
    }

    /// Returns the latest live WebView `pot=` token plus WebView session headers (`Cookie`,
    /// `User-Agent`, `Origin`, `Referer`) for attaching `&pot=<token>` to a failing stream URL.
    pub fn get_webview_session_pot(
        &self,
        video_id: Option<&str>,
        failed_url: Option<&str>,
    ) -> Option<(String, HashMap<String, String>)> {
        let session = self.lookup_webview_session(video_id, failed_url)?;
        let pot = session.pot.clone()?;
        let mut hdrs = HashMap::new();
        if let Some(ref c) = session.cookie {
            hdrs.insert("Cookie".to_string(), c.clone());
        }
        if let Some(ref ua) = session.user_agent {
            hdrs.insert("User-Agent".to_string(), ua.clone());
        }
        hdrs.insert("Origin".to_string(), "https://www.youtube.com".to_string());
        hdrs.insert("Referer".to_string(), "https://www.youtube.com/".to_string());
        Some((pot, hdrs))
    }

    fn lookup_webview_session(
        &self,
        video_id: Option<&str>,
        failed_url: Option<&str>,
    ) -> Option<WebViewYouTubeSession> {
        let resolved_vid = video_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| failed_url.and_then(|u| self.lookup_video_id_for_url(u)));

        if let Some(ref vid) = resolved_vid {
            if let Some(entry) = self.webview_sessions.get(vid) {
                if entry.updated_at.elapsed() < MEDIA_CACHE_TTL {
                    return Some(entry.value().clone());
                }
            }
        }

        let latest_guard = self.latest_webview_session.read();
        if let Some(ref latest) = *latest_guard {
            if latest.updated_at.elapsed() < MEDIA_CACHE_TTL {
                // Only use latest session if video_id matches or neither has a conflicting video_id
                let compatible = match (&resolved_vid, &latest.video_id) {
                    (Some(a), Some(b)) => a == b,
                    _ => true,
                };
                if compatible {
                    return Some(latest.clone());
                }
            }
        }
        None
    }

    /// Always runs BEFORE `self.cache` lookup in `fetch_media_formats` so live WebView `pot=`
    /// tokens, cookies, UA, `sts`, `hls_manifest_url`, and `googlevideo.com/videoplayback`
    /// streams are captured immediately and never masked by a stale unauthenticated cache entry.
    pub fn ingest_webview_youtube_session(
        &self,
        yt_video_id: Option<&str>,
        page_url: &str,
        sniffed_entries: &[SniffedMediaEntry],
    ) -> Option<WebViewYouTubeSession> {
        let ctx = extract_sniffed_youtube_context(sniffed_entries, page_url);
        let resolved_vid = yt_video_id
            .map(ToString::to_string)
            .or_else(|| ctx.video_id.clone());

        let has_new = ctx.pot.is_some()
            || ctx.cookie.is_some()
            || ctx.visitor_data.is_some()
            || ctx.sts.is_some()
            || ctx.client_version.is_some()
            || ctx.hls_manifest_url.is_some()
            || ctx.player_js_url.is_some()
            || !ctx.progressive.is_empty()
            || !ctx.adaptive_video.is_empty()
            || !ctx.adaptive_audio.is_empty();

        if !has_new {
            return self.lookup_webview_session(resolved_vid.as_deref(), None);
        }

        if self.webview_sessions.len() >= MAX_FALLBACK_ENTRIES {
            let expired: Vec<String> = self
                .webview_sessions
                .iter()
                .filter(|e| e.value().updated_at.elapsed() >= MEDIA_CACHE_TTL)
                .map(|e| e.key().clone())
                .collect();
            for k in expired {
                self.webview_sessions.remove(&k);
            }
        }

        let now = Instant::now();
        let incoming = WebViewYouTubeSession {
            video_id: resolved_vid.clone(),
            title: ctx.title.clone(),
            author: ctx.author.clone(),
            duration_secs: ctx.duration_secs.max(ctx.max_duration_secs),
            thumbnail_url: ctx.thumbnail_url.clone(),
            pot: ctx.pot.clone(),
            cookie: ctx.cookie.clone(),
            user_agent: ctx.user_agent.clone(),
            visitor_data: ctx.visitor_data.clone(),
            sts: ctx.sts,
            client_version: ctx.client_version.clone(),
            hls_manifest_url: ctx.hls_manifest_url.clone(),
            player_js_url: ctx.player_js_url.clone(),
            progressive: ctx.progressive.clone(),
            adaptive_video: ctx.adaptive_video.clone(),
            adaptive_audio: ctx.adaptive_audio.clone(),
            max_duration_secs: ctx.max_duration_secs.max(ctx.duration_secs),
            updated_at: now,
        };

        let merged = if let Some(ref vid) = resolved_vid {
            let mut result_session = incoming.clone();
            self.webview_sessions
                .entry(vid.clone())
                .and_modify(|existing| {
                    merge_webview_session(existing, &incoming);
                    result_session = existing.clone();
                })
                .or_insert_with(|| incoming.clone());

            let all_urls: Vec<String> = result_session
                .progressive
                .iter()
                .chain(result_session.adaptive_video.iter())
                .chain(result_session.adaptive_audio.iter())
                .map(|s| s.url.clone())
                .collect();
            let mut hls_hdrs = HashMap::new();
            if let Some(ref ua) = result_session.user_agent {
                hls_hdrs.insert("User-Agent".to_string(), ua.clone());
            }
            if let Some(ref c) = result_session.cookie {
                hls_hdrs.insert("Cookie".to_string(), c.clone());
            }
            self.record_youtube_fallback_bundle(
                vid,
                result_session.hls_manifest_url.clone(),
                hls_hdrs,
                Vec::new(),
                result_session.adaptive_video.clone(),
                result_session.adaptive_audio.clone(),
                result_session.pot.clone(),
                &all_urls,
            );
            result_session
        } else {
            incoming
        };

        if merged.has_useful_data() {
            info!(
                "Updated WebViewYouTubeSession (vid={:?}, pot={}, vd={}, sts={:?}, hls={}, prog={}, vid_streams={}, aud_streams={})",
                merged.video_id,
                merged.pot.is_some(),
                merged.visitor_data.is_some(),
                merged.sts,
                merged.hls_manifest_url.is_some(),
                merged.progressive.len(),
                merged.adaptive_video.len(),
                merged.adaptive_audio.len()
            );
            *self.latest_webview_session.write() = Some(merged.clone());
        }

        Some(merged)
    }

    /// Dual-point GVS verification (`head`/`resume_offset` + `75% tail`) using the EXACT same
    /// HTTP/2 client (`network.client_for_url`) and sanitized `HeaderMap` as `SegmentEngine`:
    /// - Point A: `&range={start}-{end}&rn=1&rbuf=0` (4 KiB window) -> HTTP 200/206 + >= 1 byte.
    /// - Point B: if `clen > 131_072`, probes 75% tail `&range={tail_start}-{tail_end}&rn=2&rbuf=0`
    ///   on the same client & headers -> catches ~60-second GVS HTTP 403 caps BEFORE download starts!
    pub async fn verify_youtube_stream_from_offset(
        &self,
        url: &str,
        extra_headers: &HashMap<String, String>,
        resume_offset: u64,
        clen_hint: u64,
        settings: &AppSettings,
    ) -> (VerifyTier, u16, Option<u16>) {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return (VerifyTier::Rejected, 0, None);
        }
        if is_hls_url(trimmed) {
            let clean_hdrs = sanitize_youtube_stream_headers(trimmed, extra_headers);
            let ok = verify_hls_variant_playable(&self.network, trimmed, &clean_hdrs, settings).await;
            return if ok {
                (VerifyTier::FullRangeVerified, 200, Some(200))
            } else {
                (VerifyTier::Rejected, 403, None)
            };
        }

        let Ok(client) = self.network.client_for_url(trimmed) else {
            return (VerifyTier::Rejected, 0, None);
        };

        if !is_googlevideo_url(trimmed) {
            let start = resume_offset;
            let end = start.saturating_add(VERIFY_PROBE_WINDOW_BYTES);
            let range_hdr = format!("bytes={start}-{end}");
            let headers = self.network.build_request_headers(
                trimmed,
                settings,
                extra_headers,
                Some(&range_hdr),
            );
            let Ok(Ok(mut resp)) = tokio::time::timeout(
                Duration::from_secs(6),
                client.get(trimmed).headers(headers).send(),
            )
            .await
            else {
                return (VerifyTier::Rejected, 0, None);
            };
            let code = resp.status().as_u16();
            if resp.status() != StatusCode::OK && resp.status() != StatusCode::PARTIAL_CONTENT {
                return (VerifyTier::Rejected, code, None);
            }
            let ok = matches!(
                tokio::time::timeout(Duration::from_secs(4), resp.chunk()).await,
                Ok(Ok(Some(bytes))) if !bytes.is_empty()
            );
            return if ok {
                (VerifyTier::FullRangeVerified, code, None)
            } else {
                (VerifyTier::Rejected, code, None)
            };
        }

        let base_url = strip_gvs_transient_params(trimmed);
        let clean_hdrs = sanitize_youtube_stream_headers(&base_url, extra_headers);
        let headers = build_sanitized_gvs_headermap(&clean_hdrs);

        let mut clen = if clen_hint > 0 {
            clen_hint
        } else {
            extract_query_param_u64(&base_url, "clen").unwrap_or(0)
        };

        // Point A (Head or resume_offset, 4 KiB window, rn=1, rbuf=0)
        let head_start = if clen > 0 {
            resume_offset.min(clen.saturating_sub(1))
        } else {
            resume_offset
        };
        let head_end = if clen > 0 {
            head_start
                .saturating_add(VERIFY_PROBE_WINDOW_BYTES)
                .min(clen.saturating_sub(1))
        } else {
            head_start.saturating_add(VERIFY_PROBE_WINDOW_BYTES)
        };
        let head_url = set_gvs_range_rn_query(&base_url, head_start, head_end, 1);

        let Ok(Ok(mut head_resp)) = tokio::time::timeout(
            Duration::from_secs(6),
            client.get(&head_url).headers(headers.clone()).send(),
        )
        .await
        else {
            return (VerifyTier::Rejected, 0, None);
        };
        let head_code = head_resp.status().as_u16();
        if head_resp.status() != StatusCode::OK
            && head_resp.status() != StatusCode::PARTIAL_CONTENT
        {
            return (VerifyTier::Rejected, head_code, None);
        }
        if clen == 0 {
            if let Some(total) = head_resp
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.rsplit('/').next())
                .and_then(|s| s.trim().parse::<u64>().ok())
            {
                clen = total;
            }
        }
        let head_has_bytes = matches!(
            tokio::time::timeout(Duration::from_secs(4), head_resp.chunk()).await,
            Ok(Ok(Some(bytes))) if !bytes.is_empty()
        );
        if !head_has_bytes {
            return (VerifyTier::Rejected, head_code, None);
        }
        drop(head_resp);

        // Point B (75% Tail probe whenever clen > 128 KiB)
        if clen > VERIFY_TAIL_MIN_CLEN_BYTES {
            let tail_start = (clen.saturating_mul(3)) / 4;
            let tail_end = tail_start
                .saturating_add(VERIFY_PROBE_WINDOW_BYTES)
                .min(clen.saturating_sub(1));
            if tail_start > head_end {
                let tail_url = set_gvs_range_rn_query(&base_url, tail_start, tail_end, 2);
                let Ok(Ok(mut tail_resp)) = tokio::time::timeout(
                    Duration::from_secs(6),
                    client.get(&tail_url).headers(headers).send(),
                )
                .await
                else {
                    return (VerifyTier::HeadOnlyCapped60s, head_code, Some(0));
                };
                let tail_code = tail_resp.status().as_u16();
                if tail_resp.status() != StatusCode::OK
                    && tail_resp.status() != StatusCode::PARTIAL_CONTENT
                {
                    return (VerifyTier::HeadOnlyCapped60s, head_code, Some(tail_code));
                }
                let tail_has_bytes = matches!(
                    tokio::time::timeout(Duration::from_secs(4), tail_resp.chunk()).await,
                    Ok(Ok(Some(bytes))) if !bytes.is_empty()
                );
                if tail_has_bytes {
                    return (VerifyTier::FullRangeVerified, head_code, Some(tail_code));
                } else {
                    return (VerifyTier::HeadOnlyCapped60s, head_code, Some(tail_code));
                }
            }
        }

        (VerifyTier::FullRangeVerified, head_code, None)
    }

    /// Dual-point full-range verification from byte 0 (`head` 0-4095 + `75% tail`).
    pub async fn verify_youtube_stream_full_range(
        &self,
        url: &str,
        extra_headers: &HashMap<String, String>,
        clen_hint: u64,
        settings: &AppSettings,
    ) -> (VerifyTier, u16, Option<u16>) {
        self.verify_youtube_stream_from_offset(url, extra_headers, 0, clen_hint, settings)
            .await
    }

    /// Full-range byte-verify probe using the EXACT same HTTP/2 client and sanitized headers
    /// used by `SegmentEngine`. Returns `true` ONLY for `VerifyTier::FullRangeVerified` (or
    /// first+last segment-verified HLS).
    pub async fn verify_stream_16kb(
        &self,
        url: &str,
        extra_headers: &HashMap<String, String>,
        settings: &AppSettings,
    ) -> bool {
        let (tier, _, _) = self
            .verify_youtube_stream_full_range(url, extra_headers, 0, settings)
            .await;
        tier == VerifyTier::FullRangeVerified
    }

    /// Resolves a **strictly `FullRangeVerified`** (or first+last segment-verified HLS) fallback
    /// source when `SegmentEngine` encounters HTTP 403 on a `googlevideo.com` URL.
    /// NEVER returns a `HeadOnlyCapped60s` or unverified candidate.
    pub async fn resolve_full_range_youtube_fallback(
        &self,
        failed_url: &str,
        known_video_id: Option<&str>,
        resume_offset: u64,
        preferred_height: Option<u32>,
        settings: &AppSettings,
    ) -> Option<YouTubeFallbackStream> {
        let want_audio_only = is_youtube_audio_stream_url(failed_url);
        let failed_client = detect_googlevideo_client(failed_url);
        let failed_itag = extract_query_param_u64(failed_url, "itag").map(|v| v as u32);
        let target_height = preferred_height.or_else(|| {
            failed_itag
                .and_then(lookup_youtube_itag)
                .and_then(|meta| meta.height)
        });

        info!(
            "Resolving FullRange YouTube 403 fallback (failed_client={:?}, audio_only={}, resume_offset={}, target_height={:?}, vid={:?})",
            failed_client, want_audio_only, resume_offset, target_height, known_video_id
        );

        let video_id = known_video_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| self.lookup_video_id_for_url(failed_url));

        let failed_key = canonical_googlevideo_lookup_key(failed_url);

        // 1. Check cached HLS variants FIRST (first+last segment verified)
        if !want_audio_only {
            if let Some(ref vid) = video_id {
                if let Some(entry) = self.youtube_fallbacks.get(vid).map(|e| e.value().clone()) {
                    if entry.cached_at.elapsed() < MEDIA_CACHE_TTL {
                        if let Some(best_hls) =
                            select_best_hls_variant_for_height(&entry.hls_variants, target_height)
                        {
                            let hdrs = sanitize_youtube_stream_headers(
                                &best_hls.url,
                                &best_hls.required_headers,
                            );
                            if verify_hls_variant_playable(&self.network, &best_hls.url, &hdrs, settings).await {
                                return Some(YouTubeFallbackStream {
                                    url: best_hls.url.clone(),
                                    protocol: DownloadProtocol::Hls,
                                    headers: hdrs,
                                    is_hls: true,
                                    description: format!(
                                        "FullRangeVerified cached YouTube HLS ({})",
                                        best_hls.quality_label
                                    ),
                                });
                            }
                        }
                        if let Some(ref hls_manifest) = entry.hls_manifest_url {
                            let hdrs =
                                sanitize_youtube_stream_headers(hls_manifest, &entry.hls_headers);
                            let expanded = self.probe_as_hls(hls_manifest, &hdrs, settings).await;
                            if let Some(best_hls) = select_best_hls_variant_for_height(
                                &expanded.streams,
                                target_height,
                            ) {
                                let v_hdrs =
                                    sanitize_youtube_stream_headers(&best_hls.url, &hdrs);
                                if verify_hls_variant_playable(
                                    &self.network,
                                    &best_hls.url,
                                    &v_hdrs,
                                    settings,
                                )
                                .await
                                {
                                    return Some(YouTubeFallbackStream {
                                        url: best_hls.url.clone(),
                                        protocol: DownloadProtocol::Hls,
                                        headers: v_hdrs,
                                        is_hls: true,
                                        description: format!(
                                            "FullRangeVerified YouTube HLS variant ({})",
                                            best_hls.quality_label
                                        ),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        // 2. Check live WebViewYouTubeSession (strictly verified at resume_offset/0 + 75% tail)
        if let Some(wv) =
            self.get_webview_fallback_stream(video_id.as_deref(), want_audio_only, Some(failed_url))
        {
            let wv_itag = extract_query_param_u64(&wv.url, "itag").map(|v| v as u32);
            let probe_off = if wv_itag.is_some() && wv_itag == failed_itag {
                resume_offset
            } else {
                0
            };
            let (tier, head_code, tail_code) = self
                .verify_youtube_stream_from_offset(&wv.url, &wv.headers, probe_off, 0, settings)
                .await;
            info!(
                "InnerTube WEBVIEW fallback verify (vid={:?}, head={}, tail75={:?}, tier={})",
                video_id,
                head_code,
                tail_code,
                tier.as_str()
            );
            if tier == VerifyTier::FullRangeVerified {
                return Some(wv);
            }
        }

        let video_id = video_id?;

        // 3. Check cached sniffed streams (strictly FullRangeVerified)
        if let Some(entry) = self.youtube_fallbacks.get(&video_id).map(|e| e.value().clone()) {
            if entry.cached_at.elapsed() < MEDIA_CACHE_TTL {
                let pool = if want_audio_only {
                    &entry.sniffed_audio
                } else {
                    &entry.sniffed_video
                };
                if let Some(s) = pool
                    .iter()
                    .find(|s| canonical_googlevideo_lookup_key(&s.url) != failed_key)
                {
                    let hdrs = sanitize_youtube_stream_headers(&s.url, &s.required_headers);
                    let probe_off = if s.itag.is_some() && s.itag == failed_itag {
                        resume_offset
                    } else {
                        0
                    };
                    let (tier, _, _) = self
                        .verify_youtube_stream_from_offset(
                            &s.url,
                            &hdrs,
                            probe_off,
                            s.content_length_bytes,
                            settings,
                        )
                        .await;
                    if tier == VerifyTier::FullRangeVerified {
                        return Some(YouTubeFallbackStream {
                            url: s.url.clone(),
                            protocol: if s.is_hls {
                                DownloadProtocol::Hls
                            } else {
                                DownloadProtocol::YouTube
                            },
                            headers: hdrs,
                            is_hls: s.is_hls,
                            description: format!(
                                "FullRangeVerified WebView-sniffed stream ({})",
                                s.quality_label
                            ),
                        });
                    }
                }
            }
        }

        // 4. Fresh InnerTube ladder requiring STRICT FullRangeVerified (or first+last verified HLS)
        let session_opt = self.lookup_webview_session(Some(&video_id), Some(failed_url));
        let cached_pot = session_opt
            .as_ref()
            .and_then(|s| s.pot.clone())
            .or_else(|| {
                self.youtube_fallbacks
                    .get(&video_id)
                    .and_then(|e| e.pot.clone())
            });
        let watch_url = format!("https://www.youtube.com/watch?v={video_id}");
        let webview_visitor_hint = session_opt
            .as_ref()
            .and_then(|s| s.visitor_data.as_deref());

        // NEVER exclude ANDROID_VR when a fresh visitorData / Quest 2 / Legacy / poToken retry can succeed!
        let excluded_list: Vec<&str> = match failed_client.as_deref() {
            Some(c) if c.eq_ignore_ascii_case("ANDROID_VR") => {
                self.client_visitor_data.remove("ANDROID_VR");
                self.client_visitor_data.remove("ANDROID_VR_Q2");
                self.client_visitor_data.remove("ANDROID_VR_LEGACY");
                Vec::new()
            }
            Some(c) => vec![c],
            None => Vec::new(),
        };

        let fresh = self
            .fetch_youtube_innertube(
                &watch_url,
                &video_id,
                cached_pot.as_deref(),
                webview_visitor_hint,
                session_opt.as_ref(),
                &excluded_list,
                true,  // Still allow IOS / WEB_SAFARI hlsManifestUrl even if direct failed
                false, // NEVER return unverified or HeadOnlyCapped60s for 403 fallback!
                true,  // Allow Stage 5 WebView poToken mint fallback if all direct clients are capped
                None,
                settings,
            )
            .await?;

        if want_audio_only {
            if let Some(hls_aud) = fresh.adaptive_audio_streams.iter().find(|s| s.is_hls) {
                return Some(YouTubeFallbackStream {
                    url: hls_aud.url.clone(),
                    protocol: DownloadProtocol::Hls,
                    headers: sanitize_youtube_stream_headers(
                        &hls_aud.url,
                        &hls_aud.required_headers,
                    ),
                    is_hls: true,
                    description: format!(
                        "FullRangeVerified YouTube HLS audio ({})",
                        hls_aud.quality_label
                    ),
                });
            }
            // Prefer exact same itag verified at resume_offset, else any FullRangeVerified audio
            let ordered_audio = fresh
                .adaptive_audio_streams
                .iter()
                .filter(|s| s.itag.is_some() && s.itag == failed_itag)
                .chain(
                    fresh
                        .adaptive_audio_streams
                        .iter()
                        .filter(|s| s.itag != failed_itag),
                );
            for aud in ordered_audio {
                if canonical_googlevideo_lookup_key(&aud.url) == failed_key {
                    continue;
                }
                let hdrs = sanitize_youtube_stream_headers(&aud.url, &aud.required_headers);
                let probe_off = if aud.itag.is_some() && aud.itag == failed_itag {
                    resume_offset
                } else {
                    0
                };
                let (tier, _, _) = self
                    .verify_youtube_stream_from_offset(
                        &aud.url,
                        &hdrs,
                        probe_off,
                        aud.content_length_bytes,
                        settings,
                    )
                    .await;
                if tier == VerifyTier::FullRangeVerified {
                    return Some(YouTubeFallbackStream {
                        url: aud.url.clone(),
                        protocol: DownloadProtocol::YouTube,
                        headers: hdrs,
                        is_hls: false,
                        description: format!(
                            "FullRangeVerified {} audio ({})",
                            fresh.extractor, aud.quality_label
                        ),
                    });
                }
            }
            return None;
        }

        // Video: prefer first+last verified HLS variant matching requested height
        let hls_candidates: Vec<MediaStreamFormat> = fresh
            .progressive_streams
            .iter()
            .filter(|s| s.is_hls)
            .cloned()
            .collect();
        if let Some(best_hls) = select_best_hls_variant_for_height(&hls_candidates, target_height) {
            return Some(YouTubeFallbackStream {
                url: best_hls.url.clone(),
                protocol: DownloadProtocol::Hls,
                headers: sanitize_youtube_stream_headers(
                    &best_hls.url,
                    &best_hls.required_headers,
                ),
                is_hls: true,
                description: format!("FullRangeVerified YouTube HLS ({})", best_hls.quality_label),
            });
        }

        // Prefer exact same itag (so we can resume at resume_offset), then nearest height FullRangeVerified video
        let same_itag_vid = fresh
            .adaptive_video_streams
            .iter()
            .find(|s| s.itag.is_some() && s.itag == failed_itag);
        let height_matched_vid = target_height.and_then(|th| {
            fresh
                .adaptive_video_streams
                .iter()
                .min_by_key(|s| s.height.unwrap_or(0).abs_diff(th))
        });
        let vid_candidates: Vec<&MediaStreamFormat> = same_itag_vid
            .into_iter()
            .chain(height_matched_vid)
            .chain(fresh.adaptive_video_streams.iter())
            .chain(fresh.progressive_streams.iter().filter(|s| !s.is_hls))
            .collect();

        let mut seen_urls: HashSet<String> = HashSet::new();
        for cand in vid_candidates {
            let ck = canonical_googlevideo_lookup_key(&cand.url);
            if ck == failed_key || !seen_urls.insert(ck) {
                continue;
            }
            let hdrs = sanitize_youtube_stream_headers(&cand.url, &cand.required_headers);
            let probe_off = if cand.itag.is_some() && cand.itag == failed_itag {
                resume_offset
            } else {
                0
            };
            let (tier, _, _) = self
                .verify_youtube_stream_from_offset(
                    &cand.url,
                    &hdrs,
                    probe_off,
                    cand.content_length_bytes,
                    settings,
                )
                .await;
            if tier == VerifyTier::FullRangeVerified {
                return Some(YouTubeFallbackStream {
                    url: cand.url.clone(),
                    protocol: cand.protocol,
                    headers: hdrs,
                    is_hls: cand.is_hls,
                    description: format!(
                        "FullRangeVerified {} video ({})",
                        fresh.extractor, cand.quality_label
                    ),
                });
            }
        }

        None
    }

    pub async fn resolve_youtube_403_fallback(
        &self,
        failed_url: &str,
        known_video_id: Option<&str>,
        preferred_height: Option<u32>,
        settings: &AppSettings,
    ) -> Option<YouTubeFallbackStream> {
        self.resolve_full_range_youtube_fallback(
            failed_url,
            known_video_id,
            0,
            preferred_height,
            settings,
        )
        .await
    }

    /// Requests a fresh `googlevideo.com` URL for the exact same `itag` ONLY from a client whose
    /// returned URL passes `VerifyTier::FullRangeVerified` (verified at `resume_offset` + `75% tail`).
    /// Never hands back a `HeadOnlyCapped60s` URL!
    pub async fn refresh_youtube_same_itag_stream(
        &self,
        failed_url: &str,
        known_video_id: Option<&str>,
        target_itag: Option<u32>,
        resume_offset: u64,
        settings: &AppSettings,
    ) -> Option<YouTubeFallbackStream> {
        let video_id = known_video_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| self.lookup_video_id_for_url(failed_url))?;
        let desired_itag = target_itag
            .or_else(|| extract_query_param_u64(failed_url, "itag").map(|v| v as u32))?;
        let failed_key = canonical_googlevideo_lookup_key(failed_url);
        let failed_client = detect_googlevideo_client(failed_url);
        let client = self.network.client_for_url(INNERTUBE_PLAYER_ENDPOINT).ok()?;

        let session_opt = self.lookup_webview_session(Some(&video_id), Some(failed_url));
        let webview_sts = self
            .fetch_live_tv_sts(
                session_opt.as_ref().and_then(|s| s.sts),
                session_opt.as_ref().and_then(|s| s.player_js_url.as_deref()),
            )
            .await;
        let webview_player_js = session_opt
            .as_ref()
            .and_then(|s| s.player_js_url.as_deref());
        let webview_cookie = session_opt.as_ref().and_then(|s| s.cookie.as_deref());
        let cached_pot = session_opt.as_ref().and_then(|s| s.pot.as_deref());
        let webview_visitor_hint = session_opt
            .as_ref()
            .and_then(|s| s.visitor_data.as_deref());
        let mut lazy_web_visitor: Option<Option<String>> = None;

        // Full-range fallback ladder for same-itag refresh. Track tried_clients so no client
        // is ever re-run in the same 403 recovery pass.
        if failed_client
            .as_deref()
            .map(|c| c.eq_ignore_ascii_case("ANDROID_VR"))
            .unwrap_or(false)
        {
            self.client_visitor_data.remove("ANDROID_VR");
            self.client_visitor_data.remove("ANDROID_VR_Q2");
            self.client_visitor_data.remove("ANDROID_VR_LEGACY");
        }
        let candidate_profiles = [
            "MWEB",
            "ANDROID_VR",
            "ANDROID_VR_Q2",
            "ANDROID_VR_LEGACY",
            "IOS",
            "WEB_SAFARI",
            "TVHTML5",
            "TVHTML5_SIMPLY_EMBEDDED_PLAYER",
            "ANDROID",
        ];
        let mut tried_clients: HashSet<&'static str> = HashSet::new();

        for profile_id in candidate_profiles {
            if !tried_clients.insert(profile_id) {
                continue;
            }
            let Some(profile) = INNERTUBE_PROFILES
                .iter()
                .find(|p| p.profile_id == profile_id)
            else {
                continue;
            };
            if profile_id == "MWEB" && cached_pot.is_none() && webview_cookie.is_none() {
                continue;
            }
            if let Some(ref fc) = failed_client {
                if !fc.eq_ignore_ascii_case("ANDROID_VR") && fc.eq_ignore_ascii_case(profile.name) {
                    continue;
                }
            }

            let effective_version = if profile.allow_webview_client_version {
                session_opt
                    .as_ref()
                    .and_then(|s| s.client_version.as_deref())
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or(profile.version)
            } else {
                profile.version
            };
            let effective_ua = if profile.allow_webview_user_agent {
                session_opt
                    .as_ref()
                    .and_then(|s| s.user_agent.as_deref())
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or(profile.user_agent)
            } else {
                profile.user_agent
            };
            let web_visitor_for_profile: Option<&str> = if profile.is_mobile {
                None
            } else {
                if lazy_web_visitor.is_none() {
                    lazy_web_visitor = Some(
                        self.fetch_base_visitor_data(webview_visitor_hint, false)
                            .await,
                    );
                }
                lazy_web_visitor.as_ref().and_then(|v| v.as_deref())
            };

            let root_opt = self
                .post_innertube_player_with_retries(
                    &client,
                    profile,
                    video_id.as_str(),
                    effective_version,
                    effective_ua,
                    web_visitor_for_profile,
                    webview_sts,
                    cached_pot,
                    webview_cookie,
                    false,
                )
                .await;
            let Some((root, used_cookie, used_ua, used_pot)) = root_opt else {
                continue;
            };

            let stream_headers = build_innertube_stream_headers(
                profile,
                &used_ua,
                if used_cookie { webview_cookie } else { None },
            );
            let stream_pot = if used_pot || profile.profile_id == "MWEB" {
                cached_pot
            } else {
                None
            };

            let mut raw_items: Vec<(&Value, bool)> = Vec::new();
            if let Some(arr) = root
                .pointer("/streamingData/adaptiveFormats")
                .and_then(Value::as_array)
            {
                raw_items.extend(arr.iter().map(|item| (item, false)));
            }
            if let Some(arr) = root
                .pointer("/streamingData/formats")
                .and_then(Value::as_array)
            {
                raw_items.extend(arr.iter().map(|item| (item, true)));
            }
            let parsed_streams = self
                .decipher_innertube_formats_batch(
                    &raw_items,
                    webview_player_js,
                    &stream_headers,
                    stream_pot,
                )
                .await;

            for stream in parsed_streams {
                if stream.itag == Some(desired_itag)
                    && canonical_googlevideo_lookup_key(&stream.url) != failed_key
                {
                    let clean_url = strip_gvs_transient_params(&stream.url);
                    let clean_hdrs =
                        sanitize_youtube_stream_headers(&clean_url, &stream.required_headers);
                    let (tier, head_code, tail_code) = self
                        .verify_youtube_stream_from_offset(
                            &clean_url,
                            &clean_hdrs,
                            resume_offset,
                            stream.content_length_bytes,
                            settings,
                        )
                        .await;
                    info!(
                        "InnerTube {} same-itag verify (vid={}, itag={}, head={}, tail75={:?}, tier={})",
                        profile.profile_id,
                        video_id,
                        desired_itag,
                        head_code,
                        tail_code,
                        tier.as_str()
                    );
                    if tier != VerifyTier::FullRangeVerified {
                        continue;
                    }
                    self.stream_to_video_id.insert(
                        canonical_googlevideo_lookup_key(&clean_url),
                        video_id.clone(),
                    );
                    return Some(YouTubeFallbackStream {
                        url: clean_url,
                        protocol: DownloadProtocol::YouTube,
                        headers: clean_hdrs,
                        is_hls: false,
                        description: format!(
                            "FullRangeVerified {} same-itag stream (itag={})",
                            profile.profile_id, desired_itag
                        ),
                    });
                }
            }
        }

        None
    }

    #[allow(clippy::too_many_arguments)]
    fn record_youtube_fallback_bundle(
        &self,
        video_id: &str,
        hls_manifest_url: Option<String>,
        hls_headers: HashMap<String, String>,
        hls_variants: Vec<MediaStreamFormat>,
        sniffed_video: Vec<MediaStreamFormat>,
        sniffed_audio: Vec<MediaStreamFormat>,
        pot: Option<String>,
        all_stream_urls: &[String],
    ) {
        if self.youtube_fallbacks.len() >= MAX_FALLBACK_ENTRIES {
            let expired: Vec<String> = self
                .youtube_fallbacks
                .iter()
                .filter(|e| e.value().cached_at.elapsed() >= MEDIA_CACHE_TTL)
                .map(|e| e.key().clone())
                .collect();
            for k in expired {
                self.youtube_fallbacks.remove(&k);
            }
        }
        if self.stream_to_video_id.len() > 2048 {
            self.stream_to_video_id.clear();
        }
        for u in all_stream_urls {
            if is_googlevideo_url(u) {
                self.stream_to_video_id
                    .insert(canonical_googlevideo_lookup_key(u), video_id.to_string());
            }
        }

        self.youtube_fallbacks
            .entry(video_id.to_string())
            .and_modify(|existing| {
                if let Some(ref h) = hls_manifest_url {
                    existing.hls_manifest_url = Some(h.clone());
                    existing.hls_headers = hls_headers.clone();
                }
                if !hls_variants.is_empty() {
                    existing.hls_variants = hls_variants.clone();
                }
                if !sniffed_video.is_empty() {
                    existing.sniffed_video = sniffed_video.clone();
                }
                if !sniffed_audio.is_empty() {
                    existing.sniffed_audio = sniffed_audio.clone();
                }
                if pot.is_some() {
                    existing.pot = pot.clone();
                }
                existing.cached_at = Instant::now();
            })
            .or_insert_with(|| YouTubeFallbackBundle {
                hls_manifest_url,
                hls_headers,
                hls_variants,
                sniffed_video,
                sniffed_audio,
                pot,
                cached_at: Instant::now(),
            });
    }

    /// Process-global 20-minute cached `WEB` `visitorData` resolver (for WEB / MWEB / TVHTML5 /
    /// WEB_EMBEDDED_PLAYER ONLY — NEVER passed to mobile clients `ANDROID_VR`, `IOS`, `ANDROID`!).
    async fn fetch_base_visitor_data(
        &self,
        webview_hint: Option<&str>,
        force_refresh: bool,
    ) -> Option<String> {
        if let Some(valid_hint) = webview_hint.and_then(sanitize_short_visitor_data) {
            *web_visitor_cache().write() = Some((valid_hint.clone(), Instant::now()));
            *self.sw_visitor_data.write() = Some((valid_hint.clone(), Instant::now()));
            return Some(valid_hint);
        }

        if !force_refresh {
            {
                let guard = web_visitor_cache().read();
                if let Some((ref vd, ts)) = *guard {
                    if ts.elapsed() < VISITOR_DATA_TTL {
                        if let Some(valid) = sanitize_short_visitor_data(vd) {
                            return Some(valid);
                        }
                    }
                }
            }
            {
                let guard = self.sw_visitor_data.read();
                if let Some((ref vd, ts)) = *guard {
                    if ts.elapsed() < VISITOR_DATA_TTL {
                        if let Some(valid) = sanitize_short_visitor_data(vd) {
                            *web_visitor_cache().write() = Some((valid.clone(), ts));
                            return Some(valid);
                        }
                    }
                }
            }
        }

        if let Ok(client) = self.network.client_for_url(SW_JS_DATA_ENDPOINT) {
            if let Ok(Ok(resp)) = tokio::time::timeout(
                Duration::from_secs(6),
                client
                    .get(SW_JS_DATA_ENDPOINT)
                    .header(USER_AGENT, WEB_YT_USER_AGENT)
                    .header("Accept", "*/*")
                    .send(),
            )
            .await
            {
                if resp.status().is_success() {
                    if let Ok(raw_text) = resp.text().await {
                        let stripped = raw_text
                            .trim_start()
                            .strip_prefix(")]}'")
                            .unwrap_or(&raw_text)
                            .trim_start();
                        if let Ok(parsed_json) = serde_json::from_str::<Value>(stripped) {
                            if let Some(vd) = find_valid_sw_visitor_data(&parsed_json) {
                                let now = Instant::now();
                                *web_visitor_cache().write() = Some((vd.clone(), now));
                                *self.sw_visitor_data.write() = Some((vd.clone(), now));
                                info!(
                                    "Fetched & cached WEB visitorData via sw.js_data ({} chars, ttl=20m)",
                                    vd.len()
                                );
                                return Some(vd);
                            }
                        }
                    }
                } else {
                    warn!(
                        "GET /sw.js_data returned HTTP {}; falling back to WEB /youtubei/v1/visitor_id",
                        resp.status().as_u16()
                    );
                }
            }
        }

        // Fallback: mint clean ~48-char WEB visitorData via /youtubei/v1/visitor_id
        if let Ok(client) = self.network.client_for_url(INNERTUBE_VISITOR_ENDPOINT) {
            let web_body = json!({
                "context": {
                    "client": {
                        "clientName": "WEB",
                        "clientVersion": "2.20250312.04.00",
                        "platform": "DESKTOP",
                        "hl": "en",
                        "gl": "US"
                    }
                }
            });
            if let Ok(Ok(resp)) = tokio::time::timeout(
                Duration::from_secs(6),
                client
                    .post(INNERTUBE_VISITOR_ENDPOINT)
                    .header(USER_AGENT, WEB_YT_USER_AGENT)
                    .header("X-YouTube-Client-Name", "1")
                    .header("X-YouTube-Client-Version", "2.20250312.04.00")
                    .header("Content-Type", "application/json")
                    .json(&web_body)
                    .send(),
            )
            .await
            {
                if resp.status().is_success() {
                    if let Ok(root) = resp.json::<Value>().await {
                        if let Some(clean_vd) = root
                            .pointer("/responseContext/visitorData")
                            .and_then(Value::as_str)
                            .and_then(sanitize_short_visitor_data)
                        {
                            let now = Instant::now();
                            *web_visitor_cache().write() = Some((clean_vd.clone(), now));
                            *self.sw_visitor_data.write() = Some((clean_vd.clone(), now));
                            info!(
                                "Fetched & cached WEB visitorData via WEB visitor_id ({} chars, ttl=20m)",
                                clean_vd.len()
                            );
                            return Some(clean_vd);
                        }
                    }
                }
            }
        }

        warn!("Could not extract clean WEB visitorData from sw.js_data or WEB visitor_id");
        None
    }

    /// Strictly isolated per-client native `visitorData` resolver (20-minute TTL per profile).
    /// NEVER passes `WEB`-minted `visitorData` to mobile clients (`ANDROID_VR`, `IOS`, `ANDROID`).
    /// When `force_fresh == true`, immediately clears any cached entry and mints a brand-new
    /// native `visitorData` via `POST /youtubei/v1/visitor_id?prettyPrint=false` on the provided
    /// (zero-cookie) client, reading strictly `json["responseContext"]["visitorData"].as_str()`.
    async fn fetch_client_native_visitor_data(
        &self,
        client: &reqwest::Client,
        profile: &InnerTubeClientProfile,
        effective_version: &str,
        effective_ua: &str,
        force_fresh: bool,
    ) -> Option<String> {
        if force_fresh {
            self.client_visitor_data.remove(profile.profile_id);
        } else if let Some(entry) = self.client_visitor_data.get(profile.profile_id) {
            if entry.1.elapsed() < VISITOR_DATA_TTL {
                if let Some(valid) = sanitize_visitor_data(&entry.0) {
                    return Some(valid);
                }
            }
        }

        let mut client_obj = (profile.extra_client_fields)();
        if let Some(map) = client_obj.as_object_mut() {
            map.insert("clientName".into(), json!(profile.name));
            map.insert("clientVersion".into(), json!(effective_version));
        }
        let body = json!({
            "context": {
                "client": client_obj
            }
        });

        let Ok(Ok(resp)) = tokio::time::timeout(
            Duration::from_secs(6),
            client
                .post(INNERTUBE_VISITOR_ENDPOINT)
                .header(USER_AGENT, effective_ua)
                .header("X-YouTube-Client-Name", profile.client_header_id)
                .header("X-YouTube-Client-Version", effective_version)
                .header("Content-Type", "application/json")
                .json(&body)
                .send(),
        )
        .await
        else {
            return None;
        };

        if !resp.status().is_success() {
            return None;
        }

        let Ok(root) = resp.json::<Value>().await else {
            return None;
        };

        let raw_vd = root
            .pointer("/responseContext/visitorData")
            .and_then(Value::as_str)?;
        let Some(clean_vd) = sanitize_visitor_data(raw_vd) else {
            warn!(
                "Rejected invalid/oversized native visitorData from {} ({} bytes)",
                profile.profile_id,
                raw_vd.len()
            );
            return None;
        };

        self.client_visitor_data.insert(
            profile.profile_id.to_string(),
            (clean_vd.clone(), Instant::now()),
        );
        info!(
            "Fetched & cached native visitorData for {} v{} ({} chars, fresh={}, ttl=20m)",
            profile.profile_id,
            effective_version,
            clean_vd.len(),
            force_fresh
        );
        Some(clean_vd)
    }

    /// Resolves a live 5-digit YouTube `signatureTimestamp` (`sts`) with 6-hour caching:
    /// 1. Live WebView `sts` if valid 5-digit (`18000..=39999`)
    /// 2. Cached 6-hour `tv_sts_cache`
    /// 3. Live scrape from `player_js_url` (if known) or `https://www.youtube.com/tv` -> `base.js`
    /// 4. Safe fallback to `DEFAULT_YT_SIGNATURE_TIMESTAMP`
    async fn fetch_live_tv_sts(
        &self,
        webview_sts: Option<u64>,
        player_js_url: Option<&str>,
    ) -> u64 {
        if let Some(valid) = sanitize_youtube_sts(webview_sts) {
            *self.tv_sts_cache.write() = Some((valid, Instant::now()));
            return valid;
        }
        {
            let guard = self.tv_sts_cache.read();
            if let Some((sts, ts)) = *guard {
                if ts.elapsed() < TV_STS_CACHE_TTL {
                    return sts;
                }
            }
        }

        let extract_sts_from_text = |body: &str| -> Option<u64> {
            for needle in ["\"signatureTimestamp\":", "signatureTimestamp:", "\"sts\":", "sts:"] {
                if let Some(idx) = body.find(needle) {
                    let tail = &body[idx + needle.len()..];
                    let digits: String = tail
                        .trim_start()
                        .chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect();
                    if let Ok(parsed) = digits.parse::<u64>() {
                        if let Some(valid) = sanitize_youtube_sts(Some(parsed)) {
                            return Some(valid);
                        }
                    }
                }
            }
            None
        };

        if let Ok(client) = self.network.client_for_url("https://www.youtube.com/tv") {
            let mut candidate_js_url = player_js_url
                .map(str::trim)
                .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                .map(ToString::to_string);

            if candidate_js_url.is_none() {
                if let Ok(Ok(resp)) = tokio::time::timeout(
                    Duration::from_secs(6),
                    client
                        .get("https://www.youtube.com/tv")
                        .header(USER_AGENT, TV_YT_USER_AGENT)
                        .send(),
                )
                .await
                {
                    if resp.status().is_success() {
                        if let Ok(html) = resp.text().await {
                            if let Some(found) = extract_sts_from_text(&html) {
                                *self.tv_sts_cache.write() = Some((found, Instant::now()));
                                info!("Fetched & cached live YouTube TV sts={found} from /tv (ttl=6h)");
                                return found;
                            }
                            if let Some(pos) = html.find("/s/player/") {
                                let rest = &html[pos..];
                                if let Some(end) = rest.find("base.js") {
                                    let rel = &rest[..end + "base.js".len()];
                                    if !rel.contains('"') && !rel.contains('\'') && rel.len() < 180 {
                                        candidate_js_url = Some(format!("https://www.youtube.com{rel}"));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if let Some(js_url) = candidate_js_url {
                if let Ok(Ok(resp)) = tokio::time::timeout(
                    Duration::from_secs(8),
                    client
                        .get(&js_url)
                        .header(USER_AGENT, TV_YT_USER_AGENT)
                        .send(),
                )
                .await
                {
                    if resp.status().is_success() {
                        if let Ok(js_text) = resp.text().await {
                            if let Some(found) = extract_sts_from_text(&js_text) {
                                *self.tv_sts_cache.write() = Some((found, Instant::now()));
                                info!("Fetched & cached live YouTube sts={found} from base.js (ttl=6h)");
                                return found;
                            }
                        }
                    }
                }
            }
        }

        DEFAULT_YT_SIGNATURE_TIMESTAMP
    }

    /// Parses InnerTube `formats`/`adaptiveFormats` items and resolves any `signatureCipher` or
    /// uncached `n=` throttle parameter in ONE single batched coarse-grained JNI call to
    /// `NativeRustBridge.decipherYouTubeUrlsFromNative(playerJsUrl, payloadJson)` (caching solved
    /// `(player_js_url, n) -> solved_n` in memory so repeat videos require zero JNI round-trips).
    async fn decipher_innertube_formats_batch(
        &self,
        raw_items: &[(&Value, bool)],
        player_js_url: Option<&str>,
        stream_headers: &HashMap<String, String>,
        pot: Option<&str>,
    ) -> Vec<MediaStreamFormat> {
        let mut resolved_urls: Vec<Option<String>> = Vec::with_capacity(raw_items.len());
        let mut batch_entries: Vec<Value> = Vec::new();
        let js_key = player_js_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        for (idx, (item, _)) in raw_items.iter().enumerate() {
            let direct_url = item
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let sig_cipher = item
                .get("signatureCipher")
                .or_else(|| item.get("cipher"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());

            if let Some(url) = direct_url {
                let mut current_url = url.to_string();
                if let (Some(ref pjs), Some(n_val)) = (&js_key, extract_query_param_str(url, "n")) {
                    if let Some(cached_n) = self.n_sig_cache.get(&(pjs.clone(), n_val.clone())) {
                        current_url = replace_query_param(&current_url, "n", cached_n.value());
                    } else {
                        batch_entries.push(json!({
                            "idx": idx,
                            "url": url,
                            "n": n_val,
                        }));
                    }
                }
                resolved_urls.push(Some(current_url));
            } else if let Some(cipher) = sig_cipher {
                if js_key.is_some() {
                    batch_entries.push(json!({
                        "idx": idx,
                        "signatureCipher": cipher,
                    }));
                }
                resolved_urls.push(None);
            } else {
                resolved_urls.push(None);
            }
        }

        if !batch_entries.is_empty() {
            if let Some(ref pjs) = js_key {
                let payload_json = json!({ "items": batch_entries }).to_string();
                let pjs_owned = pjs.clone();
                let call_res = tokio::time::timeout(
                    Duration::from_secs(8),
                    tokio::task::spawn_blocking(move || {
                        crate::decipher_youtube_urls_via_webview(&pjs_owned, &payload_json)
                    }),
                )
                .await;

                if let Ok(Ok(Ok(raw_reply))) = call_res {
                    if let Ok(reply_val) = serde_json::from_str::<Value>(&raw_reply) {
                        // Cache any solved n-parameter mappings `(player_js_url, orig_n) -> solved_n`
                        if let Some(n_map) = reply_val.get("solved_n").and_then(Value::as_object) {
                            for (orig_n, solved_v) in n_map {
                                if let Some(solved_n) =
                                    solved_v.as_str().map(str::trim).filter(|s| !s.is_empty())
                                {
                                    self.n_sig_cache
                                        .insert((pjs.clone(), orig_n.clone()), solved_n.to_string());
                                }
                            }
                        }
                        // Apply explicitly deciphered URLs by index (`solved_urls: {"0": "https://..."}`)
                        if let Some(url_map) =
                            reply_val.get("solved_urls").and_then(Value::as_object)
                        {
                            for (idx_key, solved_u) in url_map {
                                if let (Ok(idx), Some(url_s)) = (
                                    idx_key.parse::<usize>(),
                                    solved_u.as_str().map(str::trim).filter(|s| !s.is_empty()),
                                ) {
                                    if idx < resolved_urls.len() {
                                        resolved_urls[idx] = Some(url_s.to_string());
                                    }
                                }
                            }
                        }
                        // Also apply newly cached n-values to all remaining direct URLs
                        for slot in resolved_urls.iter_mut().flatten() {
                            if let Some(n_val) = extract_query_param_str(slot, "n") {
                                if let Some(cached_n) = self.n_sig_cache.get(&(pjs.clone(), n_val)) {
                                    *slot = replace_query_param(slot, "n", cached_n.value());
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut out = Vec::with_capacity(raw_items.len());
        for ((item, is_prog), url_opt) in raw_items.iter().zip(resolved_urls.into_iter()) {
            let Some(final_url) = url_opt else {
                continue;
            };
            if let Some(stream) = parse_innertube_format_with_url(
                item,
                &final_url,
                *is_prog,
                stream_headers,
                pot,
            ) {
                out.push(stream);
            }
        }
        out
    }

    /// Executes `/youtubei/v1/player` with clean client-isolated `visitorData`, `poToken`, and cookie policy.
    /// When `force_fresh_roll == true` (used by Stage 2 `ANDROID_VR*` `&spc=` multi-roll escape),
    /// always spins up a brand-new isolated zero-cookie `reqwest::Client`, invalidates cached
    /// `visitorData`, mints a brand-new native `visitorData` + randomized `cpn`, and tries once.
    /// Returns `(response_json, used_cookie, effective_ua_used, used_pot)`.
    #[allow(clippy::too_many_arguments)]
    async fn post_innertube_player_with_retries(
        &self,
        client: &reqwest::Client,
        profile: &InnerTubeClientProfile,
        video_id: &str,
        effective_version: &str,
        effective_ua: &str,
        web_visitor_data: Option<&str>,
        webview_sts: u64,
        effective_profile_pot: Option<&str>,
        webview_cookie: Option<&str>,
        force_fresh_roll: bool,
    ) -> Option<(Value, bool, String, bool)> {
        #[derive(Clone, Copy)]
        enum VdPolicy {
            Omit,
            NativeCachedOrFresh,
            NativeForceFresh,
            WebVisitor,
        }
        struct PlayerAttempt<'a> {
            version: &'a str,
            ua: &'a str,
            vd_policy: VdPolicy,
            use_fresh_client: bool,
            send_cookie: bool,
            send_pot: bool,
        }

        let has_cookie = webview_cookie
            .map(|c| !c.trim().is_empty())
            .unwrap_or(false);
        let has_pot = effective_profile_pot
            .map(|p| !p.trim().is_empty())
            .unwrap_or(false);

        let attempts: Vec<PlayerAttempt<'_>> = if profile.profile_id.starts_with("ANDROID_VR") {
            if force_fresh_roll {
                // Multi-roll &spc= escape: fresh zero-cookie client + brand-new native visitorData
                vec![PlayerAttempt {
                    version: effective_version,
                    ua: effective_ua,
                    vd_policy: VdPolicy::NativeForceFresh,
                    use_fresh_client: true,
                    send_cookie: false,
                    send_pot: false,
                }]
            } else {
                let mut v = Vec::new();
                if has_pot {
                    v.push(PlayerAttempt {
                        version: effective_version,
                        ua: effective_ua,
                        vd_policy: VdPolicy::NativeCachedOrFresh,
                        use_fresh_client: false,
                        send_cookie: false,
                        send_pot: true,
                    });
                }
                v.push(PlayerAttempt {
                    version: effective_version,
                    ua: effective_ua,
                    vd_policy: VdPolicy::NativeCachedOrFresh,
                    use_fresh_client: false,
                    send_cookie: false,
                    send_pot: false,
                });
                v.push(PlayerAttempt {
                    version: effective_version,
                    ua: effective_ua,
                    vd_policy: VdPolicy::NativeForceFresh,
                    use_fresh_client: true,
                    send_cookie: false,
                    send_pot: false,
                });
                v.push(PlayerAttempt {
                    version: effective_version,
                    ua: effective_ua,
                    vd_policy: VdPolicy::Omit,
                    use_fresh_client: true,
                    send_cookie: false,
                    send_pot: false,
                });
                v
            }
        } else if profile.profile_id == "IOS" {
            let mut v = Vec::new();
            if has_pot {
                v.push(PlayerAttempt {
                    version: effective_version,
                    ua: effective_ua,
                    vd_policy: VdPolicy::Omit,
                    use_fresh_client: false,
                    send_cookie: false,
                    send_pot: true,
                });
            }
            v.push(PlayerAttempt {
                version: effective_version,
                ua: effective_ua,
                vd_policy: VdPolicy::Omit,
                use_fresh_client: false,
                send_cookie: false,
                send_pot: false,
            });
            v.push(PlayerAttempt {
                version: effective_version,
                ua: effective_ua,
                vd_policy: VdPolicy::NativeCachedOrFresh,
                use_fresh_client: false,
                send_cookie: false,
                send_pot: false,
            });
            v
        } else if profile.profile_id == "WEB_SAFARI" {
            let mut v = vec![PlayerAttempt {
                version: effective_version,
                ua: effective_ua,
                vd_policy: VdPolicy::WebVisitor,
                use_fresh_client: true,
                send_cookie: false,
                send_pot: has_pot,
            }];
            if has_pot {
                v.push(PlayerAttempt {
                    version: effective_version,
                    ua: effective_ua,
                    vd_policy: VdPolicy::WebVisitor,
                    use_fresh_client: true,
                    send_cookie: false,
                    send_pot: false,
                });
            }
            v
        } else if profile.is_mobile {
            vec![
                PlayerAttempt {
                    version: effective_version,
                    ua: effective_ua,
                    vd_policy: VdPolicy::Omit,
                    use_fresh_client: false,
                    send_cookie: false,
                    send_pot: false,
                },
                PlayerAttempt {
                    version: effective_version,
                    ua: effective_ua,
                    vd_policy: VdPolicy::NativeCachedOrFresh,
                    use_fresh_client: false,
                    send_cookie: false,
                    send_pot: false,
                },
            ]
        } else if profile.profile_id == "TVHTML5" {
            let mut v = vec![PlayerAttempt {
                version: effective_version,
                ua: effective_ua,
                vd_policy: VdPolicy::WebVisitor,
                use_fresh_client: false,
                send_cookie: false,
                send_pot: has_pot,
            }];
            if has_cookie {
                v.push(PlayerAttempt {
                    version: effective_version,
                    ua: effective_ua,
                    vd_policy: VdPolicy::WebVisitor,
                    use_fresh_client: false,
                    send_cookie: true,
                    send_pot: has_pot,
                });
            }
            v
        } else if profile.profile_id == "TVHTML5_SIMPLY_EMBEDDED_PLAYER" {
            let mut v = vec![PlayerAttempt {
                version: effective_version,
                ua: effective_ua,
                vd_policy: VdPolicy::WebVisitor,
                use_fresh_client: true,
                send_cookie: false,
                send_pot: has_pot,
            }];
            if has_pot {
                v.push(PlayerAttempt {
                    version: effective_version,
                    ua: effective_ua,
                    vd_policy: VdPolicy::WebVisitor,
                    use_fresh_client: true,
                    send_cookie: false,
                    send_pot: false,
                });
            }
            v
        } else {
            // MWEB: always send WebView poToken + visitorData + sts + Cookie + UA + m.youtube.com Origin
            vec![PlayerAttempt {
                version: effective_version,
                ua: effective_ua,
                vd_policy: VdPolicy::WebVisitor,
                use_fresh_client: false,
                send_cookie: has_cookie,
                send_pot: has_pot,
            }]
        };

        for (attempt_idx, attempt) in attempts.into_iter().enumerate() {
            let fresh_client_holder = if attempt.use_fresh_client {
                self.network
                    .fresh_zero_cookie_client(INNERTUBE_PLAYER_ENDPOINT)
                    .ok()
            } else {
                None
            };
            let active_client: &reqwest::Client = fresh_client_holder.as_ref().unwrap_or(client);

            let client_vd: Option<String> = match attempt.vd_policy {
                VdPolicy::Omit => None,
                VdPolicy::NativeCachedOrFresh => {
                    self.fetch_client_native_visitor_data(
                        active_client,
                        profile,
                        attempt.version,
                        attempt.ua,
                        false,
                    )
                    .await
                }
                VdPolicy::NativeForceFresh => {
                    self.fetch_client_native_visitor_data(
                        active_client,
                        profile,
                        attempt.version,
                        attempt.ua,
                        true,
                    )
                    .await
                }
                VdPolicy::WebVisitor => web_visitor_data.and_then(sanitize_short_visitor_data),
            };

            if profile.is_mobile
                && !profile.profile_id.starts_with("ANDROID_VR")
                && matches!(attempt.vd_policy, VdPolicy::NativeCachedOrFresh)
                && client_vd.is_none()
            {
                break;
            }

            let mut client_obj = (profile.extra_client_fields)();
            if let Some(map) = client_obj.as_object_mut() {
                map.insert("clientName".into(), json!(profile.name));
                map.insert("clientVersion".into(), json!(attempt.version));
                if let Some(ref vd) = client_vd {
                    map.insert("visitorData".into(), json!(vd));
                }
            }

            let mut context_obj = json!({
                "client": client_obj
            });
            if profile.include_third_party_embed {
                if let Some(ctx_map) = context_obj.as_object_mut() {
                    ctx_map.insert(
                        "thirdParty".into(),
                        json!({ "embedUrl": "https://www.youtube.com/" }),
                    );
                }
            }

            let cpn = generate_random_cpn();
            let mut payload = json!({
                "videoId": video_id,
                "cpn": cpn,
                "context": context_obj,
                "contentCheckOk": true,
                "racyCheckOk": true
            });
            if profile.include_sts {
                if let Some(root_map) = payload.as_object_mut() {
                    root_map.insert(
                        "playbackContext".into(),
                        json!({
                            "contentPlaybackContext": {
                                "signatureTimestamp": webview_sts
                            }
                        }),
                    );
                }
            }
            let actually_sent_pot = if attempt.send_pot {
                if let Some(po_token) = effective_profile_pot.filter(|p| !p.trim().is_empty()) {
                    if let Some(root_map) = payload.as_object_mut() {
                        root_map.insert(
                            "serviceIntegrityDimensions".into(),
                            json!({ "poToken": po_token }),
                        );
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            };

            let mut req = active_client
                .post(INNERTUBE_PLAYER_ENDPOINT)
                .header(USER_AGENT, attempt.ua)
                .header("X-YouTube-Client-Name", profile.client_header_id)
                .header("X-YouTube-Client-Version", attempt.version)
                .header("Content-Type", "application/json");
            if let Some(ref vd) = client_vd {
                req = req.header("X-Goog-Visitor-Id", vd.as_str());
            }
            if !profile.is_mobile {
                if profile.profile_id == "MWEB" {
                    req = req
                        .header("Origin", "https://m.youtube.com")
                        .header("Referer", "https://m.youtube.com/");
                } else if !profile.name.starts_with("TVHTML5") {
                    req = req
                        .header("Origin", "https://www.youtube.com")
                        .header("Referer", "https://www.youtube.com/");
                }
                if attempt.send_cookie {
                    if let Some(cookie) = webview_cookie.filter(|c| !c.trim().is_empty()) {
                        req = req.header("Cookie", cookie);
                    }
                }
            }

            let Ok(resp_res) =
                tokio::time::timeout(Duration::from_secs(12), req.json(&payload).send()).await
            else {
                warn!(
                    "InnerTube {} v{} request timed out for {video_id} (attempt={}, pot={})",
                    profile.profile_id,
                    attempt.version,
                    attempt_idx + 1,
                    actually_sent_pot
                );
                if profile.is_mobile {
                    self.client_visitor_data.remove(profile.profile_id);
                }
                continue;
            };
            let Ok(resp) = resp_res else {
                warn!(
                    "InnerTube {} v{} request failed for {video_id} (attempt={}, pot={})",
                    profile.profile_id,
                    attempt.version,
                    attempt_idx + 1,
                    actually_sent_pot
                );
                if profile.is_mobile {
                    self.client_visitor_data.remove(profile.profile_id);
                }
                continue;
            };
            let status_u16 = resp.status().as_u16();
            if !resp.status().is_success() {
                warn!(
                    "InnerTube {} v{} returned HTTP {} for {video_id} (attempt={}, pot={})",
                    profile.profile_id,
                    attempt.version,
                    status_u16,
                    attempt_idx + 1,
                    actually_sent_pot
                );
                if profile.is_mobile {
                    self.client_visitor_data.remove(profile.profile_id);
                }
                continue;
            }
            let Ok(root) = resp.json::<Value>().await else {
                continue;
            };

            let playability = root
                .pointer("/playabilityStatus/status")
                .and_then(Value::as_str)
                .unwrap_or("");
            if playability != "OK" {
                warn!(
                    "InnerTube {} v{} playability status '{}' for {video_id} (attempt={}, has_vd={}, fresh_client={}, cookie={}, pot={})",
                    profile.profile_id,
                    attempt.version,
                    playability,
                    attempt_idx + 1,
                    client_vd.is_some(),
                    attempt.use_fresh_client,
                    attempt.send_cookie,
                    actually_sent_pot
                );
                if profile.is_mobile {
                    self.client_visitor_data.remove(profile.profile_id);
                }
                continue;
            }

            return Some((
                root,
                attempt.send_cookie,
                attempt.ua.to_string(),
                actually_sent_pot,
            ));
        }

        None
    }

    fn get_cached(&self, lookup_key: &str) -> Option<MediaFetchResult> {
        let resolved_key = self
            .cache_lookup_index
            .get(lookup_key)
            .map(|e| e.value().clone())
            .unwrap_or_else(|| lookup_key.to_string());
        if let Some(entry) = self.cache.get(&resolved_key) {
            if entry.cached_at.elapsed() < MEDIA_CACHE_TTL && entry.result.has_any_streams() {
                return Some(entry.result.clone());
            }
        }
        self.cache.remove(&resolved_key);
        self.cache_lookup_index.remove(lookup_key);
        None
    }

    fn put_cached(&self, lookup_key: String, result: MediaFetchResult) {
        // NEVER cache a 0-format failure!
        if !result.has_any_streams() {
            return;
        }
        if self.cache.len() >= MAX_MEDIA_CACHE_ENTRIES {
            let expired: Vec<String> = self
                .cache
                .iter()
                .filter(|e| e.value().cached_at.elapsed() >= MEDIA_CACHE_TTL)
                .map(|e| e.key().clone())
                .collect();
            for k in expired {
                self.cache.remove(&k);
            }
        }
        let hls_present = result.progressive_streams.iter().any(|s| s.is_hls)
            || result.adaptive_audio_streams.iter().any(|s| s.is_hls);
        let format_count = result.progressive_streams.len()
            + result.adaptive_video_streams.len()
            + result.adaptive_audio_streams.len();
        let full_key = format!("{lookup_key}|hls:{hls_present}|n:{format_count}");
        self.cache_lookup_index
            .insert(lookup_key, full_key.clone());
        self.cache.insert(
            full_key,
            CachedMediaEntry {
                result,
                cached_at: Instant::now(),
            },
        );
    }

    /// Native paste-link URL probe supporting YouTube pages, direct HTTP/HTTPS downloads
    /// (with up to 8 redirects, 10s timeout, `HEAD` + `GET Range: bytes=0-0` fallback,
    /// RFC 5987 `filename*=` parsing, and compound extension preservation), `magnet:`, and `ed2k://`.
    pub async fn probe_download_url(
        &self,
        raw_url: &str,
        headers_json: Option<&str>,
        settings: &AppSettings,
    ) -> UrlProbeResult {
        let trimmed = raw_url.trim();
        let make_err = |msg: String| UrlProbeResult {
            ok: false,
            is_media_page: false,
            title: String::new(),
            filename: String::new(),
            base_name: String::new(),
            extension: String::new(),
            mime_type: String::new(),
            total_bytes: 0,
            supports_range: false,
            resolved_url: trimmed.to_string(),
            formats: Vec::new(),
            error: Some(msg),
        };

        if trimmed.is_empty() {
            return make_err("URL cannot be empty".to_string());
        }

        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("magnet:") {
            let dn = extract_magnet_display_name(trimmed).unwrap_or_else(|| "torrent_download".to_string());
            let ext = extract_preserved_extension(&dn);
            let filename = enforce_preserved_extension(&dn, &ext);
            let base_name = strip_extension_suffix(&filename, &ext);
            return UrlProbeResult {
                ok: true,
                is_media_page: false,
                title: dn,
                filename,
                base_name,
                extension: ext,
                mime_type: "application/x-bittorrent".to_string(),
                total_bytes: 0,
                supports_range: true,
                resolved_url: trimmed.to_string(),
                formats: Vec::new(),
                error: None,
            };
        }

        if lower.starts_with("ed2k://") {
            match parse_ed2k_uri(trimmed) {
                Ok(uri) => {
                    let ext = extract_preserved_extension(&uri.file_name);
                    let filename = enforce_preserved_extension(&uri.file_name, &ext);
                    let base_name = strip_extension_suffix(&filename, &ext);
                    return UrlProbeResult {
                        ok: true,
                        is_media_page: false,
                        title: uri.file_name.clone(),
                        filename,
                        base_name,
                        extension: ext,
                        mime_type: "application/octet-stream".to_string(),
                        total_bytes: uri.file_size,
                        supports_range: !uri.http_mirrors.is_empty(),
                        resolved_url: trimmed.to_string(),
                        formats: Vec::new(),
                        error: None,
                    };
                }
                Err(e) => return make_err(format!("Invalid eD2k link: {e}")),
            }
        }

        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return make_err("Unsupported URL scheme (expected http://, https://, magnet:, or ed2k://)".to_string());
        }

        if Url::parse(trimmed).is_err() {
            return make_err("Malformed URL".to_string());
        }

        // YouTube URLs -> extract ALL available qualities (2160p down to 144p + Audio)
        if extract_youtube_video_id(trimmed).is_some() {
            let media = self.fetch_media_formats(trimmed, &[], settings).await;
            let mut formats: Vec<MediaStreamFormat> = Vec::new();
            let mut seen_video_buckets: HashSet<(u32, u32)> = HashSet::new();

            // Prefer adaptive video streams (paired with audio) and HLS progressive variants,
            // merging any distinct progressive-only resolutions (e.g. 360p) cleanly.
            let mut combined_video: Vec<MediaStreamFormat> = Vec::new();
            combined_video.extend(media.adaptive_video_streams.iter().cloned());
            combined_video.extend(media.progressive_streams.iter().cloned());
            combined_video.sort_by(|a, b| {
                b.height
                    .unwrap_or(0)
                    .cmp(&a.height.unwrap_or(0))
                    .then_with(|| b.fps.unwrap_or(0).cmp(&a.fps.unwrap_or(0)))
                    .then_with(|| u8::from(b.is_hls).cmp(&u8::from(a.is_hls)))
                    .then_with(|| mp4_video_codec_rank(b).cmp(&mp4_video_codec_rank(a)))
                    .then_with(|| b.bitrate_bps.cmp(&a.bitrate_bps))
            });
            for v in combined_video {
                let h = v.height.unwrap_or(0);
                let fps_bucket = if v.fps.unwrap_or(30) >= 48 { 60 } else { 30 };
                if h == 0 || seen_video_buckets.insert((h, fps_bucket)) {
                    formats.push(v);
                }
            }
            formats.extend(media.adaptive_audio_streams.iter().cloned());

            if formats.is_empty() {
                return make_err(
                    media
                        .error
                        .unwrap_or_else(|| "No playable YouTube streams found".to_string()),
                );
            }

            let top_bytes = formats
                .first()
                .map(|f| f.content_length_bytes.saturating_add(f.paired_audio_bytes))
                .unwrap_or(0);
            let title = media.title.trim().to_string();
            let ext = ".mp4".to_string();
            let filename = enforce_preserved_extension(
                if title.is_empty() { "youtube_video" } else { &title },
                &ext,
            );
            let base_name = strip_extension_suffix(&filename, &ext);

            return UrlProbeResult {
                ok: true,
                is_media_page: true,
                title: if title.is_empty() { base_name.clone() } else { title },
                filename,
                base_name,
                extension: ext,
                mime_type: "video/mp4".to_string(),
                total_bytes: top_bytes,
                supports_range: true,
                resolved_url: trimmed.to_string(),
                formats,
                error: None,
            };
        }

        // Direct HTTP/HTTPS URL probe (up to 8 redirects, 10s timeout, HEAD -> GET Range: bytes=0-0 fallback)
        let custom_headers: HashMap<String, String> = headers_json
            .and_then(|raw| {
                let t = raw.trim();
                if t.is_empty() {
                    None
                } else {
                    serde_json::from_str::<HashMap<String, String>>(t).ok()
                }
            })
            .unwrap_or_default();

        let resolved_ua = resolve_user_agent_for_url(trimmed, settings);
        let probe_client = if self.network.is_orbot_enabled() || is_onion_url(trimmed) {
            match self.network.client_for_url(trimmed) {
                Ok(c) => c,
                Err(e) => return make_err(format!("Failed to initialize probe client: {e}")),
            }
        } else {
            match reqwest::Client::builder()
                .use_rustls_tls()
                .redirect(reqwest::redirect::Policy::limited(8))
                .connect_timeout(Duration::from_secs(8))
                .timeout(Duration::from_secs(10))
                .user_agent(resolved_ua.clone())
                .build()
            {
                Ok(c) => c,
                Err(e) => return make_err(format!("Failed to initialize HTTP probe client: {e}")),
            }
        };

        let has_custom_ua = custom_headers
            .keys()
            .any(|k| k.trim().eq_ignore_ascii_case("user-agent"));
        let apply_headers = |mut builder: reqwest::RequestBuilder| -> reqwest::RequestBuilder {
            if !has_custom_ua {
                if let Ok(ua_val) = HeaderValue::from_str(&resolved_ua) {
                    builder = builder.header(USER_AGENT, ua_val);
                }
            }
            for (k, v) in &custom_headers {
                if let (Ok(name), Ok(val)) = (
                    HeaderName::from_bytes(k.trim().as_bytes()),
                    HeaderValue::from_str(v.trim()),
                ) {
                    if !name.as_str().eq_ignore_ascii_case("range") {
                        builder = builder.header(name, val);
                    }
                }
            }
            builder
        };

        let mut final_url = trimmed.to_string();
        let mut mime_type = String::new();
        let mut content_disp_name: Option<String> = None;
        let mut total_bytes: u64 = 0;
        let mut supports_range = false;
        let mut etag: Option<String> = None;
        let mut last_modified: Option<String> = None;
        let mut need_range_get = true;
        let mut last_http_err: Option<String> = None;

        if let Ok(Ok(resp)) = tokio::time::timeout(
            Duration::from_secs(10),
            apply_headers(probe_client.head(trimmed)).send(),
        )
        .await
        {
            let status = resp.status();
            final_url = resp.url().to_string();
            if status.is_success() {
                if let Some(ct) = resp.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
                    mime_type = ct
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                }
                if let Some(cd) = resp
                    .headers()
                    .get("content-disposition")
                    .and_then(|v| v.to_str().ok())
                {
                    content_disp_name = parse_content_disposition_filename(cd);
                }
                if let Some(cl) = resp
                    .headers()
                    .get(CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok())
                {
                    total_bytes = cl;
                }
                if let Some(ar) = resp
                    .headers()
                    .get("accept-ranges")
                    .and_then(|v| v.to_str().ok())
                {
                    supports_range = ar.to_ascii_lowercase().contains("bytes");
                }
                if let Some(et) = resp.headers().get(ETAG).and_then(|v| v.to_str().ok()) {
                    let t = et.trim();
                    if !t.is_empty() {
                        etag = Some(t.to_string());
                    }
                }
                if let Some(lm) = resp.headers().get(LAST_MODIFIED).and_then(|v| v.to_str().ok()) {
                    let t = lm.trim();
                    if !t.is_empty() {
                        last_modified = Some(t.to_string());
                    }
                }
                if total_bytes > 0 || content_disp_name.is_some() {
                    need_range_get = false;
                }
            } else if !matches!(
                status,
                StatusCode::METHOD_NOT_ALLOWED
                    | StatusCode::FORBIDDEN
                    | StatusCode::NOT_IMPLEMENTED
                    | StatusCode::BAD_REQUEST
            ) {
                last_http_err = Some(format!("HTTP {}", status.as_u16()));
            }
        }

        if need_range_get {
            match tokio::time::timeout(
                Duration::from_secs(10),
                apply_headers(probe_client.get(trimmed).header("Range", "bytes=0-0")).send(),
            )
            .await
            {
                Ok(Ok(resp)) => {
                    let status = resp.status();
                    final_url = resp.url().to_string();
                    if status.is_success() || status == StatusCode::PARTIAL_CONTENT {
                        if status == StatusCode::PARTIAL_CONTENT {
                            supports_range = true;
                        } else if let Some(ar) = resp
                            .headers()
                            .get("accept-ranges")
                            .and_then(|v| v.to_str().ok())
                        {
                            supports_range = ar.to_ascii_lowercase().contains("bytes");
                        }
                        if let Some(ct) =
                            resp.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok())
                        {
                            let parsed_mime = ct
                                .split(';')
                                .next()
                                .unwrap_or("")
                                .trim()
                                .to_ascii_lowercase();
                            if !parsed_mime.is_empty() {
                                mime_type = parsed_mime;
                            }
                        }
                        if content_disp_name.is_none() {
                            if let Some(cd) = resp
                                .headers()
                                .get("content-disposition")
                                .and_then(|v| v.to_str().ok())
                            {
                                content_disp_name = parse_content_disposition_filename(cd);
                            }
                        }
                        if etag.is_none() {
                            if let Some(et) = resp.headers().get(ETAG).and_then(|v| v.to_str().ok()) {
                                let t = et.trim();
                                if !t.is_empty() {
                                    etag = Some(t.to_string());
                                }
                            }
                        }
                        if last_modified.is_none() {
                            if let Some(lm) = resp
                                .headers()
                                .get(LAST_MODIFIED)
                                .and_then(|v| v.to_str().ok())
                            {
                                let t = lm.trim();
                                if !t.is_empty() {
                                    last_modified = Some(t.to_string());
                                }
                            }
                        }
                        if let Some(cr) = resp
                            .headers()
                            .get(CONTENT_RANGE)
                            .and_then(|v| v.to_str().ok())
                            .and_then(parse_content_range_total)
                        {
                            total_bytes = cr;
                        } else if status != StatusCode::PARTIAL_CONTENT {
                            if let Some(cl) = resp
                                .headers()
                                .get(CONTENT_LENGTH)
                                .and_then(|v| v.to_str().ok())
                                .and_then(|s| s.trim().parse::<u64>().ok())
                            {
                                total_bytes = cl;
                            }
                        }
                        drop(resp);
                    } else {
                        last_http_err = Some(format!("HTTP {}", status.as_u16()));
                    }
                }
                Ok(Err(e)) => {
                    if total_bytes == 0 && content_disp_name.is_none() && mime_type.is_empty() {
                        return make_err(format!("Probe request failed: {e}"));
                    }
                }
                Err(_) => {
                    if total_bytes == 0 && content_disp_name.is_none() && mime_type.is_empty() {
                        return make_err("Probe request timed out after 10s".to_string());
                    }
                }
            }
        }

        if let Some(err_msg) = last_http_err {
            if total_bytes == 0 && content_disp_name.is_none() && mime_type.is_empty() {
                return make_err(err_msg);
            }
        }

        // Priority: Content-Disposition (RFC 5987 filename*= -> filename=) -> URL path basename -> MIME fallback
        let url_basename = extract_url_path_basename(&final_url);
        let raw_name = content_disp_name
            .filter(|s| !s.trim().is_empty())
            .or(url_basename)
            .unwrap_or_else(|| "download".to_string());

        let mut ext = extract_preserved_extension(&raw_name);
        if ext.is_empty() {
            ext = infer_extension_from_mime(&mime_type).to_string();
        }
        let filename = enforce_preserved_extension(&raw_name, &ext);
        let base_name = strip_extension_suffix(&filename, &ext);
        let effective_mime = if mime_type.is_empty() {
            "application/octet-stream".to_string()
        } else {
            mime_type
        };

        // Store 5-minute TTL probed metadata under BOTH original_url and resolved_url so
        // clicking Download in the bottom sheet jumps straight to workers with ZERO second probe!
        self.store_probed_metadata(ProbedDownloadInfo {
            original_url: trimmed.to_string(),
            resolved_url: final_url.clone(),
            filename: filename.clone(),
            mime_type: effective_mime.clone(),
            total_bytes,
            supports_range,
            etag,
            last_modified,
            probed_at: Instant::now(),
        });
        info!(
            "Cached probed metadata (total_bytes={}, supports_range={}, filename='{}', resolved='{}')",
            total_bytes, supports_range, filename, final_url
        );

        UrlProbeResult {
            ok: true,
            is_media_page: false,
            title: base_name.clone(),
            filename,
            base_name,
            extension: ext,
            mime_type: effective_mime,
            total_bytes,
            supports_range,
            resolved_url: final_url,
            formats: Vec::new(),
            error: None,
        }
    }

    pub async fn fetch_media_formats(
        &self,
        page_url: &str,
        sniffed_entries: &[SniffedMediaEntry],
        settings: &AppSettings,
    ) -> MediaFetchResult {
        let trimmed = page_url.trim();
        let yt_video_id = extract_youtube_video_id(trimmed);

        // ALWAYS ingest live WebView pot= / visitorData / sts / cookies / hlsManifestUrl /
        // googlevideo streams BEFORE checking cache so stale entries never mask live auth.
        let active_wv_session =
            self.ingest_webview_youtube_session(yt_video_id.as_deref(), trimmed, sniffed_entries);

        let effective_vid = yt_video_id.or_else(|| {
            active_wv_session
                .as_ref()
                .and_then(|s| s.video_id.clone())
        });

        let cache_key = build_cache_key(
            trimmed,
            effective_vid.as_deref(),
            sniffed_entries,
            active_wv_session.as_ref(),
        );
        // Coalesce ALL concurrent YouTube fetches strictly by `yt:<video_id>` (ignoring `in:0` vs `in:1`!)
        let inflight_key = effective_vid
            .as_deref()
            .map(|v| format!("yt:{v}"))
            .unwrap_or_else(|| cache_key.clone());

        // 1. Fast path: 10-minute in-memory cache hit (check exact key, then video-level key)
        if let Some(mut cached) = self
            .get_cached(&cache_key)
            .or_else(|| {
                if inflight_key != cache_key {
                    self.get_cached(&inflight_key)
                } else {
                    None
                }
            })
        {
            if let Some(ref session) = active_wv_session {
                if effective_vid.is_some() && apply_webview_session_to_result(&mut cached, session) {
                    self.put_cached(cache_key.clone(), cached.clone());
                    if inflight_key != cache_key {
                        self.put_cached(inflight_key.clone(), cached.clone());
                    }
                }
            }
            info!("MediaFetcher cache hit for {cache_key}");
            return cached;
        }

        // 2. Race-free in-flight coalescing strictly keyed by `yt:<video_id>` for YouTube
        loop {
            if let Some(mut existing_rx) = self
                .inflight
                .get(&inflight_key)
                .map(|e| e.value().clone())
            {
                info!(
                    "MediaFetcher coalescing duplicate in-flight request for {inflight_key} (req={cache_key})"
                );
                let _ = existing_rx.wait_for(|done| *done).await;
                if let Some(mut cached) = self
                    .get_cached(&cache_key)
                    .or_else(|| self.get_cached(&inflight_key))
                {
                    if let Some(ref session) = active_wv_session {
                        if effective_vid.is_some()
                            && apply_webview_session_to_result(&mut cached, session)
                        {
                            self.put_cached(cache_key.clone(), cached.clone());
                            if inflight_key != cache_key {
                                self.put_cached(inflight_key.clone(), cached.clone());
                            }
                        }
                    }
                    return cached;
                }
                continue;
            }

            let (tx, rx) = watch::channel(false);
            let mut acquired = false;
            self.inflight.entry(inflight_key.clone()).or_insert_with(|| {
                acquired = true;
                rx
            });

            if acquired {
                let guard = InflightGuard {
                    inflight: &self.inflight,
                    key: inflight_key.clone(),
                    tx,
                    final_value: Some(true),
                };
                let yt_cancel_ctx = if effective_vid.is_some() {
                    Some(self.begin_youtube_fetch_epoch())
                } else {
                    None
                };
                let result = self
                    .fetch_media_formats_uncached(
                        trimmed,
                        effective_vid.as_deref(),
                        sniffed_entries,
                        active_wv_session.as_ref(),
                        yt_cancel_ctx.as_ref().map(|(e, rx)| (*e, rx)),
                        settings,
                    )
                    .await;
                let was_cancelled = yt_cancel_ctx
                    .as_ref()
                    .map(|(e, rx)| self.is_youtube_fetch_cancelled(*e, rx))
                    .unwrap_or(false);
                if !was_cancelled {
                    self.put_cached(cache_key.clone(), result.clone());
                    if inflight_key != cache_key {
                        self.put_cached(inflight_key, result.clone());
                    }
                } else {
                    info!("MediaFetcher skipped caching cancelled YouTube extraction for {cache_key}");
                }
                guard.finish(true);
                return result;
            }
        }
    }

    async fn fetch_media_formats_uncached(
        &self,
        trimmed: &str,
        yt_video_id: Option<&str>,
        sniffed_entries: &[SniffedMediaEntry],
        active_wv_session: Option<&WebViewYouTubeSession>,
        cancel_ctx: Option<(u64, &watch::Receiver<bool>)>,
        settings: &AppSettings,
    ) -> MediaFetchResult {
        if let Some(video_id) = yt_video_id {
            let sniffed_yt = extract_sniffed_youtube_context(sniffed_entries, trimmed);
            let effective_pot = sniffed_yt
                .pot
                .as_deref()
                .or_else(|| active_wv_session.and_then(|s| s.pot.as_deref()));
            let effective_visitor_hint = sniffed_yt
                .visitor_data
                .as_deref()
                .or_else(|| active_wv_session.and_then(|s| s.visitor_data.as_deref()));

            // Step 1: Expand & verify WebView HLS manifest (first+last seg) + dual-point verify live WebView streams
            let mut webview_hls_verified_video: Vec<MediaStreamFormat> = Vec::new();
            let mut webview_hls_verified_audio: Vec<MediaStreamFormat> = Vec::new();
            let mut webview_hls_unverified_video: Vec<MediaStreamFormat> = Vec::new();
            let mut webview_hls_unverified_audio: Vec<MediaStreamFormat> = Vec::new();
            let mut webview_hls_duration: u64 = 0;

            if let Some(wv_hls_url) = sniffed_yt
                .hls_manifest_url
                .as_deref()
                .or_else(|| active_wv_session.and_then(|s| s.hls_manifest_url.as_deref()))
            {
                let mut hls_hdrs = HashMap::new();
                if let Some(ua) = active_wv_session.and_then(|s| s.user_agent.as_deref()) {
                    hls_hdrs.insert("User-Agent".to_string(), ua.to_string());
                }
                if let Some(cookie) = active_wv_session.and_then(|s| s.cookie.as_deref()) {
                    hls_hdrs.insert("Cookie".to_string(), cookie.to_string());
                }
                let clean_hls_hdrs = sanitize_youtube_stream_headers(wv_hls_url, &hls_hdrs);
                let outcome = self.probe_as_hls(wv_hls_url, &clean_hls_hdrs, settings).await;
                webview_hls_duration = outcome.duration_secs;
                let top_ok = if let Some(first_v) = outcome.streams.first() {
                    verify_hls_variant_playable(
                        &self.network,
                        &first_v.url,
                        &first_v.required_headers,
                        settings,
                    )
                    .await
                } else {
                    false
                };
                if top_ok {
                    webview_hls_verified_video = outcome.streams;
                    webview_hls_verified_audio = outcome.audio_streams;
                } else {
                    webview_hls_unverified_video = outcome.streams;
                    webview_hls_unverified_audio = outcome.audio_streams;
                }
            }

            let mut verified_wv_session: Option<WebViewYouTubeSession> = None;
            let mut unverified_wv_session: Option<WebViewYouTubeSession> = None;
            if let Some(session) = active_wv_session {
                let mut verified = session.clone();
                let v_fut = async {
                    if let Some(top_v) = verified.adaptive_video.first() {
                        let url = append_pot_if_missing(
                            &strip_gvs_transient_params(&top_v.url),
                            effective_pot,
                        );
                        let (tier, h, t) = self
                            .verify_youtube_stream_full_range(
                                &url,
                                &top_v.required_headers,
                                top_v.content_length_bytes,
                                settings,
                            )
                            .await;
                        info!(
                            "InnerTube WEBVIEW_VID verify (vid={}, head={}, tail75={:?}, tier={})",
                            video_id,
                            h,
                            t,
                            tier.as_str()
                        );
                        tier == VerifyTier::FullRangeVerified
                    } else {
                        false
                    }
                };
                let a_fut = async {
                    if let Some(top_a) = verified.adaptive_audio.first() {
                        let url = append_pot_if_missing(
                            &strip_gvs_transient_params(&top_a.url),
                            effective_pot,
                        );
                        let (tier, h, t) = self
                            .verify_youtube_stream_full_range(
                                &url,
                                &top_a.required_headers,
                                top_a.content_length_bytes,
                                settings,
                            )
                            .await;
                        info!(
                            "InnerTube WEBVIEW_AUD verify (vid={}, head={}, tail75={:?}, tier={})",
                            video_id,
                            h,
                            t,
                            tier.as_str()
                        );
                        tier == VerifyTier::FullRangeVerified
                    } else {
                        false
                    }
                };
                let p_fut = async {
                    if let Some(top_p) = verified.progressive.first() {
                        let url = append_pot_if_missing(
                            &strip_gvs_transient_params(&top_p.url),
                            effective_pot,
                        );
                        let (tier, h, t) = self
                            .verify_youtube_stream_full_range(
                                &url,
                                &top_p.required_headers,
                                top_p.content_length_bytes,
                                settings,
                            )
                            .await;
                        info!(
                            "InnerTube WEBVIEW_PROG verify (vid={}, head={}, tail75={:?}, tier={})",
                            video_id,
                            h,
                            t,
                            tier.as_str()
                        );
                        tier == VerifyTier::FullRangeVerified
                    } else {
                        false
                    }
                };
                let (vid_ok, aud_ok, prog_ok) = tokio::join!(v_fut, a_fut, p_fut);
                if !vid_ok {
                    verified.adaptive_video.clear();
                }
                if !aud_ok {
                    verified.adaptive_audio.clear();
                }
                if !prog_ok {
                    verified.progressive.clear();
                }
                verified_wv_session = Some(verified);
                unverified_wv_session = Some(session.clone());
            }

            // Step 2: Run 5-stage full-range-verified InnerTube ladder
            // (stops ONLY on FullRangeVerified or first+last verified HLS; never stops early on HeadOnlyCapped60s)
            let mut yt_res = self
                .fetch_youtube_innertube(
                    trimmed,
                    video_id,
                    effective_pot,
                    effective_visitor_hint,
                    active_wv_session,
                    &[],
                    true,
                    true,
                    true,
                    cancel_ctx,
                    settings,
                )
                .await
                .unwrap_or_else(|| MediaFetchResult {
                    source_url: trimmed.to_string(),
                    extractor: "webview_youtube".to_string(),
                    video_id: Some(video_id.to_string()),
                    title: active_wv_session
                        .and_then(|s| s.title.clone())
                        .unwrap_or_else(|| format!("YouTube Video ({video_id})")),
                    author: active_wv_session.and_then(|s| s.author.clone()),
                    thumbnail_url: active_wv_session
                        .and_then(|s| s.thumbnail_url.clone())
                        .or_else(|| {
                            Some(format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"))
                        }),
                    duration_secs: sniffed_yt
                        .max_duration_secs
                        .max(webview_hls_duration)
                        .max(active_wv_session.map(|s| s.max_duration_secs).unwrap_or(0)),
                    progressive_streams: Vec::new(),
                    adaptive_video_streams: Vec::new(),
                    adaptive_audio_streams: Vec::new(),
                    error: None,
                });

            // Apply WebView metadata if InnerTube lacked title/author/duration
            if let Some(session) = active_wv_session {
                if yt_res.title.starts_with("YouTube Video") {
                    if let Some(ref t) = session.title {
                        if !t.trim().is_empty() {
                            yt_res.title = t.clone();
                        }
                    }
                }
                if yt_res.author.is_none() && session.author.is_some() {
                    yt_res.author = session.author.clone();
                }
                if yt_res.duration_secs == 0 && session.duration_secs > 0 {
                    yt_res.duration_secs = session.duration_secs;
                }
                if yt_res.thumbnail_url.is_none() && session.thumbnail_url.is_some() {
                    yt_res.thumbnail_url = session.thumbnail_url.clone();
                }
            }

            // Merge verified WebView HLS + FullRangeVerified WebView direct streams
            if !webview_hls_verified_video.is_empty() {
                merge_youtube_streams_dedup(
                    &mut yt_res.progressive_streams,
                    webview_hls_verified_video,
                    true,
                );
            }
            if !webview_hls_verified_audio.is_empty() {
                merge_youtube_streams_dedup(
                    &mut yt_res.adaptive_audio_streams,
                    webview_hls_verified_audio,
                    true,
                );
            }
            if let Some(ref session) = verified_wv_session {
                apply_webview_session_to_result(&mut yt_res, session);
            }

            // Last-resort guarantee: NEVER return 0 qualities if WebView captured unverified streams/HLS
            if !yt_res.has_any_streams() {
                if !webview_hls_unverified_video.is_empty() {
                    merge_youtube_streams_dedup(
                        &mut yt_res.progressive_streams,
                        webview_hls_unverified_video,
                        false,
                    );
                }
                if !webview_hls_unverified_audio.is_empty() {
                    merge_youtube_streams_dedup(
                        &mut yt_res.adaptive_audio_streams,
                        webview_hls_unverified_audio,
                        false,
                    );
                }
                if let Some(ref session) = unverified_wv_session {
                    apply_webview_session_to_result(&mut yt_res, session);
                }
            }

            // Final clean sort & adaptive pairing
            sort_youtube_result_streams(&mut yt_res);

            // Record all discovered stream URLs & verified HLS variants for 403 self-healing
            let all_urls: Vec<String> = yt_res
                .progressive_streams
                .iter()
                .chain(yt_res.adaptive_video_streams.iter())
                .chain(yt_res.adaptive_audio_streams.iter())
                .map(|s| s.url.clone())
                .collect();
            let hls_variants: Vec<MediaStreamFormat> = yt_res
                .progressive_streams
                .iter()
                .filter(|s| s.is_hls)
                .cloned()
                .collect();
            let hls_fallback = hls_variants
                .first()
                .map(|s| (s.url.clone(), s.required_headers.clone()));
            let fallback_wv_vid = active_wv_session
                .map(|s| s.adaptive_video.clone())
                .unwrap_or(sniffed_yt.adaptive_video);
            let fallback_wv_aud = active_wv_session
                .map(|s| s.adaptive_audio.clone())
                .unwrap_or(sniffed_yt.adaptive_audio);
            self.record_youtube_fallback_bundle(
                video_id,
                hls_fallback.as_ref().map(|(u, _)| u.clone()),
                hls_fallback.map(|(_, h)| h).unwrap_or_default(),
                hls_variants,
                fallback_wv_vid,
                fallback_wv_aud,
                effective_pot.map(ToString::to_string),
                &all_urls,
            );

            if yt_res.has_any_streams() {
                yt_res.error = None;
                return yt_res;
            }
            if settings.yt_dlp_enabled && self.tools_dir.join("yt-dlp").is_file() {
                if let Ok(dlp_res) = self.fetch_via_yt_dlp(trimmed, settings).await {
                    return dlp_res;
                }
            }
            yt_res.error = Some("No direct playable streams extracted".into());
            return yt_res;
        }

        // Non-YouTube path: structured browser-sniffed media + native HLS expansion + yt-dlp fallback
        let mut probed = self
            .probe_sniffed_entries(trimmed, sniffed_entries, settings)
            .await;

        if settings.yt_dlp_enabled && self.tools_dir.join("yt-dlp").is_file() {
            if let Ok(dlp_res) = self.fetch_via_yt_dlp(trimmed, settings).await {
                if !dlp_res.title.is_empty() {
                    probed.title = dlp_res.title;
                }
                if dlp_res.thumbnail_url.is_some() {
                    probed.thumbnail_url = dlp_res.thumbnail_url;
                }
                if dlp_res.duration_secs > 0 {
                    probed.duration_secs = dlp_res.duration_secs;
                }
                if dlp_res.author.is_some() {
                    probed.author = dlp_res.author;
                }
                merge_unique_streams(&mut probed.progressive_streams, dlp_res.progressive_streams);
                merge_unique_streams(
                    &mut probed.adaptive_video_streams,
                    dlp_res.adaptive_video_streams,
                );
                merge_unique_streams(
                    &mut probed.adaptive_audio_streams,
                    dlp_res.adaptive_audio_streams,
                );
                probed.extractor = "sniffed_probe+yt_dlp".to_string();
            }
        }

        probed
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_youtube_innertube(
        &self,
        source_url: &str,
        video_id: &str,
        pot: Option<&str>,
        webview_visitor_hint: Option<&str>,
        webview_session: Option<&WebViewYouTubeSession>,
        excluded_clients: &[&str],
        hls_only_for_excluded: bool,
        allow_unverified_fallback: bool,
        allow_stage5_webview_mint: bool,
        cancel_ctx: Option<(u64, &watch::Receiver<bool>)>,
        settings: &AppSettings,
    ) -> Option<MediaFetchResult> {
        let is_cancelled = || -> bool {
            cancel_ctx
                .map(|(epoch, rx)| self.is_youtube_fetch_cancelled(epoch, rx))
                .unwrap_or(false)
        };
        if is_cancelled() {
            info!("InnerTube ladder cancelled before start for {video_id}");
            return None;
        }

        let client = self.network.client_for_url(INNERTUBE_PLAYER_ENDPOINT).ok()?;
        let webview_cookie = webview_session.and_then(|s| s.cookie.as_deref());
        let webview_player_js = webview_session
            .and_then(|s| s.player_js_url.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let effective_sts = self
            .fetch_live_tv_sts(
                webview_session.and_then(|s| s.sts),
                webview_player_js,
            )
            .await;
        let webview_client_ver = webview_session
            .and_then(|s| s.client_version.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let webview_ua = webview_session
            .and_then(|s| s.user_agent.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let has_pot = pot.map(|p| !p.trim().is_empty()).unwrap_or(false);
        let has_cookie = webview_cookie
            .map(|c| !c.trim().is_empty())
            .unwrap_or(false);
        let mut lazy_web_visitor: Option<Option<String>> = None;

        // Tier 1: Strictly FullRangeVerified (head + 75% tail) or first+last segment-verified HLS
        let mut verified_progressive: Vec<MediaStreamFormat> = Vec::new();
        let mut verified_adaptive_video: Vec<MediaStreamFormat> = Vec::new();
        let mut verified_adaptive_audio: Vec<MediaStreamFormat> = Vec::new();
        let mut verified_sources: Vec<String> = Vec::new();

        // Tier 2: HeadOnlyCapped60s (kept ONLY as last-resort UI listing if ZERO clients pass FullRange)
        let mut capped60s_progressive: Vec<MediaStreamFormat> = Vec::new();
        let mut capped60s_adaptive_video: Vec<MediaStreamFormat> = Vec::new();
        let mut capped60s_adaptive_audio: Vec<MediaStreamFormat> = Vec::new();
        let mut capped60s_sources: Vec<String> = Vec::new();

        // Tier 3: Unverified fallback
        let mut unverified_progressive: Vec<MediaStreamFormat> = Vec::new();
        let mut unverified_adaptive_video: Vec<MediaStreamFormat> = Vec::new();
        let mut unverified_adaptive_audio: Vec<MediaStreamFormat> = Vec::new();
        let mut unverified_source_name: Option<String> = None;

        let mut best_title: Option<String> = None;
        let mut best_author: Option<String> = None;
        let mut best_duration_secs: u64 = 0;
        let mut best_thumbnail_url: Option<String> = None;

        for profile in INNERTUBE_PROFILES {
            if is_cancelled() {
                info!(
                    "InnerTube ladder cancelled mid-extraction before {} for {}",
                    profile.profile_id, video_id
                );
                return None;
            }

            // Stage 1 (MWEB): only run at top of ladder when live WebView poToken or Cookie is available
            if profile.profile_id == "MWEB" && !has_pot && !has_cookie {
                continue;
            }

            let is_excluded = excluded_clients.iter().any(|c| {
                c.eq_ignore_ascii_case(profile.name) || c.eq_ignore_ascii_case(profile.profile_id)
            });
            let hls_only_mode = is_excluded
                && hls_only_for_excluded
                && matches!(profile.profile_id, "IOS" | "WEB_SAFARI");
            if is_excluded && !hls_only_mode {
                info!(
                    "InnerTube ladder skipping excluded failing client '{}' for {}",
                    profile.profile_id, video_id
                );
                continue;
            }

            // ONLY stop ladder early when we ALREADY have Tier 1 FullRangeVerified streams or
            // first+last segment-verified HLS! NEVER stop early on HeadOnlyCapped60s!
            let have_full_range_hls = verified_progressive.iter().any(|s| s.is_hls);
            let have_full_range_direct =
                !verified_adaptive_video.is_empty() && !verified_adaptive_audio.is_empty();
            if have_full_range_hls || have_full_range_direct {
                break;
            }

            let effective_version: &str = if profile.allow_webview_client_version {
                webview_client_ver.unwrap_or(profile.version)
            } else {
                profile.version
            };
            let effective_ua: &str = if profile.allow_webview_user_agent {
                webview_ua.unwrap_or(profile.user_agent)
            } else {
                profile.user_agent
            };
            let web_visitor_for_profile: Option<&str> = if profile.is_mobile {
                None
            } else {
                if lazy_web_visitor.is_none() {
                    lazy_web_visitor = Some(
                        self.fetch_base_visitor_data(webview_visitor_hint, false)
                            .await,
                    );
                }
                lazy_web_visitor.as_ref().and_then(|v| v.as_deref())
            };

            let is_vr_profile = profile.profile_id.starts_with("ANDROID_VR");
            let max_rolls = if is_vr_profile {
                ANDROID_VR_MAX_SPC_ROLLS
            } else {
                1
            };

            for roll_idx in 0..max_rolls {
                if is_cancelled() {
                    info!(
                        "InnerTube ladder cancelled during {} roll {} for {}",
                        profile.profile_id, roll_idx, video_id
                    );
                    return None;
                }

                let force_fresh_roll = roll_idx > 0;
                let Some((root, used_cookie, used_ua, used_pot)) = self
                    .post_innertube_player_with_retries(
                        &client,
                        profile,
                        video_id,
                        effective_version,
                        effective_ua,
                        web_visitor_for_profile,
                        effective_sts,
                        pot,
                        webview_cookie,
                        force_fresh_roll,
                    )
                    .await
                else {
                    break;
                };
                let effective_profile_pot = if used_pot || profile.profile_id == "MWEB" {
                    pot
                } else {
                    None
                };

                if best_title.is_none() {
                    best_title = root
                        .pointer("/videoDetails/title")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                }
                if best_author.is_none() {
                    best_author = root
                        .pointer("/videoDetails/author")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                }
                let dur = root
                    .pointer("/videoDetails/lengthSeconds")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                if dur > best_duration_secs {
                    best_duration_secs = dur;
                }
                if best_thumbnail_url.is_none() {
                    best_thumbnail_url = root
                        .pointer("/videoDetails/thumbnail/thumbnails")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.last())
                        .and_then(|t| t.get("url"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                }

                let stream_headers = build_innertube_stream_headers(
                    profile,
                    &used_ua,
                    if used_cookie { webview_cookie } else { None },
                );

                let mut hls_progressive = Vec::new();
                let mut hls_audio = Vec::new();
                let mut non_hls_progressive = Vec::new();
                let mut adaptive_video = Vec::new();
                let mut adaptive_audio = Vec::new();
                let mut discovered_hls_manifest: Option<String> = None;

                // 1. ALWAYS parse streamingData.hlsManifestUrl FIRST (Stage 3: IOS & WEB_SAFARI)
                if let Some(hls_manifest_url) = root
                    .pointer("/streamingData/hlsManifestUrl")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                {
                    discovered_hls_manifest = Some(hls_manifest_url.to_string());
                    let clean_hls_headers =
                        sanitize_youtube_stream_headers(hls_manifest_url, &stream_headers);
                    let hls_outcome = self
                        .probe_as_hls(hls_manifest_url, &clean_hls_headers, settings)
                        .await;
                    if !hls_outcome.streams.is_empty() || !hls_outcome.audio_streams.is_empty() {
                        info!(
                            "InnerTube {} expanded {} HLS video variant(s) + {} HLS audio track(s) for {}",
                            profile.profile_id,
                            hls_outcome.streams.len(),
                            hls_outcome.audio_streams.len(),
                            video_id
                        );
                        for mut stream in hls_outcome.streams {
                            if stream.content_length_bytes == 0
                                && stream.bitrate_bps > 0
                                && best_duration_secs > 0
                            {
                                let est = (stream.bitrate_bps / 8).saturating_mul(best_duration_secs);
                                stream.content_length_bytes = est;
                                stream.size_mb = bytes_to_mb(est);
                            }
                            stream.protocol = DownloadProtocol::Hls;
                            stream.is_hls = true;
                            stream.is_progressive = true;
                            stream.has_video = true;
                            stream.has_audio = true;
                            stream.needs_ffmpeg_mux = false;
                            stream.required_headers =
                                sanitize_youtube_stream_headers(&stream.url, &clean_hls_headers);
                            hls_progressive.push(stream);
                        }
                        for mut aud in hls_outcome.audio_streams {
                            if aud.content_length_bytes == 0
                                && aud.bitrate_bps > 0
                                && best_duration_secs > 0
                            {
                                let est = (aud.bitrate_bps / 8).saturating_mul(best_duration_secs);
                                aud.content_length_bytes = est;
                                aud.size_mb = bytes_to_mb(est);
                            }
                            aud.protocol = DownloadProtocol::Hls;
                            aud.is_hls = true;
                            aud.is_progressive = false;
                            aud.has_video = false;
                            aud.has_audio = true;
                            aud.needs_ffmpeg_mux = false;
                            aud.required_headers =
                                sanitize_youtube_stream_headers(&aud.url, &clean_hls_headers);
                            hls_audio.push(aud);
                        }
                    }
                }

                if !hls_only_mode {
                    let mut raw_items: Vec<(&Value, bool)> = Vec::new();
                    if let Some(formats) = root
                        .pointer("/streamingData/formats")
                        .and_then(Value::as_array)
                    {
                        for item in formats {
                            raw_items.push((item, true));
                        }
                    }
                    if let Some(adaptive) = root
                        .pointer("/streamingData/adaptiveFormats")
                        .and_then(Value::as_array)
                    {
                        for item in adaptive {
                            raw_items.push((item, false));
                        }
                    }

                    let parsed_streams = self
                        .decipher_innertube_formats_batch(
                            &raw_items,
                            webview_player_js,
                            &stream_headers,
                            effective_profile_pot,
                        )
                        .await;
                    for stream in parsed_streams {
                        if stream.is_progressive {
                            non_hls_progressive.push(stream);
                        } else if stream.has_video {
                            adaptive_video.push(stream);
                        } else if stream.has_audio {
                            adaptive_audio.push(stream);
                        }
                    }
                }

                if hls_progressive.is_empty()
                    && hls_audio.is_empty()
                    && non_hls_progressive.is_empty()
                    && adaptive_video.is_empty()
                    && adaptive_audio.is_empty()
                {
                    if is_vr_profile && roll_idx + 1 < max_rolls {
                        self.client_visitor_data.remove(profile.profile_id);
                        continue;
                    }
                    break;
                }

                // Sort streams BEFORE dual-point verification
                adaptive_audio.sort_by(|a, b| b.bitrate_bps.cmp(&a.bitrate_bps));
                adaptive_video.sort_by(|a, b| {
                    b.height
                        .unwrap_or(0)
                        .cmp(&a.height.unwrap_or(0))
                        .then_with(|| b.fps.unwrap_or(0).cmp(&a.fps.unwrap_or(0)))
                        .then_with(|| b.bitrate_bps.cmp(&a.bitrate_bps))
                });
                hls_progressive.sort_by(|a, b| {
                    b.height
                        .unwrap_or(0)
                        .cmp(&a.height.unwrap_or(0))
                        .then_with(|| b.fps.unwrap_or(0).cmp(&a.fps.unwrap_or(0)))
                        .then_with(|| b.bitrate_bps.cmp(&a.bitrate_bps))
                });
                non_hls_progressive.sort_by(|a, b| {
                    b.height
                        .unwrap_or(0)
                        .cmp(&a.height.unwrap_or(0))
                        .then_with(|| b.bitrate_bps.cmp(&a.bitrate_bps))
                });

                let has_spc_url = adaptive_video
                    .iter()
                    .chain(adaptive_audio.iter())
                    .chain(non_hls_progressive.iter())
                    .any(|s| s.url.contains("&spc=") || s.url.contains("?spc="));

                // Dual-Point Full-Range Verification:
                // - HLS: verifies BOTH first AND last media segment return HTTP 200/206 >= 1 byte.
                // - Direct: verifies head (0-4095) AND 75% tail (clen > 128 KiB) on a low-bitrate
                //   canary (avoiding burning high-res URLs while still detecting 60s GVS 403 caps!).
                let hls_vid_check = async {
                    if let Some(top) = hls_progressive.first() {
                        verify_hls_variant_playable(
                            &self.network,
                            &top.url,
                            &top.required_headers,
                            settings,
                        )
                        .await
                    } else {
                        false
                    }
                };
                let hls_aud_check = async {
                    if let Some(top) = hls_audio.first() {
                        verify_hls_variant_playable(
                            &self.network,
                            &top.url,
                            &top.required_headers,
                            settings,
                        )
                        .await
                    } else {
                        false
                    }
                };
                let direct_canary = adaptive_video
                    .last()
                    .or_else(|| adaptive_audio.last())
                    .or_else(|| non_hls_progressive.last());
                let direct_check = async {
                    if let Some(sample) = direct_canary {
                        self.verify_youtube_stream_full_range(
                            &sample.url,
                            &sample.required_headers,
                            sample.content_length_bytes,
                            settings,
                        )
                        .await
                    } else {
                        (VerifyTier::Rejected, 0, None)
                    }
                };

                let (hls_vid_ok, hls_aud_ok, (direct_tier, head_code, tail_code)) =
                    tokio::join!(hls_vid_check, hls_aud_check, direct_check);

                let effective_tier = if hls_vid_ok || direct_tier == VerifyTier::FullRangeVerified {
                    VerifyTier::FullRangeVerified
                } else {
                    direct_tier
                };
                info!(
                    "InnerTube {} roll {}/{} verify (vid={}, head={}, tail75={:?}, spc={}, hls_ok={}, tier={})",
                    profile.profile_id,
                    roll_idx + 1,
                    max_rolls,
                    video_id,
                    head_code,
                    tail_code,
                    has_spc_url,
                    hls_vid_ok,
                    effective_tier.as_str()
                );

                if hls_vid_ok {
                    if let Some(ref hls_url) = discovered_hls_manifest {
                        self.record_youtube_fallback_bundle(
                            video_id,
                            Some(hls_url.clone()),
                            sanitize_youtube_stream_headers(hls_url, &stream_headers),
                            hls_progressive.clone(),
                            Vec::new(),
                            Vec::new(),
                            pot.map(ToString::to_string),
                            &[],
                        );
                    }
                    merge_youtube_streams_dedup(&mut verified_progressive, hls_progressive, true);
                    if hls_aud_ok {
                        merge_youtube_streams_dedup(&mut verified_adaptive_audio, hls_audio, true);
                    }
                    if !verified_sources
                        .iter()
                        .any(|s| s == &profile.profile_id.to_ascii_lowercase())
                    {
                        verified_sources.push(profile.profile_id.to_ascii_lowercase());
                    }
                }

                match direct_tier {
                    VerifyTier::FullRangeVerified => {
                        if !verified_sources
                            .iter()
                            .any(|s| s == &profile.profile_id.to_ascii_lowercase())
                        {
                            verified_sources.push(profile.profile_id.to_ascii_lowercase());
                        }
                        merge_youtube_streams_dedup(
                            &mut verified_progressive,
                            non_hls_progressive,
                            true,
                        );
                        merge_youtube_streams_dedup(
                            &mut verified_adaptive_video,
                            adaptive_video,
                            true,
                        );
                        merge_youtube_streams_dedup(
                            &mut verified_adaptive_audio,
                            adaptive_audio,
                            true,
                        );
                        break;
                    }
                    VerifyTier::HeadOnlyCapped60s => {
                        // NEVER stop ladder early on HeadOnlyCapped60s!
                        if !capped60s_sources
                            .iter()
                            .any(|s| s == &profile.profile_id.to_ascii_lowercase())
                        {
                            capped60s_sources.push(profile.profile_id.to_ascii_lowercase());
                        }
                        merge_youtube_streams_dedup(
                            &mut capped60s_progressive,
                            non_hls_progressive,
                            false,
                        );
                        merge_youtube_streams_dedup(
                            &mut capped60s_adaptive_video,
                            adaptive_video,
                            false,
                        );
                        merge_youtube_streams_dedup(
                            &mut capped60s_adaptive_audio,
                            adaptive_audio,
                            false,
                        );
                        if is_vr_profile && roll_idx + 1 < max_rolls {
                            warn!(
                                "InnerTube {} roll {}/{} hit &spc=/60s cap (head={}, tail75={:?}, spc={}) for {}; invalidating visitorData & rolling fresh zero-cookie session",
                                profile.profile_id,
                                roll_idx + 1,
                                max_rolls,
                                head_code,
                                tail_code,
                                has_spc_url,
                                video_id
                            );
                            self.client_visitor_data.remove(profile.profile_id);
                            continue;
                        }
                        warn!(
                            "InnerTube {} detected 60s GVS cap (head={}, tail75={:?}) for {}; continuing client ladder for FullRangeVerified",
                            profile.profile_id, head_code, tail_code, video_id
                        );
                        break;
                    }
                    VerifyTier::Rejected => {
                        if !hls_vid_ok {
                            if unverified_source_name.is_none() {
                                unverified_source_name =
                                    Some(profile.profile_id.to_ascii_lowercase());
                            }
                            merge_youtube_streams_dedup(
                                &mut unverified_progressive,
                                non_hls_progressive,
                                false,
                            );
                            merge_youtube_streams_dedup(
                                &mut unverified_adaptive_video,
                                adaptive_video,
                                false,
                            );
                            merge_youtube_streams_dedup(
                                &mut unverified_adaptive_audio,
                                adaptive_audio,
                                false,
                            );
                        }
                        if is_vr_profile && has_spc_url && roll_idx + 1 < max_rolls {
                            self.client_visitor_data.remove(profile.profile_id);
                            continue;
                        }
                        break;
                    }
                }
            }
        }

        // Stage 5: On-Demand WebView poToken Mint Fallback
        // If Stages 1-4 yielded ZERO FullRangeVerified streams and no live poToken was present yet,
        // ask Kotlin's headless WebView bridge to mint a Play-Integrity-backed session (12s timeout),
        // then re-run Stage 1 (MWEB) ONCE with the freshly minted poToken + visitorData + sts.
        let have_any_verified = !verified_progressive.is_empty()
            || !verified_adaptive_video.is_empty()
            || !verified_adaptive_audio.is_empty();
        if !have_any_verified && allow_stage5_webview_mint && !has_pot && !is_cancelled() {
            info!(
                "InnerTube Stages 1-4 produced no FullRangeVerified streams for {} (has_pot=false); requesting Stage 5 on-demand WebView poToken mint",
                video_id
            );
            let vid_owned = video_id.to_string();
            let minted = tokio::time::timeout(
                Duration::from_secs(12),
                tokio::task::spawn_blocking(move || {
                    crate::request_youtube_webview_session_from_native(&vid_owned)
                }),
            )
            .await;

            if matches!(minted, Ok(Ok(true))) && !is_cancelled() {
                if let Some(fresh_session) = self.lookup_webview_session(Some(video_id), None) {
                    let fresh_pot = fresh_session
                        .pot
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let Some(mweb_profile) = INNERTUBE_PROFILES
                        .iter()
                        .find(|p| p.profile_id == "MWEB")
                    {
                        if fresh_pot.is_some() || fresh_session.cookie.is_some() {
                            let s5_ver = fresh_session
                                .client_version
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(mweb_profile.version);
                            let s5_ua = fresh_session
                                .user_agent
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(mweb_profile.user_agent);
                            let s5_pjs = fresh_session
                                .player_js_url
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .or(webview_player_js);
                            let s5_sts = self
                                .fetch_live_tv_sts(fresh_session.sts, s5_pjs)
                                .await;
                            let s5_vd = fresh_session.visitor_data.as_deref();
                            let s5_cookie = fresh_session.cookie.as_deref();

                            info!(
                                "Stage 5 WebView mint succeeded for {} (has_pot={}, has_vd={}, sts={}); running MWEB pass",
                                video_id,
                                fresh_pot.is_some(),
                                s5_vd.is_some(),
                                s5_sts
                            );

                            if let Some((root, used_cookie, used_ua, _used_pot)) = self
                                .post_innertube_player_with_retries(
                                    &client,
                                    mweb_profile,
                                    video_id,
                                    s5_ver,
                                    s5_ua,
                                    s5_vd,
                                    s5_sts,
                                    fresh_pot,
                                    s5_cookie,
                                    false,
                                )
                                .await
                            {
                                let stream_headers = build_innertube_stream_headers(
                                    mweb_profile,
                                    &used_ua,
                                    if used_cookie { s5_cookie } else { None },
                                );
                                let mut raw_items: Vec<(&Value, bool)> = Vec::new();
                                if let Some(formats) = root
                                    .pointer("/streamingData/formats")
                                    .and_then(Value::as_array)
                                {
                                    for item in formats {
                                        raw_items.push((item, true));
                                    }
                                }
                                if let Some(adaptive) = root
                                    .pointer("/streamingData/adaptiveFormats")
                                    .and_then(Value::as_array)
                                {
                                    for item in adaptive {
                                        raw_items.push((item, false));
                                    }
                                }
                                let parsed = self
                                    .decipher_innertube_formats_batch(
                                        &raw_items,
                                        s5_pjs,
                                        &stream_headers,
                                        fresh_pot,
                                    )
                                    .await;
                                let mut s5_prog = Vec::new();
                                let mut s5_vid = Vec::new();
                                let mut s5_aud = Vec::new();
                                for s in parsed {
                                    if s.is_progressive {
                                        s5_prog.push(s);
                                    } else if s.has_video {
                                        s5_vid.push(s);
                                    } else if s.has_audio {
                                        s5_aud.push(s);
                                    }
                                }
                                let canary = s5_vid
                                    .last()
                                    .or_else(|| s5_aud.last())
                                    .or_else(|| s5_prog.last());
                                if let Some(sample) = canary {
                                    let (tier, h, t) = self
                                        .verify_youtube_stream_full_range(
                                            &sample.url,
                                            &sample.required_headers,
                                            sample.content_length_bytes,
                                            settings,
                                        )
                                        .await;
                                    info!(
                                        "Stage 5 MWEB verify (vid={}, head={}, tail75={:?}, tier={})",
                                        video_id,
                                        h,
                                        t,
                                        tier.as_str()
                                    );
                                    if tier == VerifyTier::FullRangeVerified {
                                        verified_sources.push("mweb_stage5".to_string());
                                        merge_youtube_streams_dedup(
                                            &mut verified_progressive,
                                            s5_prog,
                                            true,
                                        );
                                        merge_youtube_streams_dedup(
                                            &mut verified_adaptive_video,
                                            s5_vid,
                                            true,
                                        );
                                        merge_youtube_streams_dedup(
                                            &mut verified_adaptive_audio,
                                            s5_aud,
                                            true,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if is_cancelled() {
            info!("InnerTube ladder cancelled before finalizing result for {video_id}");
            return None;
        }

        let (mut progressive, mut adaptive_video, mut adaptive_audio, extractor) =
            if !verified_progressive.is_empty()
                || !verified_adaptive_video.is_empty()
                || !verified_adaptive_audio.is_empty()
            {
                (
                    verified_progressive,
                    verified_adaptive_video,
                    verified_adaptive_audio,
                    format!("innertube:{}", verified_sources.join("+")),
                )
            } else if allow_unverified_fallback
                && (!capped60s_progressive.is_empty()
                    || !capped60s_adaptive_video.is_empty()
                    || !capped60s_adaptive_audio.is_empty())
            {
                warn!(
                    "No FullRangeVerified InnerTube client succeeded for {}; falling back to HeadOnlyCapped60s listing ({})",
                    video_id,
                    capped60s_sources.join("+")
                );
                for s in capped60s_progressive
                    .iter_mut()
                    .chain(capped60s_adaptive_video.iter_mut())
                    .chain(capped60s_adaptive_audio.iter_mut())
                {
                    s.is_capped_fallback = true;
                }
                (
                    capped60s_progressive,
                    capped60s_adaptive_video,
                    capped60s_adaptive_audio,
                    format!("innertube:{}_capped60s", capped60s_sources.join("+")),
                )
            } else if allow_unverified_fallback
                && (!unverified_progressive.is_empty()
                    || !unverified_adaptive_video.is_empty()
                    || !unverified_adaptive_audio.is_empty())
            {
                (
                    unverified_progressive,
                    unverified_adaptive_video,
                    unverified_adaptive_audio,
                    format!(
                        "innertube:{}_unverified",
                        unverified_source_name.as_deref().unwrap_or("fallback")
                    ),
                )
            } else {
                return None;
            };

        // Fill missing contentLength via clen/bitrate fallback
        self.fill_missing_sizes(&mut progressive, best_duration_secs, settings)
            .await;
        self.fill_missing_sizes(&mut adaptive_video, best_duration_secs, settings)
            .await;
        self.fill_missing_sizes(&mut adaptive_audio, best_duration_secs, settings)
            .await;

        let mut res = MediaFetchResult {
            source_url: source_url.to_string(),
            extractor,
            video_id: Some(video_id.to_string()),
            title: best_title.unwrap_or_else(|| format!("YouTube Video ({video_id})")),
            author: best_author,
            thumbnail_url: best_thumbnail_url
                .or_else(|| Some(format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"))),
            duration_secs: best_duration_secs,
            progressive_streams: progressive,
            adaptive_video_streams: adaptive_video,
            adaptive_audio_streams: adaptive_audio,
            error: None,
        };
        sort_youtube_result_streams(&mut res);
        Some(res)
    }

    async fn fill_missing_sizes(
        &self,
        streams: &mut [MediaStreamFormat],
        duration_secs: u64,
        settings: &AppSettings,
    ) {
        for stream in streams.iter_mut() {
            if stream.content_length_bytes == 0 && is_googlevideo_url(&stream.url) {
                if let Some(clen) = extract_query_param_u64(&stream.url, "clen").filter(|&c| c > 0) {
                    stream.content_length_bytes = clen;
                    stream.size_mb = bytes_to_mb(clen);
                }
            }
        }

        let indices_to_probe: Vec<usize> = streams
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                !s.is_hls
                    && !is_googlevideo_url(&s.url)
                    && s.content_length_bytes == 0
                    && !s.url.is_empty()
            })
            .take(8)
            .map(|(i, _)| i)
            .collect();

        if !indices_to_probe.is_empty() {
            let futs = indices_to_probe.iter().map(|&idx| {
                let url = streams[idx].url.clone();
                let req_headers = streams[idx].required_headers.clone();
                let settings_clone = settings.clone();
                async move {
                    let size = self
                        .probe_content_length(&url, &req_headers, &settings_clone)
                        .await;
                    (idx, size)
                }
            });

            for (idx, probed_len) in join_all(futs).await {
                if let Some(bytes) = probed_len {
                    streams[idx].content_length_bytes = bytes;
                    streams[idx].size_mb = bytes_to_mb(bytes);
                }
            }
        }

        // Bitrate fallback when server does not expose Content-Length
        for stream in streams.iter_mut() {
            if stream.content_length_bytes == 0 && stream.bitrate_bps > 0 && duration_secs > 0 {
                let est = (stream.bitrate_bps / 8).saturating_mul(duration_secs);
                stream.content_length_bytes = est;
                stream.size_mb = bytes_to_mb(est);
            }
        }
    }

    async fn probe_content_length(
        &self,
        url: &str,
        extra_headers: &HashMap<String, String>,
        settings: &AppSettings,
    ) -> Option<u64> {
        let client = self.network.client_for_url(url).ok()?;
        if is_googlevideo_url(url) {
            // Check `clen=` query param first (instant, zero network round-trip)
            if let Some(clen) = extract_query_param_u64(url, "clen") {
                if clen > 0 {
                    return Some(clen);
                }
            }
            // NEVER send HEAD or HTTP Range header to googlevideo.com: use native `&range=0-65535`
            // query parameter with sanitized headers (`Accept-Encoding: identity`).
            let clean_hdrs = sanitize_youtube_stream_headers(url, extra_headers);
            let probe_url = set_gvs_range_query(url, 0, 65_535);
            let mut headers = HeaderMap::new();
            for (k, v) in &clean_hdrs {
                if let (Ok(name), Ok(val)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(v),
                ) {
                    headers.insert(name, val);
                }
            }
            let resp = tokio::time::timeout(
                Duration::from_secs(8),
                client.get(&probe_url).headers(headers).send(),
            )
            .await
            .ok()?
            .ok()?;
            if !resp.status().is_success() {
                return None;
            }
            if let Some(cr) = resp
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.rsplit('/').next())
                .and_then(|s| s.trim().parse::<u64>().ok())
            {
                return Some(cr);
            }
            return resp
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());
        }

        let headers = self
            .network
            .build_request_headers(url, settings, extra_headers, None);
        let resp = tokio::time::timeout(
            Duration::from_secs(8),
            client.head(url).headers(headers).send(),
        )
        .await
        .ok()?
        .ok()?;
        resp.headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
    }

    async fn probe_sniffed_entries(
        &self,
        page_url: &str,
        sniffed_entries: &[SniffedMediaEntry],
        settings: &AppSettings,
    ) -> MediaFetchResult {
        let mut seen_keys: HashSet<String> = HashSet::new();
        let mut candidates: Vec<SniffedMediaInput> = Vec::new();

        for entry in sniffed_entries {
            let mut input = entry.clone().into_input();
            input.url = input.url.trim().to_string();
            if !(input.url.starts_with("http://") || input.url.starts_with("https://")) {
                continue;
            }
            let mime_hint = input.mime_type.as_deref().unwrap_or("");
            let is_media_hint = is_hls_mime(mime_hint)
                || mime_hint.to_ascii_lowercase().starts_with("video/")
                || mime_hint.to_ascii_lowercase().starts_with("audio/")
                || mime_hint.to_ascii_lowercase().contains("dash+xml");
            if is_media_hint
                || is_candidate_media_url(&input.url)
                || looks_like_stream_endpoint(&input.url)
            {
                let norm_key = canonical_hls_probe_key(&input.url);
                if seen_keys.insert(norm_key) {
                    candidates.push(input);
                }
            }
        }

        if is_candidate_media_url(page_url) || is_hls_url(page_url) {
            let page_key = canonical_hls_probe_key(page_url);
            if seen_keys.insert(page_key) {
                candidates.push(SniffedMediaInput {
                    url: page_url.to_string(),
                    ..SniffedMediaInput::default()
                });
            }
        }

        // Partition into master-like HLS playlists first so any child playlists
        // (e.g. `index_1280x720.m3u8`) already expanded from `master.m3u8` are skipped.
        let mut master_hls_candidates: Vec<SniffedMediaInput> = Vec::new();
        let mut secondary_candidates: Vec<SniffedMediaInput> = Vec::new();

        for input in candidates.into_iter().take(24) {
            let mime_hint = input.mime_type.as_deref().unwrap_or("");
            let obvious_hls = is_hls_url(&input.url) || is_hls_mime(mime_hint);
            if obvious_hls && looks_like_master_hls_playlist(&input.url) {
                master_hls_candidates.push(input);
            } else {
                secondary_candidates.push(input);
            }
        }

        let mut progressive = Vec::new();
        let mut audio = Vec::new();
        let mut max_duration: u64 = 0;
        let mut drm_error: Option<String> = None;
        let mut found_hls = false;
        let mut covered_exact: HashSet<String> = HashSet::new();
        let mut covered_paths: HashSet<String> = HashSet::new();

        if !master_hls_candidates.is_empty() {
            let master_futs = master_hls_candidates.into_iter().map(|input| {
                let page_owned = page_url.to_string();
                let settings_clone = settings.clone();
                async move {
                    let outcome = self
                        .probe_single_sniffed_item(&input, &page_owned, &settings_clone)
                        .await;
                    (input.url, outcome)
                }
            });

            for (master_url, outcome) in join_all(master_futs).await {
                if let Some(err) = outcome.drm_error {
                    drm_error = Some(err);
                }
                if outcome.duration_secs > max_duration {
                    max_duration = outcome.duration_secs;
                }
                if outcome.was_hls {
                    found_hls = true;
                    covered_exact.insert(canonical_hls_probe_key(&master_url));
                    covered_paths.insert(canonical_url_path_key(&master_url));
                }
                for fmt in outcome.streams {
                    if fmt.is_hls {
                        covered_exact.insert(canonical_hls_probe_key(&fmt.url));
                        covered_paths.insert(canonical_url_path_key(&fmt.url));
                    }
                    if fmt.has_video {
                        progressive.push(fmt);
                    } else {
                        audio.push(fmt);
                    }
                }
                for aud in outcome.audio_streams {
                    if aud.is_hls {
                        covered_exact.insert(canonical_hls_probe_key(&aud.url));
                        covered_paths.insert(canonical_url_path_key(&aud.url));
                    }
                    audio.push(aud);
                }
            }
        }

        let filtered_secondary: Vec<SniffedMediaInput> = secondary_candidates
            .into_iter()
            .filter(|input| {
                let exact_k = canonical_hls_probe_key(&input.url);
                let path_k = canonical_url_path_key(&input.url);
                let mime_hint = input.mime_type.as_deref().unwrap_or("");
                let is_hls = is_hls_url(&input.url) || is_hls_mime(mime_hint);
                if covered_exact.contains(&exact_k) || (is_hls && covered_paths.contains(&path_k)) {
                    info!(
                        "Skipping redundant child HLS playlist already covered by master: {}",
                        input.url
                    );
                    false
                } else {
                    true
                }
            })
            .collect();

        if !filtered_secondary.is_empty() {
            let probe_futs = filtered_secondary.into_iter().map(|input| {
                let page_owned = page_url.to_string();
                let settings_clone = settings.clone();
                async move {
                    self.probe_single_sniffed_item(&input, &page_owned, &settings_clone)
                        .await
                }
            });

            for outcome in join_all(probe_futs).await {
                if let Some(err) = outcome.drm_error {
                    drm_error = Some(err);
                }
                if outcome.duration_secs > max_duration {
                    max_duration = outcome.duration_secs;
                }
                if outcome.was_hls {
                    found_hls = true;
                }
                for fmt in outcome.streams {
                    if fmt.has_video {
                        progressive.push(fmt);
                    } else {
                        audio.push(fmt);
                    }
                }
                audio.extend(outcome.audio_streams);
            }
        }

        // Deduplicate & sort highest quality first
        let mut unique_prog = Vec::new();
        merge_unique_streams(&mut unique_prog, progressive);
        unique_prog.sort_by(|a, b| {
            b.height
                .unwrap_or(0)
                .cmp(&a.height.unwrap_or(0))
                .then_with(|| b.bitrate_bps.cmp(&a.bitrate_bps))
                .then_with(|| b.content_length_bytes.cmp(&a.content_length_bytes))
        });

        let mut unique_audio = Vec::new();
        merge_unique_streams(&mut unique_audio, audio);
        unique_audio.sort_by(|a, b| b.bitrate_bps.cmp(&a.bitrate_bps));

        let fallback_title = Url::parse(page_url)
            .ok()
            .and_then(|u| {
                u.path_segments()
                    .and_then(|mut s| s.rfind(|seg| !seg.is_empty()))
                    .map(|s| s.to_string())
                    .or_else(|| u.host_str().map(ToString::to_string))
            })
            .unwrap_or_else(|| "Media Download".to_string());

        let extractor = if found_hls {
            "hls_native_probe".to_string()
        } else {
            "sniffed_probe".to_string()
        };

        let error = if unique_prog.is_empty() && unique_audio.is_empty() {
            drm_error
        } else {
            None
        };

        MediaFetchResult {
            source_url: page_url.to_string(),
            extractor,
            video_id: None,
            title: fallback_title,
            author: None,
            thumbnail_url: None,
            duration_secs: max_duration,
            progressive_streams: unique_prog,
            adaptive_video_streams: Vec::new(),
            adaptive_audio_streams: unique_audio,
            error,
        }
    }

    async fn probe_single_sniffed_item(
        &self,
        input: &SniffedMediaInput,
        page_url: &str,
        settings: &AppSettings,
    ) -> SingleProbeOutcome {
        let req_headers = build_sniffed_headers(input, page_url);
        let mime_hint = input.mime_type.as_deref().unwrap_or("");
        let is_obvious_hls = is_hls_url(&input.url) || is_hls_mime(mime_hint);

        if is_obvious_hls {
            return self
                .probe_as_hls(&input.url, &req_headers, settings)
                .await;
        }

        let Ok(client) = self.network.client_for_url(&input.url) else {
            return SingleProbeOutcome::empty();
        };
        let headers = self
            .network
            .build_request_headers(&input.url, settings, &req_headers, None);

        let (mut mime, content_len) = match tokio::time::timeout(
            Duration::from_secs(10),
            client.head(&input.url).headers(headers).send(),
        )
        .await
        {
            Ok(Ok(resp)) if resp.status().is_success() => {
                let m = resp
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let len = resp
                    .headers()
                    .get(CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .unwrap_or(0);
                (m, len)
            }
            _ => (
                if !mime_hint.is_empty() {
                    mime_hint.to_ascii_lowercase()
                } else {
                    infer_mime_from_extension(&input.url).to_string()
                },
                0,
            ),
        };

        // Detect extensionless HLS playlists via Content-Type header or small #EXTM3U body peek
        if is_hls_mime(&mime) {
            return self
                .probe_as_hls(&input.url, &req_headers, settings)
                .await;
        }
        if (mime.is_empty()
            || mime == "application/octet-stream"
            || mime.starts_with("text/plain"))
            && (content_len == 0 || content_len <= 512 * 1024)
        {
            if let Some(peek_text) = self
                .peek_small_text_prefix(&input.url, &req_headers, settings)
                .await
            {
                if looks_like_m3u8_body(&peek_text) {
                    return self
                        .probe_as_hls(&input.url, &req_headers, settings)
                        .await;
                }
            }
        }

        if mime.is_empty() {
            mime = infer_mime_from_extension(&input.url).to_string();
        }
        if mime.starts_with("text/html")
            || mime.contains("javascript")
            || mime.contains("application/json")
            || mime.starts_with("image/")
        {
            return SingleProbeOutcome::empty();
        }
        if content_len == 0
            && !is_candidate_media_url(&input.url)
            && !mime.starts_with("video/")
            && !mime.starts_with("audio/")
        {
            return SingleProbeOutcome::empty();
        }

        let container = infer_container(&mime, &input.url);
        let is_audio_only = mime.starts_with("audio/")
            || matches!(container.as_str(), "m4a" | "mp3" | "opus" | "ogg" | "aac");
        let quality_label = match container.as_str() {
            "m3u8" => "HLS Stream".to_string(),
            "mpd" => "DASH Stream".to_string(),
            _ if is_audio_only => format!("Audio ({})", container.to_uppercase()),
            _ => format!("Video ({})", container.to_uppercase()),
        };

        SingleProbeOutcome {
            streams: vec![MediaStreamFormat {
                itag: None,
                url: input.url.clone(),
                audio_url: None,
                paired_audio_url: None,
                paired_audio_mime: None,
                paired_audio_bytes: 0,
                mime_type: mime,
                container,
                quality_label,
                width: None,
                height: None,
                fps: None,
                bitrate_bps: 0,
                content_length_bytes: content_len,
                size_mb: bytes_to_mb(content_len),
                is_progressive: true,
                has_video: !is_audio_only,
                has_audio: true,
                needs_ffmpeg_mux: false,
                is_hls: false,
                protocol: DownloadProtocol::Http,
                codec: None,
                is_capped_fallback: false,
                required_headers: req_headers,
            }],
            audio_streams: Vec::new(),
            duration_secs: 0,
            was_hls: false,
            drm_error: None,
        }
    }

    async fn peek_small_text_prefix(
        &self,
        url: &str,
        req_headers: &HashMap<String, String>,
        settings: &AppSettings,
    ) -> Option<String> {
        let client = self.network.client_for_url(url).ok()?;
        let headers = self
            .network
            .build_request_headers(url, settings, req_headers, Some("bytes=0-1023"));
        let resp = tokio::time::timeout(
            Duration::from_secs(8),
            client.get(url).headers(headers).send(),
        )
        .await
        .ok()?
        .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let bytes = resp.bytes().await.ok()?;
        let slice = &bytes[..bytes.len().min(1024)];
        Some(String::from_utf8_lossy(slice).into_owned())
    }

    /// Race-free deduplicated HLS playlist probe: concurrent calls targeting the same canonical
    /// playlist URL coalesce onto a single in-flight network request via `DashMap` + level-triggered
    /// `watch::channel` so `master.m3u8` is NEVER probed twice simultaneously.
    async fn probe_as_hls(
        &self,
        url: &str,
        req_headers: &HashMap<String, String>,
        settings: &AppSettings,
    ) -> SingleProbeOutcome {
        let cache_key = canonical_hls_probe_key(url);

        // 1. Fast cache check
        if let Some(entry) = self.hls_probe_cache.get(&cache_key) {
            if entry.cached_at.elapsed() < MEDIA_CACHE_TTL {
                let mut cached = entry.outcome.clone();
                if !req_headers.is_empty() {
                    for s in cached.streams.iter_mut().chain(cached.audio_streams.iter_mut()) {
                        s.required_headers = req_headers.clone();
                    }
                }
                info!("Native Rust HLS probe cache hit for {url}");
                return cached;
            }
        }
        self.hls_probe_cache.remove(&cache_key);

        // 2. Atomic in-flight leader election (zero lost-wakeup races)
        let mut follower_rx: Option<watch::Receiver<Option<SingleProbeOutcome>>> = None;
        let mut leader_tx: Option<watch::Sender<Option<SingleProbeOutcome>>> = None;
        match self.hls_inflight.entry(cache_key.clone()) {
            Entry::Occupied(occ) => {
                follower_rx = Some(occ.get().clone());
            }
            Entry::Vacant(vac) => {
                let (tx, rx) = watch::channel(None);
                vac.insert(rx);
                leader_tx = Some(tx);
            }
        }

        if let Some(mut rx) = follower_rx {
            info!("Coalescing concurrent in-flight HLS probe for {url}");
            if rx.wait_for(|opt| opt.is_some()).await.is_ok() {
                if let Some(mut outcome) = rx.borrow().clone() {
                    if !req_headers.is_empty() {
                        for s in outcome.streams.iter_mut().chain(outcome.audio_streams.iter_mut()) {
                            s.required_headers = req_headers.clone();
                        }
                    }
                    return outcome;
                }
            }
            // Fallback to cache if leader finished just before channel closed
            if let Some(entry) = self.hls_probe_cache.get(&cache_key) {
                if entry.cached_at.elapsed() < MEDIA_CACHE_TTL {
                    let mut cached = entry.outcome.clone();
                    if !req_headers.is_empty() {
                        for s in cached.streams.iter_mut().chain(cached.audio_streams.iter_mut()) {
                            s.required_headers = req_headers.clone();
                        }
                    }
                    return cached;
                }
            }
            return SingleProbeOutcome::empty();
        }

        let guard = leader_tx.map(|tx| InflightGuard {
            inflight: &self.hls_inflight,
            key: cache_key.clone(),
            tx,
            final_value: Some(Some(SingleProbeOutcome::empty())),
        });

        let outcome = match probe_hls_playlist(&self.network, url, req_headers, settings).await {
            Ok(probe) => {
                info!(
                    "Native Rust HLS probe expanded {} video variant(s) + {} audio rendition(s) for {} (duration={:.1}s, fmp4={})",
                    probe.variants.len(),
                    probe.audio_renditions.len(),
                    url,
                    probe.total_duration_secs,
                    probe.is_fmp4
                );
                let dur_secs = probe.total_duration_secs.round().max(0.0) as u64;
                let streams = probe
                    .variants
                    .into_iter()
                    .map(|v| {
                        let container = if v.is_fmp4 {
                            "mp4".to_string()
                        } else {
                            "ts".to_string()
                        };
                        MediaStreamFormat {
                            itag: None,
                            url: v.url,
                            audio_url: v.audio_url.clone(),
                            paired_audio_url: v.audio_url,
                            paired_audio_mime: None,
                            paired_audio_bytes: 0,
                            mime_type: "application/vnd.apple.mpegurl".to_string(),
                            container,
                            quality_label: v.label,
                            width: v.width,
                            height: v.height,
                            fps: v.fps,
                            bitrate_bps: v.bandwidth_bps,
                            content_length_bytes: v.estimated_bytes,
                            size_mb: bytes_to_mb(v.estimated_bytes),
                            is_progressive: true,
                            has_video: true,
                            has_audio: true,
                            needs_ffmpeg_mux: false,
                            is_hls: true,
                            protocol: DownloadProtocol::Hls,
                            codec: v.codecs,
                            is_capped_fallback: false,
                            required_headers: req_headers.clone(),
                        }
                    })
                    .collect();

                let mut seen_audio_urls: HashSet<String> = HashSet::new();
                let audio_streams: Vec<MediaStreamFormat> = probe
                    .audio_renditions
                    .into_iter()
                    .filter(|a| !a.uri.trim().is_empty() && seen_audio_urls.insert(a.uri.clone()))
                    .map(|a| {
                        let bitrate_bps = infer_hls_audio_bitrate(&a.group_id, &a.name, &a.uri);
                        let est_bytes = if dur_secs > 0 && bitrate_bps > 0 {
                            (bitrate_bps / 8).saturating_mul(dur_secs)
                        } else {
                            0
                        };
                        let lang_part = a
                            .language
                            .as_deref()
                            .filter(|l| !l.trim().is_empty())
                            .map(|l| format!(" · {l}"))
                            .unwrap_or_default();
                        let label = if !a.name.trim().is_empty() {
                            format!(
                                "Audio {} ({} kbps M4A HLS{})",
                                a.name.trim(),
                                bitrate_bps / 1000,
                                lang_part
                            )
                        } else {
                            format!("Audio ({} kbps M4A HLS{})", bitrate_bps / 1000, lang_part)
                        };
                        MediaStreamFormat {
                            itag: None,
                            url: a.uri,
                            audio_url: None,
                            paired_audio_url: None,
                            paired_audio_mime: None,
                            paired_audio_bytes: 0,
                            mime_type: "audio/mp4".to_string(),
                            container: "m4a".to_string(),
                            quality_label: label,
                            width: None,
                            height: None,
                            fps: None,
                            bitrate_bps,
                            content_length_bytes: est_bytes,
                            size_mb: bytes_to_mb(est_bytes),
                            is_progressive: false,
                            has_video: false,
                            has_audio: true,
                            needs_ffmpeg_mux: false,
                            is_hls: true,
                            protocol: DownloadProtocol::Hls,
                            codec: Some("mp4a.40.2".to_string()),
                            is_capped_fallback: false,
                            required_headers: req_headers.clone(),
                        }
                    })
                    .collect();

                SingleProbeOutcome {
                    streams,
                    audio_streams,
                    duration_secs: dur_secs,
                    was_hls: true,
                    drm_error: None,
                }
            }
            Err(HlsError::DrmUnsupported) => SingleProbeOutcome {
                streams: Vec::new(),
                audio_streams: Vec::new(),
                duration_secs: 0,
                was_hls: true,
                drm_error: Some(HlsError::DrmUnsupported.to_string()),
            },
            Err(err) => {
                warn!("Native Rust HLS probe failed for {url}: {err}");
                SingleProbeOutcome::empty()
            }
        };

        if !outcome.streams.is_empty()
            || !outcome.audio_streams.is_empty()
            || outcome.drm_error.is_some()
        {
            if self.hls_probe_cache.len() >= MAX_MEDIA_CACHE_ENTRIES * 4 {
                let expired: Vec<String> = self
                    .hls_probe_cache
                    .iter()
                    .filter(|e| e.value().cached_at.elapsed() >= MEDIA_CACHE_TTL)
                    .map(|e| e.key().clone())
                    .collect();
                for k in expired {
                    self.hls_probe_cache.remove(&k);
                }
            }
            self.hls_probe_cache.insert(
                cache_key,
                CachedHlsEntry {
                    outcome: outcome.clone(),
                    cached_at: Instant::now(),
                },
            );
        }

        if let Some(g) = guard {
            g.finish(Some(outcome.clone()));
        }

        outcome
    }

    async fn fetch_via_yt_dlp(
        &self,
        page_url: &str,
        settings: &AppSettings,
    ) -> Result<MediaFetchResult, ProtocolError> {
        let bin = self.tools_dir.join("yt-dlp");
        let args = vec![
            "--dump-json".to_string(),
            "--no-warnings".to_string(),
            "--no-playlist".to_string(),
            page_url.to_string(),
        ];

        let (code, raw_output) = run_supervised_tool(&bin, &args, None, settings, 45).await?;
        if code != 0 {
            return Err(ProtocolError::ToolError(format!(
                "yt-dlp exited with code {code}"
            )));
        }

        let cleaned_json: String = raw_output
            .lines()
            .filter_map(|line| {
                let l = line.strip_prefix("[out] ").unwrap_or(line).trim();
                if l.starts_with('{') {
                    Some(l)
                } else {
                    None
                }
            })
            .next()
            .unwrap_or("")
            .to_string();

        let root: Value = serde_json::from_str(&cleaned_json)?;
        let title = root
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Extracted Media")
            .to_string();
        let author = root
            .get("uploader")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let thumbnail_url = root
            .get("thumbnail")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let duration_secs = root
            .get("duration")
            .and_then(Value::as_f64)
            .map(|d| d.max(0.0) as u64)
            .unwrap_or(0);

        let mut progressive = Vec::new();
        let mut adaptive_video = Vec::new();
        let mut adaptive_audio = Vec::new();

        if let Some(formats) = root.get("formats").and_then(Value::as_array) {
            for f in formats {
                let Some(url) = f.get("url").and_then(Value::as_str) else {
                    continue;
                };
                if url.is_empty() {
                    continue;
                }
                let vcodec = f.get("vcodec").and_then(Value::as_str).unwrap_or("none");
                let acodec = f.get("acodec").and_then(Value::as_str).unwrap_or("none");
                let has_video = vcodec != "none";
                let has_audio = acodec != "none";
                if !has_video && !has_audio {
                    continue;
                }
                let ext = f
                    .get("ext")
                    .and_then(Value::as_str)
                    .unwrap_or("mp4")
                    .to_string();
                let height = f.get("height").and_then(Value::as_u64).map(|v| v as u32);
                let width = f.get("width").and_then(Value::as_u64).map(|v| v as u32);
                let fps = f.get("fps").and_then(Value::as_f64).map(|v| v.round() as u32);
                let bitrate_bps = f
                    .get("tbr")
                    .and_then(Value::as_f64)
                    .map(|kbps| (kbps * 1000.0) as u64)
                    .unwrap_or(0);
                let mut content_len = f
                    .get("filesize")
                    .or_else(|| f.get("filesize_approx"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if content_len == 0 && bitrate_bps > 0 && duration_secs > 0 {
                    content_len = (bitrate_bps / 8).saturating_mul(duration_secs);
                }

                let mut req_headers = HashMap::new();
                if let Some(hdr_map) = f.get("http_headers").and_then(Value::as_object) {
                    for (k, v) in hdr_map {
                        if let Some(vs) = v.as_str() {
                            req_headers.insert(k.clone(), vs.to_string());
                        }
                    }
                }
                let req_headers = sanitize_youtube_stream_headers(url, &req_headers);

                let quality_label = f
                    .get("format_note")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| {
                        if let Some(h) = height {
                            format!("{h}p")
                        } else if has_audio {
                            format!("{} kbps", bitrate_bps / 1000)
                        } else {
                            ext.to_uppercase()
                        }
                    });

                let protocol_str = f.get("protocol").and_then(Value::as_str).unwrap_or("");
                let is_hls = protocol_str.contains("m3u8") || is_hls_url(url);
                let resolved_protocol = if is_hls {
                    DownloadProtocol::Hls
                } else if extract_youtube_video_id(page_url).is_some() {
                    DownloadProtocol::YouTube
                } else {
                    DownloadProtocol::Http
                };

                let stream = MediaStreamFormat {
                    itag: f
                        .get("format_id")
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse::<u32>().ok()),
                    url: url.to_string(),
                    audio_url: None,
                    paired_audio_url: None,
                    paired_audio_mime: None,
                    paired_audio_bytes: 0,
                    mime_type: if is_hls {
                        "application/vnd.apple.mpegurl".to_string()
                    } else {
                        infer_mime_from_extension(&format!("file.{ext}")).to_string()
                    },
                    container: ext,
                    quality_label,
                    width,
                    height,
                    fps,
                    bitrate_bps,
                    content_length_bytes: content_len,
                    size_mb: bytes_to_mb(content_len),
                    is_progressive: has_video && has_audio,
                    has_video,
                    has_audio,
                    needs_ffmpeg_mux: has_video && !has_audio,
                    is_hls,
                    protocol: resolved_protocol,
                    codec: Some(if has_video {
                        vcodec.to_string()
                    } else {
                        acodec.to_string()
                    }),
                    is_capped_fallback: false,
                    required_headers: req_headers,
                };

                if stream.is_progressive {
                    progressive.push(stream);
                } else if stream.has_video {
                    adaptive_video.push(stream);
                } else {
                    adaptive_audio.push(stream);
                }
            }
        }

        adaptive_audio.sort_by(|a, b| b.bitrate_bps.cmp(&a.bitrate_bps));
        pair_adaptive_video_with_audio(&mut adaptive_video, &adaptive_audio);

        Ok(MediaFetchResult {
            source_url: page_url.to_string(),
            extractor: "yt_dlp".to_string(),
            video_id: root.get("id").and_then(Value::as_str).map(ToString::to_string),
            title,
            author,
            thumbnail_url,
            duration_secs,
            progressive_streams: progressive,
            adaptive_video_streams: adaptive_video,
            adaptive_audio_streams: adaptive_audio,
            error: None,
        })
    }

    /// Triggers native C++20 `ffmpeg` stream-copy muxing (`-c copy -movflags +faststart`)
    /// after adaptive video + audio segments finish downloading.
    pub async fn mux_video_audio_with_ffmpeg(
        &self,
        video_path: &str,
        audio_path: &str,
        output_path: &str,
        settings: &AppSettings,
    ) -> Result<(), ProtocolError> {
        let ffmpeg_bin = self.tools_dir.join("ffmpeg");
        let args = vec![
            "-y".to_string(),
            "-i".to_string(),
            video_path.to_string(),
            "-i".to_string(),
            audio_path.to_string(),
            "-c".to_string(),
            "copy".to_string(),
            "-movflags".to_string(),
            "+faststart".to_string(),
            output_path.to_string(),
        ];

        let (code, log_out) = run_supervised_tool(&ffmpeg_bin, &args, None, settings, 300).await?;
        if code != 0 {
            return Err(ProtocolError::ToolError(format!(
                "ffmpeg mux exited with code {code}: {}",
                log_out.chars().take(240).collect::<String>()
            )));
        }
        info!("ffmpeg lossless mux completed: {output_path}");
        Ok(())
    }
}

#[derive(Clone)]
struct SingleProbeOutcome {
    streams: Vec<MediaStreamFormat>,
    audio_streams: Vec<MediaStreamFormat>,
    duration_secs: u64,
    was_hls: bool,
    drm_error: Option<String>,
}

impl SingleProbeOutcome {
    fn empty() -> Self {
        Self {
            streams: Vec::new(),
            audio_streams: Vec::new(),
            duration_secs: 0,
            was_hls: false,
            drm_error: None,
        }
    }
}

struct SniffedYouTubeContext {
    video_id: Option<String>,
    title: Option<String>,
    author: Option<String>,
    duration_secs: u64,
    thumbnail_url: Option<String>,
    pot: Option<String>,
    visitor_data: Option<String>,
    sts: Option<u64>,
    client_version: Option<String>,
    cookie: Option<String>,
    user_agent: Option<String>,
    hls_manifest_url: Option<String>,
    player_js_url: Option<String>,
    max_duration_secs: u64,
    progressive: Vec<MediaStreamFormat>,
    adaptive_video: Vec<MediaStreamFormat>,
    adaptive_audio: Vec<MediaStreamFormat>,
}

struct YouTubeItagMeta {
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<u32>,
    has_video: bool,
    has_audio: bool,
    container: &'static str,
    mime_type: &'static str,
    codec: &'static str,
    approx_bitrate_bps: u64,
}

fn lookup_youtube_itag(itag: u32) -> Option<YouTubeItagMeta> {
    let m = match itag {
        // Progressive
        18 => YouTubeItagMeta { width: Some(640), height: Some(360), fps: Some(30), has_video: true, has_audio: true, container: "mp4", mime_type: "video/mp4", codec: "avc1+mp4a", approx_bitrate_bps: 700_000 },
        22 => YouTubeItagMeta { width: Some(1280), height: Some(720), fps: Some(30), has_video: true, has_audio: true, container: "mp4", mime_type: "video/mp4", codec: "avc1+mp4a", approx_bitrate_bps: 2_500_000 },
        // MP4 H.264 adaptive video
        160 => YouTubeItagMeta { width: Some(256), height: Some(144), fps: Some(30), has_video: true, has_audio: false, container: "mp4", mime_type: "video/mp4", codec: "avc1", approx_bitrate_bps: 110_000 },
        133 => YouTubeItagMeta { width: Some(426), height: Some(240), fps: Some(30), has_video: true, has_audio: false, container: "mp4", mime_type: "video/mp4", codec: "avc1", approx_bitrate_bps: 250_000 },
        134 => YouTubeItagMeta { width: Some(640), height: Some(360), fps: Some(30), has_video: true, has_audio: false, container: "mp4", mime_type: "video/mp4", codec: "avc1", approx_bitrate_bps: 600_000 },
        135 => YouTubeItagMeta { width: Some(854), height: Some(480), fps: Some(30), has_video: true, has_audio: false, container: "mp4", mime_type: "video/mp4", codec: "avc1", approx_bitrate_bps: 1_100_000 },
        136 => YouTubeItagMeta { width: Some(1280), height: Some(720), fps: Some(30), has_video: true, has_audio: false, container: "mp4", mime_type: "video/mp4", codec: "avc1", approx_bitrate_bps: 2_300_000 },
        137 => YouTubeItagMeta { width: Some(1920), height: Some(1080), fps: Some(30), has_video: true, has_audio: false, container: "mp4", mime_type: "video/mp4", codec: "avc1", approx_bitrate_bps: 4_300_000 },
        298 => YouTubeItagMeta { width: Some(1280), height: Some(720), fps: Some(60), has_video: true, has_audio: false, container: "mp4", mime_type: "video/mp4", codec: "avc1", approx_bitrate_bps: 3_500_000 },
        299 => YouTubeItagMeta { width: Some(1920), height: Some(1080), fps: Some(60), has_video: true, has_audio: false, container: "mp4", mime_type: "video/mp4", codec: "avc1", approx_bitrate_bps: 6_000_000 },
        // MP4 AV1 adaptive video
        394 => YouTubeItagMeta { width: Some(256), height: Some(144), fps: Some(30), has_video: true, has_audio: false, container: "mp4", mime_type: "video/mp4", codec: "av01", approx_bitrate_bps: 90_000 },
        395 => YouTubeItagMeta { width: Some(426), height: Some(240), fps: Some(30), has_video: true, has_audio: false, container: "mp4", mime_type: "video/mp4", codec: "av01", approx_bitrate_bps: 180_000 },
        396 => YouTubeItagMeta { width: Some(640), height: Some(360), fps: Some(30), has_video: true, has_audio: false, container: "mp4", mime_type: "video/mp4", codec: "av01", approx_bitrate_bps: 400_000 },
        397 => YouTubeItagMeta { width: Some(854), height: Some(480), fps: Some(30), has_video: true, has_audio: false, container: "mp4", mime_type: "video/mp4", codec: "av01", approx_bitrate_bps: 800_000 },
        398 => YouTubeItagMeta { width: Some(1280), height: Some(720), fps: Some(60), has_video: true, has_audio: false, container: "mp4", mime_type: "video/mp4", codec: "av01", approx_bitrate_bps: 1_800_000 },
        399 => YouTubeItagMeta { width: Some(1920), height: Some(1080), fps: Some(60), has_video: true, has_audio: false, container: "mp4", mime_type: "video/mp4", codec: "av01", approx_bitrate_bps: 3_500_000 },
        400 => YouTubeItagMeta { width: Some(2560), height: Some(1440), fps: Some(60), has_video: true, has_audio: false, container: "mp4", mime_type: "video/mp4", codec: "av01", approx_bitrate_bps: 8_500_000 },
        401 => YouTubeItagMeta { width: Some(3840), height: Some(2160), fps: Some(60), has_video: true, has_audio: false, container: "mp4", mime_type: "video/mp4", codec: "av01", approx_bitrate_bps: 18_000_000 },
        // WebM VP9 adaptive video
        278 => YouTubeItagMeta { width: Some(256), height: Some(144), fps: Some(30), has_video: true, has_audio: false, container: "webm", mime_type: "video/webm", codec: "vp9", approx_bitrate_bps: 95_000 },
        242 => YouTubeItagMeta { width: Some(426), height: Some(240), fps: Some(30), has_video: true, has_audio: false, container: "webm", mime_type: "video/webm", codec: "vp9", approx_bitrate_bps: 220_000 },
        243 => YouTubeItagMeta { width: Some(640), height: Some(360), fps: Some(30), has_video: true, has_audio: false, container: "webm", mime_type: "video/webm", codec: "vp9", approx_bitrate_bps: 450_000 },
        244 => YouTubeItagMeta { width: Some(854), height: Some(480), fps: Some(30), has_video: true, has_audio: false, container: "webm", mime_type: "video/webm", codec: "vp9", approx_bitrate_bps: 900_000 },
        247 => YouTubeItagMeta { width: Some(1280), height: Some(720), fps: Some(30), has_video: true, has_audio: false, container: "webm", mime_type: "video/webm", codec: "vp9", approx_bitrate_bps: 1_800_000 },
        248 => YouTubeItagMeta { width: Some(1920), height: Some(1080), fps: Some(30), has_video: true, has_audio: false, container: "webm", mime_type: "video/webm", codec: "vp9", approx_bitrate_bps: 3_200_000 },
        271 => YouTubeItagMeta { width: Some(2560), height: Some(1440), fps: Some(30), has_video: true, has_audio: false, container: "webm", mime_type: "video/webm", codec: "vp9", approx_bitrate_bps: 8_000_000 },
        313 => YouTubeItagMeta { width: Some(3840), height: Some(2160), fps: Some(30), has_video: true, has_audio: false, container: "webm", mime_type: "video/webm", codec: "vp9", approx_bitrate_bps: 16_000_000 },
        302 => YouTubeItagMeta { width: Some(1280), height: Some(720), fps: Some(60), has_video: true, has_audio: false, container: "webm", mime_type: "video/webm", codec: "vp9", approx_bitrate_bps: 2_600_000 },
        303 => YouTubeItagMeta { width: Some(1920), height: Some(1080), fps: Some(60), has_video: true, has_audio: false, container: "webm", mime_type: "video/webm", codec: "vp9", approx_bitrate_bps: 4_800_000 },
        308 => YouTubeItagMeta { width: Some(2560), height: Some(1440), fps: Some(60), has_video: true, has_audio: false, container: "webm", mime_type: "video/webm", codec: "vp9", approx_bitrate_bps: 11_000_000 },
        315 => YouTubeItagMeta { width: Some(3840), height: Some(2160), fps: Some(60), has_video: true, has_audio: false, container: "webm", mime_type: "video/webm", codec: "vp9", approx_bitrate_bps: 22_000_000 },
        // Adaptive audio
        139 => YouTubeItagMeta { width: None, height: None, fps: None, has_video: false, has_audio: true, container: "m4a", mime_type: "audio/mp4", codec: "mp4a.40.5", approx_bitrate_bps: 48_000 },
        140 => YouTubeItagMeta { width: None, height: None, fps: None, has_video: false, has_audio: true, container: "m4a", mime_type: "audio/mp4", codec: "mp4a.40.2", approx_bitrate_bps: 128_000 },
        141 => YouTubeItagMeta { width: None, height: None, fps: None, has_video: false, has_audio: true, container: "m4a", mime_type: "audio/mp4", codec: "mp4a.40.2", approx_bitrate_bps: 256_000 },
        249 => YouTubeItagMeta { width: None, height: None, fps: None, has_video: false, has_audio: true, container: "webm", mime_type: "audio/webm", codec: "opus", approx_bitrate_bps: 50_000 },
        250 => YouTubeItagMeta { width: None, height: None, fps: None, has_video: false, has_audio: true, container: "webm", mime_type: "audio/webm", codec: "opus", approx_bitrate_bps: 70_000 },
        251 => YouTubeItagMeta { width: None, height: None, fps: None, has_video: false, has_audio: true, container: "webm", mime_type: "audio/webm", codec: "opus", approx_bitrate_bps: 160_000 },
        _ => return None,
    };
    Some(m)
}

/// Parses WebView-sniffed `googlevideo.com/videoplayback` URLs + full WebView `/youtubei/v1/player`
/// session fields (`video_id`, `title`, `author`, `duration_secs`, `thumbnail_url`, `po_token`/`pot`,
/// `visitor_data`, `sts`, `client_version`, `user_agent`, `cookie`, `hls_manifest_url`, `formats`,
/// `adaptive_formats`), strips transient playback params, and auto-attaches `&pot=` ONLY to
/// `c=WEB`/`c=MWEB` streams missing `pot=`.
fn extract_sniffed_youtube_context(
    sniffed_entries: &[SniffedMediaEntry],
    page_url: &str,
) -> SniffedYouTubeContext {
    let mut video_id: Option<String> = None;
    let mut title: Option<String> = None;
    let mut author: Option<String> = None;
    let mut duration_secs: u64 = 0;
    let mut thumbnail_url: Option<String> = None;
    let mut pot: Option<String> = None;
    let mut visitor_data: Option<String> = None;
    let mut sts: Option<u64> = None;
    let mut client_version: Option<String> = None;
    let mut cookie: Option<String> = None;
    let mut user_agent: Option<String> = None;
    let mut hls_manifest_url: Option<String> = None;
    let mut player_js_url: Option<String> = None;
    let mut max_duration_secs: u64 = 0;

    let mut inputs: Vec<SniffedMediaInput> = Vec::with_capacity(sniffed_entries.len());
    for entry in sniffed_entries {
        let input = entry.clone().into_input();
        if video_id.is_none() {
            video_id = input
                .video_id
                .as_deref()
                .and_then(|v| validate_yt_id(v.trim()));
        }
        if title.is_none() {
            title = input
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
        }
        if author.is_none() {
            author = input
                .author
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
        }
        if let Some(d) = input.duration_secs {
            if d > duration_secs {
                duration_secs = d;
            }
        }
        if thumbnail_url.is_none() {
            thumbnail_url = input
                .thumbnail_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
        }
        if pot.is_none() {
            pot = input
                .pot
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| extract_query_param_str(&input.url, "pot"));
        }
        if visitor_data.is_none() {
            visitor_data = input
                .visitor_data
                .as_deref()
                .and_then(sanitize_visitor_data)
                .or_else(|| {
                    extract_query_param_str(&input.url, "visitor_data")
                        .as_deref()
                        .and_then(sanitize_visitor_data)
                });
        }
        if sts.is_none() {
            sts = sanitize_youtube_sts(input.sts);
        }
        if client_version.is_none() {
            client_version = input
                .client_version
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
        }
        if cookie.is_none() {
            cookie = input
                .cookie
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
        }
        if user_agent.is_none() {
            user_agent = input
                .user_agent
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
        }
        if hls_manifest_url.is_none() {
            hls_manifest_url = input
                .hls_manifest_url
                .as_deref()
                .map(str::trim)
                .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                .map(ToString::to_string)
                .or_else(|| {
                    let u = input.url.trim();
                    if is_hls_url(u) && (is_googlevideo_url(u) || u.contains("youtube.com")) {
                        Some(u.to_string())
                    } else {
                        None
                    }
                });
        }
        if player_js_url.is_none() {
            player_js_url = input
                .player_js_url
                .as_deref()
                .map(str::trim)
                .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                .map(ToString::to_string);
        }
        inputs.push(input);
    }

    let mut by_itag: HashMap<u32, MediaStreamFormat> = HashMap::new();

    // Build shared WebView headers for any structured `formats` / `adaptive_formats` payloads
    let mut base_wv_headers = HashMap::new();
    if let Some(ref ua) = user_agent {
        base_wv_headers.insert("User-Agent".to_string(), ua.clone());
    }
    if let Some(ref c) = cookie {
        base_wv_headers.insert("Cookie".to_string(), c.clone());
    }
    base_wv_headers.insert("Origin".to_string(), "https://www.youtube.com".to_string());
    base_wv_headers.insert("Referer".to_string(), "https://www.youtube.com/".to_string());

    for input in &inputs {
        // Parse structured `/youtubei/v1/player` `formats` and `adaptive_formats` if supplied
        for item in &input.formats {
            if let Some(mut stream) =
                parse_innertube_format(item, true, &base_wv_headers, pot.as_deref())
            {
                if is_mobile_googlevideo_url(&stream.url) {
                    // Never leave web pot= attached to mobile streams
                    stream.required_headers =
                        sanitize_youtube_stream_headers(&stream.url, &stream.required_headers);
                }
                if !stream.quality_label.contains("(WebView)") {
                    stream.quality_label = format!("{} (WebView)", stream.quality_label);
                }
                if let Some(it) = stream.itag {
                    by_itag.entry(it).or_insert(stream);
                }
            }
        }
        for item in &input.adaptive_formats {
            if let Some(mut stream) =
                parse_innertube_format(item, false, &base_wv_headers, pot.as_deref())
            {
                if !stream.quality_label.contains("(WebView)") {
                    stream.quality_label = format!("{} (WebView)", stream.quality_label);
                }
                if let Some(it) = stream.itag {
                    by_itag.entry(it).or_insert(stream);
                }
            }
        }

        let raw_url = input.url.trim();
        if !is_googlevideo_url(raw_url) || !raw_url.contains("videoplayback") {
            continue;
        }
        let Ok(parsed) = Url::parse(raw_url) else {
            continue;
        };

        let itag = extract_query_param_u64(raw_url, "itag").map(|v| v as u32);
        let Some(itag_val) = itag else {
            continue;
        };
        let clen = extract_query_param_u64(raw_url, "clen").unwrap_or(0);
        let dur_secs = extract_query_param_str(raw_url, "dur")
            .and_then(|s| s.parse::<f64>().ok())
            .map(|d| d.max(0.0).round() as u64)
            .unwrap_or(0);
        if dur_secs > max_duration_secs {
            max_duration_secs = dur_secs;
        }

        let is_mobile_stream = is_mobile_googlevideo_url(raw_url);

        // Rebuild full-file playback URL without WebView's transient chunking/UMP params
        let mut clean_url = parsed.clone();
        let mut has_pot_in_url = false;
        let kept_pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .filter_map(|(k, v)| {
                let kl = k.to_ascii_lowercase();
                if matches!(
                    kl.as_str(),
                    "range" | "rn" | "rbuf" | "ump" | "sabr" | "srfvp" | "alr"
                ) {
                    return None;
                }
                if kl == "pot" && !v.trim().is_empty() {
                    has_pot_in_url = true;
                }
                Some((k.into_owned(), v.into_owned()))
            })
            .collect();
        {
            let mut qp = clean_url.query_pairs_mut();
            qp.clear();
            for (k, v) in kept_pairs {
                qp.append_pair(&k, &v);
            }
            // Auto-append `&pot=<po_token>` ONLY to `c=WEB`/`c=MWEB` URLs missing `pot=`
            if !has_pot_in_url && !is_mobile_stream {
                if let Some(ref p) = pot {
                    qp.append_pair("pot", p);
                }
            }
        }
        let final_url = clean_url.to_string();

        let url_mime = extract_query_param_str(raw_url, "mime")
            .or_else(|| input.mime_type.clone())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let meta = lookup_youtube_itag(itag_val);

        let mime_type = if !url_mime.is_empty() {
            url_mime
        } else if let Some(ref m) = meta {
            m.mime_type.to_string()
        } else {
            "video/mp4".to_string()
        };
        let has_video = meta
            .as_ref()
            .map(|m| m.has_video)
            .unwrap_or_else(|| mime_type.starts_with("video/"));
        let has_audio = meta
            .as_ref()
            .map(|m| m.has_audio)
            .unwrap_or_else(|| mime_type.starts_with("audio/"));
        let is_progressive = has_video && has_audio;
        let container = meta
            .as_ref()
            .map(|m| m.container.to_string())
            .unwrap_or_else(|| infer_container(&mime_type, &final_url));
        let width = meta.as_ref().and_then(|m| m.width);
        let height = meta.as_ref().and_then(|m| m.height);
        let fps = meta.as_ref().and_then(|m| m.fps);
        let codec = meta.as_ref().map(|m| m.codec.to_string());
        let bitrate_bps = if clen > 0 && dur_secs > 0 {
            (clen.saturating_mul(8)) / dur_secs.max(1)
        } else {
            meta.as_ref().map(|m| m.approx_bitrate_bps).unwrap_or(0)
        };

        let quality_label = if let Some(h) = height {
            if fps.unwrap_or(30) >= 48 {
                format!("{h}p{} (WebView)", fps.unwrap_or(60))
            } else {
                format!("{h}p (WebView)")
            }
        } else if has_audio {
            format!("{} kbps {} (WebView)", bitrate_bps / 1000, container.to_uppercase())
        } else {
            format!("itag {itag_val} (WebView)")
        };

        let raw_hdrs = build_sniffed_headers(input, page_url);
        let mut req_headers = sanitize_youtube_stream_headers(&final_url, &raw_hdrs);
        if !is_mobile_stream {
            if let Some(ref c) = cookie {
                req_headers
                    .entry("Cookie".to_string())
                    .or_insert_with(|| c.clone());
            }
        }

        let candidate = MediaStreamFormat {
            itag: Some(itag_val),
            url: final_url,
            audio_url: None,
            paired_audio_url: None,
            paired_audio_mime: None,
            paired_audio_bytes: 0,
            mime_type,
            container,
            quality_label,
            width,
            height,
            fps,
            bitrate_bps,
            content_length_bytes: clen,
            size_mb: bytes_to_mb(clen),
            is_progressive,
            has_video,
            has_audio,
            needs_ffmpeg_mux: has_video && !has_audio,
            is_hls: false,
            protocol: DownloadProtocol::YouTube,
            codec,
            is_capped_fallback: false,
            required_headers: req_headers,
        };

        let replace = by_itag
            .get(&itag_val)
            .map(|prev| {
                let cand_has_pot = candidate.url.contains("pot=");
                let prev_has_pot = prev.url.contains("pot=");
                (cand_has_pot, candidate.content_length_bytes)
                    > (prev_has_pot, prev.content_length_bytes)
            })
            .unwrap_or(true);
        if replace {
            by_itag.insert(itag_val, candidate);
        }
    }

    let mut progressive = Vec::new();
    let mut adaptive_video = Vec::new();
    let mut adaptive_audio = Vec::new();
    for stream in by_itag.into_values() {
        if stream.is_progressive {
            progressive.push(stream);
        } else if stream.has_video {
            adaptive_video.push(stream);
        } else if stream.has_audio {
            adaptive_audio.push(stream);
        }
    }

    progressive.sort_by(|a, b| {
        b.height
            .unwrap_or(0)
            .cmp(&a.height.unwrap_or(0))
            .then_with(|| b.bitrate_bps.cmp(&a.bitrate_bps))
    });
    adaptive_video.sort_by(|a, b| {
        b.height
            .unwrap_or(0)
            .cmp(&a.height.unwrap_or(0))
            .then_with(|| b.fps.unwrap_or(0).cmp(&a.fps.unwrap_or(0)))
            .then_with(|| b.bitrate_bps.cmp(&a.bitrate_bps))
    });
    adaptive_audio.sort_by(|a, b| b.bitrate_bps.cmp(&a.bitrate_bps));

    SniffedYouTubeContext {
        video_id,
        title,
        author,
        duration_secs,
        thumbnail_url,
        pot,
        visitor_data,
        sts,
        client_version,
        cookie,
        user_agent,
        hls_manifest_url,
        player_js_url,
        max_duration_secs: max_duration_secs.max(duration_secs),
        progressive,
        adaptive_video,
        adaptive_audio,
    }
}

fn merge_webview_session(
    existing: &mut WebViewYouTubeSession,
    incoming: &WebViewYouTubeSession,
) {
    if incoming.title.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        existing.title = incoming.title.clone();
    }
    if incoming.author.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        existing.author = incoming.author.clone();
    }
    if incoming.duration_secs > existing.duration_secs {
        existing.duration_secs = incoming.duration_secs;
    }
    if incoming.thumbnail_url.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        existing.thumbnail_url = incoming.thumbnail_url.clone();
    }
    if incoming.pot.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        existing.pot = incoming.pot.clone();
    }
    if incoming.cookie.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        existing.cookie = incoming.cookie.clone();
    }
    if incoming.user_agent.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        existing.user_agent = incoming.user_agent.clone();
    }
    if incoming.visitor_data.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        existing.visitor_data = incoming.visitor_data.clone();
    }
    if let Some(valid_sts) = sanitize_youtube_sts(incoming.sts) {
        existing.sts = Some(valid_sts);
    }
    if incoming.client_version.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        existing.client_version = incoming.client_version.clone();
    }
    if incoming.hls_manifest_url.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        existing.hls_manifest_url = incoming.hls_manifest_url.clone();
    }
    if incoming.player_js_url.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        existing.player_js_url = incoming.player_js_url.clone();
    }
    if incoming.max_duration_secs > existing.max_duration_secs {
        existing.max_duration_secs = incoming.max_duration_secs;
    }
    if !incoming.progressive.is_empty() {
        prioritize_sniffed_yt_streams(&mut existing.progressive, incoming.progressive.clone());
    }
    if !incoming.adaptive_video.is_empty() {
        prioritize_sniffed_yt_streams(
            &mut existing.adaptive_video,
            incoming.adaptive_video.clone(),
        );
    }
    if !incoming.adaptive_audio.is_empty() {
        prioritize_sniffed_yt_streams(
            &mut existing.adaptive_audio,
            incoming.adaptive_audio.clone(),
        );
    }
    if let Some(ref pot) = existing.pot {
        for s in existing
            .progressive
            .iter_mut()
            .chain(existing.adaptive_video.iter_mut())
            .chain(existing.adaptive_audio.iter_mut())
        {
            if !is_mobile_googlevideo_url(&s.url) {
                s.url = append_pot_if_missing(&s.url, Some(pot));
            }
        }
    }
    existing.updated_at = incoming.updated_at;
}

/// Applies live WebView-sniffed streams and `pot=` token into a `MediaFetchResult` (used on
/// both fresh InnerTube results and cache hits so stale unauthenticated streams are always
/// upgraded in place). Returns `true` if the result was modified.
fn apply_webview_session_to_result(
    res: &mut MediaFetchResult,
    session: &WebViewYouTubeSession,
) -> bool {
    let mut changed = false;

    if let Some(ref pot) = session.pot {
        for stream in res
            .progressive_streams
            .iter_mut()
            .chain(res.adaptive_video_streams.iter_mut())
            .chain(res.adaptive_audio_streams.iter_mut())
        {
            if is_googlevideo_url(&stream.url)
                && !is_mobile_googlevideo_url(&stream.url)
                && !stream.url.contains("pot=")
            {
                stream.url = append_pot_if_missing(&stream.url, Some(pot));
                changed = true;
            }
            if let Some(ref mut au) = stream.audio_url {
                if is_googlevideo_url(au)
                    && !is_mobile_googlevideo_url(au)
                    && !au.contains("pot=")
                {
                    *au = append_pot_if_missing(au, Some(pot));
                    changed = true;
                }
            }
            if let Some(ref mut pau) = stream.paired_audio_url {
                if is_googlevideo_url(pau)
                    && !is_mobile_googlevideo_url(pau)
                    && !pau.contains("pot=")
                {
                    *pau = append_pot_if_missing(pau, Some(pot));
                    changed = true;
                }
            }
        }
    }

    if !session.progressive.is_empty()
        || !session.adaptive_video.is_empty()
        || !session.adaptive_audio.is_empty()
    {
        prioritize_sniffed_yt_streams(&mut res.progressive_streams, session.progressive.clone());
        prioritize_sniffed_yt_streams(
            &mut res.adaptive_video_streams,
            session.adaptive_video.clone(),
        );
        prioritize_sniffed_yt_streams(
            &mut res.adaptive_audio_streams,
            session.adaptive_audio.clone(),
        );
        pair_adaptive_video_with_audio(
            &mut res.adaptive_video_streams,
            &res.adaptive_audio_streams,
        );
        if !res.extractor.contains("sniffed") {
            res.extractor = format!("{}+webview_sniffed", res.extractor);
        }
        changed = true;
    }

    changed
}

/// Inserts verified WebView-sniffed streams ahead of InnerTube streams of the same `itag`
/// while preserving combined HLS streams and additional resolutions.
fn prioritize_sniffed_yt_streams(
    target: &mut Vec<MediaStreamFormat>,
    sniffed: Vec<MediaStreamFormat>,
) {
    if sniffed.is_empty() {
        return;
    }
    let sniffed_itags: HashSet<u32> = sniffed.iter().filter_map(|s| s.itag).collect();
    target.retain(|existing| {
        if existing.is_hls {
            return true;
        }
        existing
            .itag
            .map(|id| !sniffed_itags.contains(&id))
            .unwrap_or(true)
    });
    let mut merged = sniffed;
    merged.append(target);
    *target = merged;
}

/// Builds a strict `reqwest::header::HeaderMap` from sanitized GVS headers,
/// guaranteeing exact probe-to-worker parity (zero injected `Range:` header).
fn build_sanitized_gvs_headermap(sanitized: &HashMap<String, String>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (k, v) in sanitized {
        let key_lower = k.trim().to_ascii_lowercase();
        let val_trimmed = v.trim();
        if key_lower.is_empty() || val_trimmed.is_empty() || key_lower == "range" {
            continue;
        }
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(key_lower.as_bytes()),
            HeaderValue::from_str(val_trimmed),
        ) {
            headers.insert(name, val);
        }
    }
    headers
}

/// Strips transient GVS playback range/chunking/SABR query params (`range`, `rn`, `rbuf`, `ump`,
/// `sabr`, `srfvp`, `alr`) from a `googlevideo.com/videoplayback` URL.
pub fn strip_gvs_transient_params(url_str: &str) -> String {
    let Ok(mut parsed) = Url::parse(url_str.trim()) else {
        return url_str.to_string();
    };
    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| {
            !matches!(
                k.to_ascii_lowercase().as_str(),
                "range" | "rn" | "rbuf" | "ump" | "sabr" | "srfvp" | "alr"
            )
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut qp = parsed.query_pairs_mut();
        qp.clear();
        for (k, v) in kept {
            qp.append_pair(&k, &v);
        }
    }
    parsed.to_string()
}

/// Sets `&range={start}-{end_inclusive}` directly on a `googlevideo.com` URL query string
/// (stripping any previous `range=` parameter) without sending an HTTP `Range:` header.
pub fn set_gvs_range_query(url_str: &str, start: u64, end_inclusive: u64) -> String {
    let Ok(mut parsed) = Url::parse(url_str.trim()) else {
        let sep = if url_str.contains('?') { '&' } else { '?' };
        return format!("{url_str}{sep}range={start}-{end_inclusive}");
    };
    let existing: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("range"))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut qp = parsed.query_pairs_mut();
        qp.clear();
        for (k, v) in existing {
            qp.append_pair(&k, &v);
        }
        qp.append_pair("range", &format!("{start}-{end_inclusive}"));
    }
    parsed.to_string()
}

/// Sets sequential GVS range query parameters `&range={start}-{end_inclusive}&rn={rn}&rbuf=0`
/// (stripping any previous `range`, `rn`, and `rbuf` parameters) without sending an HTTP `Range:` header.
pub fn set_gvs_range_rn_query(url_str: &str, start: u64, end_inclusive: u64, rn: u32) -> String {
    let Ok(mut parsed) = Url::parse(url_str.trim()) else {
        let sep = if url_str.contains('?') { '&' } else { '?' };
        return format!("{url_str}{sep}range={start}-{end_inclusive}&rn={rn}&rbuf=0");
    };
    let existing: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| {
            !matches!(k.to_ascii_lowercase().as_str(), "range" | "rn" | "rbuf")
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut qp = parsed.query_pairs_mut();
        qp.clear();
        for (k, v) in existing {
            qp.append_pair(&k, &v);
        }
        qp.append_pair("range", &format!("{start}-{end_inclusive}"));
        qp.append_pair("rn", &rn.to_string());
        qp.append_pair("rbuf", "0");
    }
    parsed.to_string()
}

pub fn append_pot_if_missing(url_str: &str, pot: Option<&str>) -> String {
    let Some(token) = pot.map(str::trim).filter(|s| !s.is_empty()) else {
        return url_str.to_string();
    };
    if !is_googlevideo_url(url_str)
        || !url_str.contains("videoplayback")
        || is_mobile_googlevideo_url(url_str)
    {
        return url_str.to_string();
    }
    if let Ok(mut parsed) = Url::parse(url_str) {
        let already = parsed
            .query_pairs()
            .any(|(k, v)| k.eq_ignore_ascii_case("pot") && !v.trim().is_empty());
        if !already {
            parsed.query_pairs_mut().append_pair("pot", token);
            return parsed.to_string();
        }
    }
    url_str.to_string()
}

fn extract_query_param_str(url_str: &str, key: &str) -> Option<String> {
    let parsed = Url::parse(url_str).ok()?;
    for (k, v) in parsed.query_pairs() {
        if k.eq_ignore_ascii_case(key) && !v.trim().is_empty() {
            return Some(v.into_owned());
        }
    }
    None
}

fn extract_query_param_u64(url_str: &str, key: &str) -> Option<u64> {
    extract_query_param_str(url_str, key)?.trim().parse::<u64>().ok()
}

pub fn extract_gvs_itag(url_str: &str) -> Option<u32> {
    extract_query_param_u64(url_str, "itag").map(|v| v as u32)
}

pub fn extract_gvs_clen(url_str: &str) -> Option<u64> {
    extract_query_param_u64(url_str, "clen").filter(|&c| c > 0)
}

fn build_innertube_stream_headers(
    profile: &InnerTubeClientProfile,
    effective_ua: &str,
    cookie_opt: Option<&str>,
) -> HashMap<String, String> {
    let mut stream_headers = HashMap::new();
    stream_headers.insert("User-Agent".to_string(), effective_ua.to_string());
    stream_headers.insert("Accept".to_string(), "*/*".to_string());
    stream_headers.insert("Accept-Encoding".to_string(), "identity".to_string());
    if !profile.is_mobile {
        if profile.profile_id == "MWEB" {
            stream_headers.insert("Origin".to_string(), "https://m.youtube.com".to_string());
            stream_headers.insert("Referer".to_string(), "https://m.youtube.com/".to_string());
        } else if !profile.name.starts_with("TVHTML5") {
            stream_headers.insert("Origin".to_string(), "https://www.youtube.com".to_string());
            stream_headers.insert("Referer".to_string(), "https://www.youtube.com/".to_string());
        }
        if let Some(cookie) = cookie_opt.filter(|c| !c.trim().is_empty()) {
            stream_headers.insert("Cookie".to_string(), cookie.to_string());
        }
    }
    stream_headers
}

fn canonical_googlevideo_lookup_key(url_str: &str) -> String {
    if let Ok(parsed) = Url::parse(url_str.trim()) {
        let mut id_part = String::new();
        let mut itag_part = String::new();
        let mut ei_part = String::new();
        for (k, v) in parsed.query_pairs() {
            match k.as_ref() {
                "id" => id_part = v.into_owned(),
                "itag" => itag_part = v.into_owned(),
                "ei" => ei_part = v.into_owned(),
                _ => {}
            }
        }
        if !id_part.is_empty() {
            return format!("gv:{id_part}:{itag_part}:{ei_part}");
        }
    }
    canonical_hls_probe_key(url_str)
}

fn build_cache_key(
    page_url: &str,
    yt_video_id: Option<&str>,
    sniffed_entries: &[SniffedMediaEntry],
    active_wv_session: Option<&WebViewYouTubeSession>,
) -> String {
    if let Some(vid) = yt_video_id {
        let mut has_pot = active_wv_session
            .and_then(|s| s.pot.as_deref())
            .map(|p| !p.trim().is_empty())
            .unwrap_or(false);
        let mut has_wv_hls = active_wv_session
            .and_then(|s| s.hls_manifest_url.as_deref())
            .is_some();
        let mut sniffed_count: usize = active_wv_session
            .map(|s| s.progressive.len() + s.adaptive_video.len() + s.adaptive_audio.len())
            .unwrap_or(0);

        for entry in sniffed_entries {
            let input = entry.clone().into_input();
            if input.pot.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false)
                || extract_query_param_str(&input.url, "pot").is_some()
            {
                has_pot = true;
            }
            if input.hls_manifest_url.is_some() || is_hls_url(&input.url) {
                has_wv_hls = true;
            }
            if is_googlevideo_url(&input.url)
                || !input.formats.is_empty()
                || !input.adaptive_formats.is_empty()
            {
                sniffed_count += 1 + input.formats.len() + input.adaptive_formats.len();
            }
        }
        return format!("yt:{vid}|pot:{has_pot}|wvhls:{has_wv_hls}|in:{sniffed_count}");
    }
    let mut urls: Vec<&str> = sniffed_entries
        .iter()
        .map(|e| match e {
            SniffedMediaEntry::Structured(s) => s.url.trim(),
            SniffedMediaEntry::RawUrl(u) => u.trim(),
        })
        .filter(|u| !u.is_empty())
        .collect();
    urls.sort_unstable();
    urls.dedup();
    format!("page:{page_url}|n:{}|{}", urls.len(), urls.join("|"))
}

/// Recursively locates a clean short YouTube `visitorData` token (starting with `"Cg"`,
/// `16..=120` bytes, matching `[A-Za-z0-9_\-%=]+`) inside `/sw.js_data` JSON.
fn find_valid_sw_visitor_data(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with("Cg") {
                return sanitize_short_visitor_data(trimmed);
            }
            None
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(found) = find_valid_sw_visitor_data(item) {
                    return Some(found);
                }
            }
            None
        }
        Value::Object(map) => {
            if let Some(v) = map.get("visitorData").and_then(Value::as_str) {
                if let Some(clean) = sanitize_short_visitor_data(v) {
                    return Some(clean);
                }
            }
            for item in map.values() {
                if let Some(found) = find_valid_sw_visitor_data(item) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

/// Selects the best HLS video variant matching `target_height` (exact height preferred, otherwise
/// closest height preferring equal-or-higher, or highest available if `target_height` is `None`).
fn select_best_hls_variant_for_height(
    variants: &[MediaStreamFormat],
    target_height: Option<u32>,
) -> Option<MediaStreamFormat> {
    if variants.is_empty() {
        return None;
    }
    let Some(target) = target_height.filter(|&h| h > 0) else {
        return variants
            .iter()
            .max_by(|a, b| {
                a.height
                    .unwrap_or(0)
                    .cmp(&b.height.unwrap_or(0))
                    .then_with(|| a.fps.unwrap_or(0).cmp(&b.fps.unwrap_or(0)))
                    .then_with(|| a.bitrate_bps.cmp(&b.bitrate_bps))
            })
            .cloned();
    };
    variants
        .iter()
        .min_by_key(|v| {
            let h = v.height.unwrap_or(0);
            let diff = h.abs_diff(target);
            // Prefer exact match, then nearest resolution, breaking ties by higher bitrate
            (diff, std::cmp::Reverse(v.fps.unwrap_or(0)), std::cmp::Reverse(v.bitrate_bps))
        })
        .cloned()
}

fn infer_hls_audio_bitrate(group_id: &str, name: &str, uri: &str) -> u64 {
    let combined = format!("{group_id} {name} {uri}").to_ascii_lowercase();
    if combined.contains("256") || combined.contains("itag/141") || combined.contains("itag=141") {
        256_000
    } else if combined.contains("160") || combined.contains("itag/251") || combined.contains("itag=251") {
        160_000
    } else if combined.contains("48") || combined.contains("itag/139") || combined.contains("itag=139") {
        48_000
    } else {
        128_000
    }
}

/// Ranks video streams so MP4 (`avc1`/`av01`) ALWAYS wins over WebM at the same resolution/fps
/// (ensuring Android `MediaMuxer` produces universal `.mp4` files by default; WebM is retained
/// only when no MP4 stream exists for that resolution).
fn mp4_video_codec_rank(s: &MediaStreamFormat) -> u8 {
    let is_mp4 = s.is_hls
        || s.container.eq_ignore_ascii_case("mp4")
        || s.mime_type.to_ascii_lowercase().contains("video/mp4");
    if !is_mp4 {
        return 0;
    }
    let codec_hint = format!(
        "{} {}",
        s.codec.as_deref().unwrap_or(""),
        s.mime_type
    )
    .to_ascii_lowercase();
    if codec_hint.contains("avc1") || codec_hint.contains("h264") {
        3
    } else if codec_hint.contains("av01") || codec_hint.contains("av1") {
        2
    } else {
        1
    }
}

fn mp4_audio_rank(s: &MediaStreamFormat) -> u8 {
    if s.itag == Some(140) {
        3
    } else if s.container.eq_ignore_ascii_case("m4a")
        || s.mime_type.to_ascii_lowercase().contains("audio/mp4")
    {
        2
    } else if s.is_hls {
        1
    } else {
        0
    }
}

fn audio_container_bucket(s: &MediaStreamFormat) -> &'static str {
    let lower_mime = s.mime_type.to_ascii_lowercase();
    let lower_codec = s.codec.as_deref().unwrap_or("").to_ascii_lowercase();
    if s.is_hls
        || s.container.eq_ignore_ascii_case("m4a")
        || lower_mime.contains("audio/mp4")
        || lower_codec.contains("mp4a")
    {
        "m4a"
    } else if s.container.eq_ignore_ascii_case("webm")
        || s.container.eq_ignore_ascii_case("opus")
        || lower_mime.contains("webm")
        || lower_codec.contains("opus")
    {
        "opus"
    } else {
        "other"
    }
}

fn normalize_audio_quality_label(s: &mut MediaStreamFormat) {
    if !s.has_audio || s.has_video {
        return;
    }
    let bucket = audio_container_bucket(s);
    let kbps = if s.bitrate_bps > 0 {
        (s.bitrate_bps / 1000).max(32)
    } else if bucket == "opus" {
        160
    } else {
        128
    };
    let label = match bucket {
        "m4a" => format!("Audio · M4A ({kbps} kbps)"),
        "opus" => format!("Audio · Opus ({kbps} kbps)"),
        _ => format!("Audio · {} ({kbps} kbps)", s.container.to_uppercase()),
    };
    s.quality_label = label;
}

/// Deduplicates YouTube streams cleanly by `(resolution_height, is_high_fps)` for video (so EVERY
/// distinct resolution from 2160p down to 144p, plus 60fps variants like 1080p60/720p60, is kept
/// while MP4 `avc1`/`av01` strictly wins over WebM within each bucket — falling back to WebM if no
/// MP4 exists) and by container (`m4a` vs `opus`) for audio so clean `Audio · M4A` & `Audio · Opus`
/// options always appear at the bottom.
fn merge_youtube_streams_dedup(
    target: &mut Vec<MediaStreamFormat>,
    incoming: Vec<MediaStreamFormat>,
    incoming_verified: bool,
) {
    let dedup_key = |s: &MediaStreamFormat| -> (u32, u32, bool, String) {
        let is_audio = !s.has_video && s.has_audio;
        let h = s.height.unwrap_or(0);
        let fps_bucket = if s.fps.unwrap_or(30) >= 48 { 60 } else { 30 };
        if is_audio {
            // Keep one best stream per audio container (M4A vs Opus)
            (1, 0, true, audio_container_bucket(s).to_string())
        } else {
            // Group video strictly by (height, is_high_fps) so ALL resolutions 2160p..144p survive
            // while MP4 (avc1/av01) beats WebM within the same (height, fps_bucket).
            (h, fps_bucket, false, String::new())
        }
    };

    let quality_rank = |s: &MediaStreamFormat, verified: bool| -> (u8, u8, u8, u8, u64) {
        let is_audio = !s.has_video && s.has_audio;
        let container_codec_rank = if is_audio {
            if s.itag == Some(140) || s.itag == Some(251) {
                3
            } else {
                mp4_audio_rank(s)
            }
        } else {
            mp4_video_codec_rank(s)
        };
        (
            u8::from(verified),
            u8::from(s.is_hls),
            container_codec_rank,
            u8::from(s.url.contains("pot=")),
            s.bitrate_bps.max(s.content_length_bytes),
        )
    };

    for mut item in incoming {
        if !item.has_video && item.has_audio {
            normalize_audio_quality_label(&mut item);
        }
        let key = dedup_key(&item);
        if let Some(existing) = target
            .iter_mut()
            .find(|e| e.url == item.url || (key.0 > 0 && dedup_key(e) == key))
        {
            let existing_rank = quality_rank(existing, true);
            let incoming_rank = quality_rank(&item, incoming_verified);
            if incoming_rank > existing_rank {
                *existing = item;
            }
        } else {
            target.push(item);
        }
    }
}

fn sort_youtube_result_streams(res: &mut MediaFetchResult) {
    // Re-dedup adaptive video by (height, is_high_fps) so MP4 always beats WebM within each tier
    let mut deduped_video = Vec::with_capacity(res.adaptive_video_streams.len());
    merge_youtube_streams_dedup(
        &mut deduped_video,
        std::mem::take(&mut res.adaptive_video_streams),
        true,
    );
    res.adaptive_video_streams = deduped_video;

    // Re-dedup adaptive audio to clean M4A + Opus entries with normalized labels
    let mut deduped_audio = Vec::with_capacity(res.adaptive_audio_streams.len());
    merge_youtube_streams_dedup(
        &mut deduped_audio,
        std::mem::take(&mut res.adaptive_audio_streams),
        true,
    );
    res.adaptive_audio_streams = deduped_audio;

    res.progressive_streams.sort_by(|a, b| {
        b.height
            .unwrap_or(0)
            .cmp(&a.height.unwrap_or(0))
            .then_with(|| b.fps.unwrap_or(0).cmp(&a.fps.unwrap_or(0)))
            .then_with(|| u8::from(b.is_hls).cmp(&u8::from(a.is_hls)))
            .then_with(|| mp4_video_codec_rank(b).cmp(&mp4_video_codec_rank(a)))
            .then_with(|| b.bitrate_bps.cmp(&a.bitrate_bps))
    });
    res.adaptive_video_streams.sort_by(|a, b| {
        b.height
            .unwrap_or(0)
            .cmp(&a.height.unwrap_or(0))
            .then_with(|| b.fps.unwrap_or(0).cmp(&a.fps.unwrap_or(0)))
            .then_with(|| mp4_video_codec_rank(b).cmp(&mp4_video_codec_rank(a)))
            .then_with(|| b.bitrate_bps.cmp(&a.bitrate_bps))
    });
    res.adaptive_audio_streams.sort_by(|a, b| {
        mp4_audio_rank(b)
            .cmp(&mp4_audio_rank(a))
            .then_with(|| u8::from(b.is_hls).cmp(&u8::from(a.is_hls)))
            .then_with(|| b.bitrate_bps.cmp(&a.bitrate_bps))
    });
    pair_adaptive_video_with_audio(&mut res.adaptive_video_streams, &res.adaptive_audio_streams);
}

fn build_sniffed_headers(
    input: &SniffedMediaInput,
    fallback_page_url: &str,
) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let referer = input
        .referer
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let p = fallback_page_url.trim();
            if p.starts_with("http://") || p.starts_with("https://") {
                Some(p)
            } else {
                None
            }
        });
    if let Some(r) = referer {
        map.insert("Referer".to_string(), r.to_string());
    }

    let origin = input
        .origin
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            referer.and_then(|r| {
                Url::parse(r).ok().and_then(|u| {
                    let host = u.host_str()?;
                    let mut orig = format!("{}://{host}", u.scheme());
                    if let Some(port) = u.port() {
                        orig.push_str(&format!(":{port}"));
                    }
                    Some(orig)
                })
            })
        });
    if let Some(o) = origin {
        map.insert("Origin".to_string(), o);
    }

    if let Some(cookie) = input
        .cookie
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        map.insert("Cookie".to_string(), cookie.to_string());
    }

    if let Some(ua) = input
        .user_agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        map.insert("User-Agent".to_string(), ua.to_string());
    }

    map
}

fn pair_adaptive_video_with_audio(
    adaptive_video: &mut [MediaStreamFormat],
    adaptive_audio: &[MediaStreamFormat],
) {
    if adaptive_audio.is_empty() {
        return;
    }

    let best_sniffed_mp4_audio = adaptive_audio.iter().find(|a| {
        a.quality_label.contains("(WebView)")
            && (a.container == "m4a" || a.mime_type.contains("mp4"))
    });
    let best_sniffed_webm_audio = adaptive_audio.iter().find(|a| {
        a.quality_label.contains("(WebView)")
            && (a.container == "webm" || a.mime_type.contains("webm"))
    });
    let best_sniffed_any = adaptive_audio
        .iter()
        .find(|a| a.quality_label.contains("(WebView)"));

    let best_mp4_audio = adaptive_audio
        .iter()
        .find(|a| a.itag == Some(140))
        .or_else(|| {
            adaptive_audio
                .iter()
                .find(|a| a.container == "m4a" || a.mime_type.contains("mp4"))
        });
    let best_webm_audio = adaptive_audio
        .iter()
        .find(|a| a.itag == Some(251))
        .or_else(|| {
            adaptive_audio
                .iter()
                .find(|a| a.container == "webm" || a.mime_type.contains("webm"))
        });
    let best_overall = best_mp4_audio.or_else(|| adaptive_audio.first());

    for v in adaptive_video.iter_mut() {
        let is_sniffed_vid = v.quality_label.contains("(WebView)");
        let chosen = if v.container == "mp4" || v.mime_type.contains("mp4") {
            if is_sniffed_vid {
                best_sniffed_mp4_audio
                    .or(best_sniffed_any)
                    .or(best_mp4_audio)
                    .or(best_overall)
            } else {
                best_mp4_audio.or(best_overall)
            }
        } else if v.container == "webm" || v.mime_type.contains("webm") {
            if is_sniffed_vid {
                best_sniffed_webm_audio
                    .or(best_sniffed_any)
                    .or(best_webm_audio)
                    .or(best_overall)
            } else {
                best_webm_audio.or(best_overall)
            }
        } else if is_sniffed_vid {
            best_sniffed_any.or(best_overall)
        } else {
            best_overall
        };

        if let Some(audio) = chosen {
            v.audio_url = Some(audio.url.clone());
            v.paired_audio_url = Some(audio.url.clone());
            v.paired_audio_mime = Some(audio.mime_type.clone());
            v.paired_audio_bytes = audio.content_length_bytes;
            v.needs_ffmpeg_mux = true;
        }
    }
}

pub fn extract_youtube_video_id(url_str: &str) -> Option<String> {
    let parsed = Url::parse(url_str).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let is_yt = host == "youtu.be"
        || host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com");
    if !is_yt {
        return None;
    }

    if host == "youtu.be" {
        let seg = parsed.path_segments()?.next()?;
        return validate_yt_id(seg);
    }

    for (k, v) in parsed.query_pairs() {
        if k == "v" {
            if let Some(id) = validate_yt_id(&v) {
                return Some(id);
            }
        }
    }

    let segments: Vec<&str> = parsed.path_segments()?.collect();
    if segments.len() >= 2 && matches!(segments[0], "shorts" | "embed" | "live" | "v") {
        return validate_yt_id(segments[1]);
    }
    None
}

fn validate_yt_id(candidate: &str) -> Option<String> {
    if candidate.len() == 11
        && candidate
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Some(candidate.to_string())
    } else {
        None
    }
}

fn replace_query_param(url_str: &str, key: &str, new_val: &str) -> String {
    let Ok(mut parsed) = Url::parse(url_str.trim()) else {
        return url_str.to_string();
    };
    let mut replaced = false;
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| {
            if k.eq_ignore_ascii_case(key) {
                replaced = true;
                (k.into_owned(), new_val.to_string())
            } else {
                (k.into_owned(), v.into_owned())
            }
        })
        .collect();
    {
        let mut qp = parsed.query_pairs_mut();
        qp.clear();
        for (k, v) in pairs {
            qp.append_pair(&k, &v);
        }
        if !replaced {
            qp.append_pair(key, new_val);
        }
    }
    parsed.to_string()
}

fn parse_innertube_format(
    item: &Value,
    is_progressive: bool,
    stream_headers: &HashMap<String, String>,
    pot: Option<&str>,
) -> Option<MediaStreamFormat> {
    let raw_url = item.get("url").and_then(Value::as_str)?;
    parse_innertube_format_with_url(item, raw_url, is_progressive, stream_headers, pot)
}

fn parse_innertube_format_with_url(
    item: &Value,
    raw_url: &str,
    is_progressive: bool,
    stream_headers: &HashMap<String, String>,
    pot: Option<&str>,
) -> Option<MediaStreamFormat> {
    if raw_url.trim().is_empty() {
        return None;
    }
    let url = append_pot_if_missing(raw_url.trim(), pot);

    let raw_mime = item
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("video/mp4");
    let mime_base = raw_mime
        .split(';')
        .next()
        .unwrap_or("video/mp4")
        .trim()
        .to_ascii_lowercase();
    let codec = raw_mime
        .split("codecs=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .map(ToString::to_string);

    let has_video = mime_base.starts_with("video/");
    let has_audio = is_progressive || mime_base.starts_with("audio/");
    let container = infer_container(&mime_base, &url);
    let itag = item
        .get("itag")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .or_else(|| extract_query_param_u64(&url, "itag").map(|v| v as u32));
    let itag_meta = itag.and_then(lookup_youtube_itag);
    let raw_quality_label = item.get("qualityLabel").and_then(Value::as_str);

    let width = item.get("width").and_then(Value::as_u64).map(|v| v as u32);
    let height = item
        .get("height")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .or_else(|| itag_meta.and_then(|m| m.height))
        .or_else(|| raw_quality_label.and_then(parse_height_from_quality_label));
    let fps = item
        .get("fps")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .or_else(|| {
            raw_quality_label
                .and_then(|q| q.split('p').nth(1))
                .and_then(|rest| {
                    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                    digits.parse::<u32>().ok()
                })
        });
    let bitrate_bps = item
        .get("averageBitrate")
        .or_else(|| item.get("bitrate"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let approx_duration_ms = item
        .get("approxDurationMs")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| item.get("approxDurationMs").and_then(Value::as_u64))
        .unwrap_or(0);

    let mut content_length_bytes = item
        .get("contentLength")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| item.get("contentLength").and_then(Value::as_u64))
        .or_else(|| extract_query_param_u64(&url, "clen"))
        .unwrap_or(0);
    if content_length_bytes == 0 && bitrate_bps > 0 && approx_duration_ms > 0 {
        content_length_bytes = bitrate_bps.saturating_mul(approx_duration_ms) / 8_000;
    }

    let quality_label = if !has_video && has_audio {
        let kbps = if bitrate_bps > 0 {
            (bitrate_bps / 1000).max(32)
        } else if container.eq_ignore_ascii_case("webm") || mime_base.contains("webm") {
            160
        } else {
            128
        };
        if container.eq_ignore_ascii_case("m4a") || mime_base.contains("audio/mp4") {
            format!("Audio · M4A ({kbps} kbps)")
        } else if container.eq_ignore_ascii_case("webm") || mime_base.contains("webm") {
            format!("Audio · Opus ({kbps} kbps)")
        } else {
            format!("Audio · {} ({kbps} kbps)", container.to_uppercase())
        }
    } else if let Some(lbl) = raw_quality_label.map(str::trim).filter(|s| !s.is_empty()) {
        lbl.to_string()
    } else if let Some(h) = height {
        if fps.unwrap_or(30) >= 48 {
            format!("{h}p{}", fps.unwrap_or(60))
        } else {
            format!("{h}p")
        }
    } else {
        container.to_uppercase()
    };

    let clean_headers = sanitize_youtube_stream_headers(&url, stream_headers);

    Some(MediaStreamFormat {
        itag,
        url,
        audio_url: None,
        paired_audio_url: None,
        paired_audio_mime: None,
        paired_audio_bytes: 0,
        mime_type: mime_base,
        container,
        quality_label,
        width,
        height,
        fps,
        bitrate_bps,
        content_length_bytes,
        size_mb: bytes_to_mb(content_length_bytes),
        is_progressive,
        has_video,
        has_audio,
        needs_ffmpeg_mux: has_video && !has_audio,
        is_hls: false,
        protocol: DownloadProtocol::YouTube,
        codec,
        is_capped_fallback: false,
        required_headers: clean_headers,
    })
}

fn parse_height_from_quality_label(label: &str) -> Option<u32> {
    let lower = label.trim().to_ascii_lowercase();
    let digits: String = lower.chars().take_while(|c| c.is_ascii_digit()).collect();
    let val = digits.parse::<u32>().ok()?;
    if (144..=4320).contains(&val) {
        Some(val)
    } else {
        None
    }
}

fn is_candidate_media_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return false;
    }
    let path_part = lower.split('?').next().unwrap_or(&lower);
    [
        ".m3u8", ".m3u", ".mpd", ".mp4", ".webm", ".m4a", ".mp3", ".opus", ".ogg", ".mkv", ".ts",
        ".m4s", ".m4v", ".mov", ".aac",
    ]
    .iter()
    .any(|ext| path_part.ends_with(ext))
        || lower.contains("mime=video")
        || lower.contains("mime=audio")
        || is_hls_url(url)
}

fn looks_like_stream_endpoint(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("playlist")
        || lower.contains("manifest")
        || lower.contains("master")
        || lower.contains("/hls/")
        || lower.contains("m3u8")
        || lower.contains("videoplayback")
        || lower.contains("stream")
}

fn infer_mime_from_extension(url: &str) -> &'static str {
    let lower = url.to_ascii_lowercase();
    let path_part = lower.split('?').next().unwrap_or(&lower);
    if path_part.ends_with(".m3u8") || path_part.ends_with(".m3u") {
        "application/vnd.apple.mpegurl"
    } else if path_part.ends_with(".mpd") {
        "application/dash+xml"
    } else if path_part.ends_with(".webm") {
        "video/webm"
    } else if path_part.ends_with(".mkv") {
        "video/x-matroska"
    } else if path_part.ends_with(".m4a") {
        "audio/mp4"
    } else if path_part.ends_with(".mp3") {
        "audio/mpeg"
    } else if path_part.ends_with(".opus") || path_part.ends_with(".ogg") {
        "audio/ogg"
    } else if path_part.ends_with(".ts") {
        "video/mp2t"
    } else {
        "video/mp4"
    }
}

fn infer_container(mime: &str, url: &str) -> String {
    let lower_url = url.to_ascii_lowercase();
    let path_part = lower_url.split('?').next().unwrap_or(&lower_url);
    if path_part.ends_with(".m3u8") || mime.contains("mpegurl") {
        return "m3u8".to_string();
    }
    if path_part.ends_with(".mpd") || mime.contains("dash+xml") {
        return "mpd".to_string();
    }
    if mime.contains("webm") || path_part.ends_with(".webm") {
        return "webm".to_string();
    }
    if mime.contains("audio/mp4") || path_part.ends_with(".m4a") {
        return "m4a".to_string();
    }
    if mime.contains("mpeg") || path_part.ends_with(".mp3") {
        return "mp3".to_string();
    }
    if mime.contains("ogg") || path_part.ends_with(".opus") {
        return "opus".to_string();
    }
    if mime.contains("mp2t") || path_part.ends_with(".ts") {
        return "ts".to_string();
    }
    "mp4".to_string()
}

fn canonical_hls_probe_key(url_str: &str) -> String {
    let trimmed = url_str.trim();
    if let Ok(parsed) = Url::parse(trimmed) {
        let scheme = parsed.scheme().to_ascii_lowercase();
        let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
        let port_part = parsed
            .port()
            .map(|p| format!(":{p}"))
            .unwrap_or_default();
        let path = parsed.path();
        let mut pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        pairs.sort();
        if pairs.is_empty() {
            format!("{scheme}://{host}{port_part}{path}")
        } else {
            let qs: String = pairs
                .into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&");
            format!("{scheme}://{host}{port_part}{path}?{qs}")
        }
    } else {
        trimmed.split('#').next().unwrap_or(trimmed).to_string()
    }
}

fn canonical_url_path_key(url_str: &str) -> String {
    let trimmed = url_str.trim();
    if let Ok(parsed) = Url::parse(trimmed) {
        let scheme = parsed.scheme().to_ascii_lowercase();
        let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
        let port_part = parsed
            .port()
            .map(|p| format!(":{p}"))
            .unwrap_or_default();
        format!("{scheme}://{host}{port_part}{}", parsed.path())
    } else {
        trimmed
            .split('?')
            .next()
            .unwrap_or(trimmed)
            .split('#')
            .next()
            .unwrap_or(trimmed)
            .to_string()
    }
}

fn looks_like_master_hls_playlist(url_str: &str) -> bool {
    let lower_path = url_str
        .trim()
        .split('?')
        .next()
        .unwrap_or(url_str)
        .to_ascii_lowercase();
    let filename = lower_path.rsplit('/').next().unwrap_or(&lower_path);
    if filename.contains("master")
        || filename.contains("manifest")
        || filename.contains("playlist")
    {
        return true;
    }
    !(filename.starts_with("index_")
        || filename.starts_with("chunklist")
        || filename.starts_with("level_")
        || filename.starts_with("prog_index")
        || filename.starts_with("media_"))
}

fn stream_richness_score(s: &MediaStreamFormat) -> (u8, u32, u64) {
    let has_res = u8::from(s.height.is_some());
    (
        has_res,
        s.height.unwrap_or(0),
        s.bitrate_bps.max(s.content_length_bytes),
    )
}

fn merge_unique_streams(target: &mut Vec<MediaStreamFormat>, incoming: Vec<MediaStreamFormat>) {
    for item in incoming {
        let item_path_key = if item.is_hls {
            Some(canonical_url_path_key(&item.url))
        } else {
            None
        };

        if let Some(existing) = target.iter_mut().find(|existing| {
            existing.url == item.url
                || (existing.is_hls
                    && item_path_key
                        .as_deref()
                        .map(|pk| canonical_url_path_key(&existing.url) == pk)
                        .unwrap_or(false))
        }) {
            if stream_richness_score(&item) > stream_richness_score(existing) {
                *existing = item;
            }
        } else {
            target.push(item);
        }
    }
}

fn bytes_to_mb(bytes: u64) -> f64 {
    ((bytes as f64) / (1024.0 * 1024.0) * 100.0).round() / 100.0
}

fn strip_extension_suffix(filename: &str, ext: &str) -> String {
    let norm = normalize_extension(ext);
    if !norm.is_empty()
        && filename.len() > norm.len()
        && filename.to_ascii_lowercase().ends_with(&norm)
    {
        let cut = filename.len() - norm.len();
        if filename.is_char_boundary(cut) {
            return filename[..cut].to_string();
        }
    }
    filename.to_string()
}

fn parse_content_range_total(header: &str) -> Option<u64> {
    let slash_pos = header.rfind('/')?;
    let total_str = header[slash_pos + 1..].trim();
    if total_str == "*" {
        return None;
    }
    total_str.parse::<u64>().ok().filter(|&n| n > 0)
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses RFC 5987 `filename*=` (highest priority) or standard `filename=` from a
/// `Content-Disposition` header value.
fn parse_content_disposition_filename(header: &str) -> Option<String> {
    let mut rfc5987_name: Option<String> = None;
    let mut plain_name: Option<String> = None;

    for part in header.split(';') {
        let trimmed = part.trim();
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().trim_matches('"').trim_matches('\'').trim();
        if val.is_empty() {
            continue;
        }
        if key == "filename*" {
            // Format: UTF-8''encoded%20name.mp4
            let encoded = val.splitn(3, '\'').nth(2).unwrap_or(val);
            let decoded = percent_decode_utf8(encoded);
            let clean = decoded.trim().to_string();
            if !clean.is_empty() {
                rfc5987_name = Some(clean);
            }
        } else if key == "filename" && plain_name.is_none() {
            let decoded = percent_decode_utf8(val);
            let clean = decoded.trim().to_string();
            if !clean.is_empty() {
                plain_name = Some(clean);
            }
        }
    }

    rfc5987_name.or(plain_name)
}

fn extract_url_path_basename(url_str: &str) -> Option<String> {
    let parsed = Url::parse(url_str).ok()?;
    let last_seg = parsed
        .path_segments()?
        .filter(|s| !s.is_empty())
        .next_back()?;
    let decoded = percent_decode_utf8(last_seg).trim().to_string();
    if decoded.is_empty() || decoded == "/" || decoded == "." || decoded == ".." {
        None
    } else {
        Some(decoded)
    }
}

fn extract_magnet_display_name(magnet_uri: &str) -> Option<String> {
    let parsed = Url::parse(magnet_uri).ok()?;
    for (k, v) in parsed.query_pairs() {
        if k.eq_ignore_ascii_case("dn") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub fn infer_extension_from_mime(mime: &str) -> &'static str {
    let base = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "video/mp4" | "video/x-mp4" => ".mp4",
        "video/webm" => ".webm",
        "video/x-matroska" => ".mkv",
        "video/quicktime" => ".mov",
        "video/mp2t" => ".ts",
        "video/x-msvideo" => ".avi",
        "audio/mp4" | "audio/x-m4a" | "audio/aac" => ".m4a",
        "audio/mpeg" => ".mp3",
        "audio/webm" | "audio/opus" => ".opus",
        "audio/ogg" => ".ogg",
        "audio/flac" => ".flac",
        "audio/wav" | "audio/x-wav" => ".wav",
        "application/vnd.android.package-archive" => ".apk",
        "application/zip" | "application/x-zip-compressed" => ".zip",
        "application/gzip" | "application/x-gzip" => ".gz",
        "application/x-xz" => ".xz",
        "application/x-bzip2" => ".bz2",
        "application/x-7z-compressed" => ".7z",
        "application/vnd.rar" | "application/x-rar-compressed" => ".rar",
        "application/x-tar" => ".tar",
        "application/pdf" => ".pdf",
        "application/json" => ".json",
        "application/xml" | "text/xml" => ".xml",
        "application/x-iso9660-image" => ".iso",
        "application/vnd.apple.mpegurl" | "application/x-mpegurl" => ".m3u8",
        "application/dash+xml" => ".mpd",
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/png" => ".png",
        "image/webp" => ".webp",
        "image/gif" => ".gif",
        "image/svg+xml" => ".svg",
        "text/plain" => ".txt",
        "text/csv" => ".csv",
        "text/html" => ".html",
        _ => "",
    }
}
