use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use futures_util::future::join_all;
use log::{info, warn};
use parking_lot::RwLock;
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, USER_AGENT,
};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::watch;
use url::Url;

use crate::hls_downloader::{
    is_hls_mime, is_hls_url, looks_like_m3u8_body, probe_hls_playlist, HlsError,
};
use crate::models::{AppSettings, DownloadProtocol};
use crate::network::NetworkManager;
use crate::protocols::{run_supervised_tool, ProtocolError};

const INNERTUBE_PLAYER_ENDPOINT: &str =
    "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const INNERTUBE_VISITOR_ENDPOINT: &str =
    "https://www.youtube.com/youtubei/v1/visitor_id?prettyPrint=false";
const MEDIA_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const VISITOR_DATA_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_MEDIA_CACHE_ENTRIES: usize = 64;
const MAX_FALLBACK_ENTRIES: usize = 64;
const VERIFY_PROBE_RANGE_END: u64 = 16_383; // 16 KiB real payload verification

pub const ANDROID_VR_YT_USER_AGENT: &str =
    "com.google.android.apps.youtube.vr.oculus/1.60.19 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip";
pub const IOS_YT_USER_AGENT: &str =
    "com.google.ios.youtube/19.29.1 (iPhone16,2; U; CPU iOS 17_5_1 like Mac OS X;)";
pub const ANDROID_YT_USER_AGENT: &str =
    "com.google.android.youtube/20.10.38 (Linux; U; Android 15; Pixel 9 Pro) gzip";
pub const TV_YT_USER_AGENT: &str = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version";
pub const MWEB_YT_USER_AGENT: &str =
    "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Mobile Safari/537.36";
pub const WEB_YT_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SniffedMediaInput {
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
    #[serde(default)]
    pub pot: Option<String>,
    #[serde(default)]
    pub visitor_data: Option<String>,
}

/// Accepts BOTH legacy `["https://..."]` JSON arrays and structured sniffed objects
/// `[{"url":"...","mime_type":"...","referer":"...","origin":"...","cookie":"...","user_agent":"..."}]`.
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
    sniffed_video: Vec<MediaStreamFormat>,
    sniffed_audio: Vec<MediaStreamFormat>,
    pot: Option<String>,
    cached_at: Instant,
}

/// Live WebView-sniffed YouTube playback session (`pot=`, cookies, UA, and cleaned
/// `googlevideo.com/videoplayback` streams grouped by `itag`) used to merge authenticated
/// streams before cache lookup and self-heal mid-download HTTP 403s in `SegmentEngine`.
#[derive(Debug, Clone)]
pub struct WebViewYouTubeSession {
    pub video_id: Option<String>,
    pub pot: Option<String>,
    pub cookie: Option<String>,
    pub user_agent: Option<String>,
    pub visitor_data: Option<String>,
    pub progressive: Vec<MediaStreamFormat>,
    pub adaptive_video: Vec<MediaStreamFormat>,
    pub adaptive_audio: Vec<MediaStreamFormat>,
    pub max_duration_secs: u64,
    pub updated_at: Instant,
}

impl WebViewYouTubeSession {
    fn has_useful_data(&self) -> bool {
        self.pot.is_some()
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
    name: &'static str,
    version: &'static str,
    client_header_id: &'static str,
    user_agent: &'static str,
    is_mobile: bool,
    include_third_party_embed: bool,
    extra_client_fields: fn() -> Value,
}

/// Verified multi-client InnerTube extraction ladder tuned to eliminate HTTP 403 & `LOGIN_REQUIRED`:
/// 1. `ANDROID_VR` (`1.60.19`, Oculus Quest 3 Android 12L SDK 32 — direct adaptive streams with fresh visitorData)
/// 2. `IOS` (`19.29.1`, iPhone16,2 iOS 17.5.1 — prioritizes `streamingData.hlsManifestUrl` combined HLS before adaptiveFormats)
/// 3. `TVHTML5` (Cobalt TV client with fresh visitorData + cookies when available)
/// 4. `MWEB` (Mobile Web client with fresh visitorData + WebView cookies when available)
/// 5. `TVHTML5_SIMPLY_EMBEDDED_PLAYER` (embedded player fallback)
/// 6. `WEB` (last resort, paired with WebView `pot` / `Cookie` when available)
const INNERTUBE_PROFILES: &[InnerTubeClientProfile] = &[
    InnerTubeClientProfile {
        name: "ANDROID_VR",
        version: "1.60.19",
        client_header_id: "28",
        user_agent: ANDROID_VR_YT_USER_AGENT,
        is_mobile: true,
        include_third_party_embed: false,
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
        name: "IOS",
        version: "19.29.1",
        client_header_id: "5",
        user_agent: IOS_YT_USER_AGENT,
        is_mobile: true,
        include_third_party_embed: false,
        extra_client_fields: || {
            json!({
                "deviceMake": "Apple",
                "deviceModel": "iPhone16,2",
                "osName": "iPhone",
                "osVersion": "17.5.1.21F90",
                "hl": "en",
                "gl": "US"
            })
        },
    },
    InnerTubeClientProfile {
        name: "TVHTML5",
        version: "7.20250312.16.00",
        client_header_id: "7",
        user_agent: TV_YT_USER_AGENT,
        is_mobile: false,
        include_third_party_embed: false,
        extra_client_fields: || {
            json!({
                "hl": "en",
                "gl": "US"
            })
        },
    },
    InnerTubeClientProfile {
        name: "MWEB",
        version: "2.20250312.01.00",
        client_header_id: "2",
        user_agent: MWEB_YT_USER_AGENT,
        is_mobile: false,
        include_third_party_embed: false,
        extra_client_fields: || {
            json!({
                "hl": "en",
                "gl": "US"
            })
        },
    },
    InnerTubeClientProfile {
        name: "TVHTML5_SIMPLY_EMBEDDED_PLAYER",
        version: "2.0",
        client_header_id: "85",
        user_agent: TV_YT_USER_AGENT,
        is_mobile: false,
        include_third_party_embed: true,
        extra_client_fields: || {
            json!({
                "clientScreen": "EMBED",
                "hl": "en",
                "gl": "US"
            })
        },
    },
    InnerTubeClientProfile {
        name: "WEB",
        version: "2.20250312.01.00",
        client_header_id: "1",
        user_agent: WEB_YT_USER_AGENT,
        is_mobile: false,
        include_third_party_embed: false,
        extra_client_fields: || {
            json!({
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
        "IOS" | "IOS_MUSIC" | "ANDROID" | "ANDROID_VR" | "ANDROID_MUSIC" | "ANDROID_TESTSUITE"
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
        "ANDROID" | "ANDROID_MUSIC" | "ANDROID_TESTSUITE" => ANDROID_YT_USER_AGENT,
        "TVHTML5" | "TVHTML5_SIMPLY_EMBEDDED_PLAYER" => TV_YT_USER_AGENT,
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
    hls_probe_cache: DashMap<String, CachedHlsEntry>,
    inflight: DashMap<String, watch::Receiver<bool>>,
    hls_inflight: DashMap<String, watch::Receiver<Option<SingleProbeOutcome>>>,
    visitor_data: RwLock<Option<(String, Instant)>>,
    youtube_fallbacks: DashMap<String, YouTubeFallbackBundle>,
    webview_sessions: DashMap<String, WebViewYouTubeSession>,
    latest_webview_session: RwLock<Option<WebViewYouTubeSession>>,
    stream_to_video_id: DashMap<String, String>,
}

impl MediaFetcher {
    pub fn new(network: Arc<NetworkManager>, tools_dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            network,
            tools_dir: tools_dir.to_path_buf(),
            cache: DashMap::new(),
            hls_probe_cache: DashMap::new(),
            inflight: DashMap::new(),
            hls_inflight: DashMap::new(),
            visitor_data: RwLock::new(None),
            youtube_fallbacks: DashMap::new(),
            webview_sessions: DashMap::new(),
            latest_webview_session: RwLock::new(None),
            stream_to_video_id: DashMap::new(),
        })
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
    /// tokens, cookies, UA, and `googlevideo.com/videoplayback` streams are captured immediately
    /// and never masked by a stale unauthenticated cache entry.
    fn ingest_webview_youtube_session(
        &self,
        yt_video_id: Option<&str>,
        page_url: &str,
        sniffed_entries: &[SniffedMediaEntry],
    ) -> Option<WebViewYouTubeSession> {
        let ctx = extract_sniffed_youtube_context(sniffed_entries, page_url);
        let has_new = ctx.pot.is_some()
            || ctx.cookie.is_some()
            || ctx.visitor_data.is_some()
            || !ctx.progressive.is_empty()
            || !ctx.adaptive_video.is_empty()
            || !ctx.adaptive_audio.is_empty();

        if !has_new {
            return self.lookup_webview_session(yt_video_id, None);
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
            video_id: yt_video_id.map(ToString::to_string),
            pot: ctx.pot.clone(),
            cookie: ctx.cookie.clone(),
            user_agent: ctx.user_agent.clone(),
            visitor_data: ctx.visitor_data.clone(),
            progressive: ctx.progressive.clone(),
            adaptive_video: ctx.adaptive_video.clone(),
            adaptive_audio: ctx.adaptive_audio.clone(),
            max_duration_secs: ctx.max_duration_secs,
            updated_at: now,
        };

        let merged = if let Some(vid) = yt_video_id {
            let mut result_session = incoming.clone();
            self.webview_sessions
                .entry(vid.to_string())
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
            self.record_youtube_fallback_bundle(
                vid,
                None,
                HashMap::new(),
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
                "Updated WebViewYouTubeSession (vid={:?}, pot={}, prog={}, vid_streams={}, aud_streams={})",
                merged.video_id,
                merged.pot.is_some(),
                merged.progressive.len(),
                merged.adaptive_video.len(),
                merged.adaptive_audio.len()
            );
            *self.latest_webview_session.write() = Some(merged.clone());
        }

        Some(merged)
    }

    /// Fast async 16 KiB byte-verify probe using the EXACT same HTTP/2-capable client
    /// (`network.client_for_url`) and exact same sanitized `HeaderMap` used by `SegmentEngine`.
    /// Confirms HTTP 200/206 AND reads at least 1 real payload byte so 403-ing or empty URLs
    /// are rejected BEFORE they are ever returned to the UI or enqueued for download.
    pub async fn verify_stream_16kb(
        &self,
        url: &str,
        extra_headers: &HashMap<String, String>,
        settings: &AppSettings,
    ) -> bool {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return false;
        }
        let Ok(client) = self.network.client_for_url(trimmed) else {
            return false;
        };

        if is_hls_url(trimmed) {
            let clean_hdrs = sanitize_youtube_stream_headers(trimmed, extra_headers);
            let headers = self
                .network
                .build_request_headers(trimmed, settings, &clean_hdrs, None);
            let Ok(Ok(mut resp)) =
                tokio::time::timeout(Duration::from_secs(6), client.get(trimmed).headers(headers).send())
                    .await
            else {
                return false;
            };
            if !resp.status().is_success() {
                return false;
            }
            return matches!(
                tokio::time::timeout(Duration::from_secs(4), resp.chunk()).await,
                Ok(Ok(Some(bytes))) if !bytes.is_empty()
            );
        }

        if is_googlevideo_url(trimmed) {
            let probe_url = set_gvs_range_query(
                &strip_gvs_transient_params(trimmed),
                0,
                VERIFY_PROBE_RANGE_END,
            );
            let clean_hdrs = sanitize_youtube_stream_headers(&probe_url, extra_headers);
            let headers = build_sanitized_gvs_headermap(&clean_hdrs);
            let Ok(Ok(mut resp)) = tokio::time::timeout(
                Duration::from_secs(6),
                client.get(&probe_url).headers(headers).send(),
            )
            .await
            else {
                return false;
            };
            let status = resp.status();
            if status != StatusCode::OK && status != StatusCode::PARTIAL_CONTENT {
                return false;
            }
            return matches!(
                tokio::time::timeout(Duration::from_secs(4), resp.chunk()).await,
                Ok(Ok(Some(bytes))) if !bytes.is_empty()
            );
        }

        let headers = self.network.build_request_headers(
            trimmed,
            settings,
            extra_headers,
            Some("bytes=0-16383"),
        );
        let Ok(Ok(mut resp)) = tokio::time::timeout(
            Duration::from_secs(6),
            client.get(trimmed).headers(headers).send(),
        )
        .await
        else {
            return false;
        };
        let status = resp.status();
        if status != StatusCode::OK && status != StatusCode::PARTIAL_CONTENT {
            return false;
        }
        matches!(
            tokio::time::timeout(Duration::from_secs(4), resp.chunk()).await,
            Ok(Ok(Some(bytes))) if !bytes.is_empty()
        )
    }

    /// Resolves a verified working fallback source when `SegmentEngine` encounters HTTP 403 on a
    /// `googlevideo.com` URL:
    /// 1. Explicitly detects and EXCLUDES the failing `c=` client name (e.g., if `c=IOS` failed,
    ///    never retries `IOS` `adaptiveFormats` — switches directly to `ANDROID_VR` with fresh
    ///    `visitorData`, then `IOS` `hlsManifestUrl`, then `TVHTML5`/`MWEB`, or verified WebView).
    /// 2. Byte-verifies every candidate with a 16 KiB real payload check before returning it.
    pub async fn resolve_youtube_403_fallback(
        &self,
        failed_url: &str,
        known_video_id: Option<&str>,
        settings: &AppSettings,
    ) -> Option<YouTubeFallbackStream> {
        let want_audio_only = is_youtube_audio_stream_url(failed_url);
        let failed_client = detect_googlevideo_client(failed_url);

        info!(
            "Resolving YouTube 403 fallback (failed_client={:?}, audio_only={}, vid={:?})",
            failed_client, want_audio_only, known_video_id
        );

        // 0. Check live WebViewYouTubeSession first (verified with 16 KiB probe)
        if let Some(wv) =
            self.get_webview_fallback_stream(known_video_id, want_audio_only, Some(failed_url))
        {
            if self.verify_stream_16kb(&wv.url, &wv.headers, settings).await {
                return Some(wv);
            }
            warn!("Live WebView fallback candidate failed 16 KiB verify; trying InnerTube ladder");
        }

        let video_id = known_video_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| self.lookup_video_id_for_url(failed_url))?;

        let failed_key = canonical_googlevideo_lookup_key(failed_url);

        // 1. Check cached verified WebView-sniffed streams and cached IOS hlsManifestUrl
        if let Some(entry) = self.youtube_fallbacks.get(&video_id).map(|e| e.value().clone()) {
            if entry.cached_at.elapsed() < MEDIA_CACHE_TTL {
                if want_audio_only {
                    if let Some(aud) = entry
                        .sniffed_audio
                        .iter()
                        .find(|s| canonical_googlevideo_lookup_key(&s.url) != failed_key)
                    {
                        let hdrs = sanitize_youtube_stream_headers(&aud.url, &aud.required_headers);
                        if self.verify_stream_16kb(&aud.url, &hdrs, settings).await {
                            return Some(YouTubeFallbackStream {
                                url: aud.url.clone(),
                                protocol: DownloadProtocol::YouTube,
                                headers: hdrs,
                                is_hls: false,
                                description: format!("WebView-sniffed audio ({})", aud.quality_label),
                            });
                        }
                    }
                } else {
                    if let Some(vid) = entry
                        .sniffed_video
                        .iter()
                        .find(|s| canonical_googlevideo_lookup_key(&s.url) != failed_key)
                    {
                        let hdrs = sanitize_youtube_stream_headers(&vid.url, &vid.required_headers);
                        if self.verify_stream_16kb(&vid.url, &hdrs, settings).await {
                            return Some(YouTubeFallbackStream {
                                url: vid.url.clone(),
                                protocol: DownloadProtocol::YouTube,
                                headers: hdrs,
                                is_hls: false,
                                description: format!("WebView-sniffed video ({})", vid.quality_label),
                            });
                        }
                    }
                    if let Some(ref hls_url) = entry.hls_manifest_url {
                        let hdrs = sanitize_youtube_stream_headers(hls_url, &entry.hls_headers);
                        if self.verify_stream_16kb(hls_url, &hdrs, settings).await {
                            return Some(YouTubeFallbackStream {
                                url: hls_url.clone(),
                                protocol: DownloadProtocol::Hls,
                                headers: hdrs,
                                is_hls: true,
                                description: "Verified YouTube iOS HLS combined manifest".to_string(),
                            });
                        }
                    }
                }
            }
        }

        // 2. Live fresh InnerTube lookup with FRESH visitorData and explicit exclusion of the
        //    failing `c=` client (e.g. excluding `IOS` adaptive -> tries `ANDROID_VR` 1.60.19,
        //    then `IOS` hlsManifestUrl-only, then `TVHTML5` / `MWEB`), each 16 KiB byte-verified!
        let session_opt = self.lookup_webview_session(Some(&video_id), Some(failed_url));
        let cached_pot = session_opt
            .as_ref()
            .and_then(|s| s.pot.clone())
            .or_else(|| {
                self.youtube_fallbacks
                    .get(&video_id)
                    .and_then(|e| e.pot.clone())
            });
        let cached_cookie = session_opt.as_ref().and_then(|s| s.cookie.clone());
        let watch_url = format!("https://www.youtube.com/watch?v={video_id}");
        let visitor = self.fetch_visitor_data(None, true).await;

        let excluded_list: Vec<&str> = failed_client
            .as_deref()
            .map(|c| vec![c])
            .unwrap_or_default();

        let fresh = self
            .fetch_youtube_innertube(
                &watch_url,
                &video_id,
                cached_pot.as_deref(),
                visitor.as_deref(),
                cached_cookie.as_deref(),
                &excluded_list,
                !want_audio_only, // Allow IOS hlsManifestUrl-only for video even when c=IOS adaptive failed
                settings,
            )
            .await?;

        if want_audio_only {
            if let Some(aud) = fresh
                .adaptive_audio_streams
                .iter()
                .find(|s| canonical_googlevideo_lookup_key(&s.url) != failed_key)
                .or_else(|| fresh.adaptive_audio_streams.first())
            {
                return Some(YouTubeFallbackStream {
                    url: aud.url.clone(),
                    protocol: DownloadProtocol::YouTube,
                    headers: sanitize_youtube_stream_headers(&aud.url, &aud.required_headers),
                    is_hls: false,
                    description: format!(
                        "Verified {} audio ({})",
                        fresh.extractor, aud.quality_label
                    ),
                });
            }
            return None;
        }

        // Prefer verified combined HLS variant (zero 403 + zero muxing)
        if let Some(hls_stream) = fresh.progressive_streams.iter().find(|s| s.is_hls) {
            return Some(YouTubeFallbackStream {
                url: hls_stream.url.clone(),
                protocol: DownloadProtocol::Hls,
                headers: sanitize_youtube_stream_headers(
                    &hls_stream.url,
                    &hls_stream.required_headers,
                ),
                is_hls: true,
                description: format!("Verified YouTube HLS ({})", hls_stream.quality_label),
            });
        }

        // Otherwise pick verified adaptive video or progressive stream from alternate client (e.g. ANDROID_VR)
        if let Some(vid) = fresh
            .adaptive_video_streams
            .iter()
            .find(|s| canonical_googlevideo_lookup_key(&s.url) != failed_key)
        {
            return Some(YouTubeFallbackStream {
                url: vid.url.clone(),
                protocol: DownloadProtocol::YouTube,
                headers: sanitize_youtube_stream_headers(&vid.url, &vid.required_headers),
                is_hls: false,
                description: format!("Verified {} video ({})", fresh.extractor, vid.quality_label),
            });
        }

        if let Some(prog) = fresh
            .progressive_streams
            .iter()
            .find(|s| canonical_googlevideo_lookup_key(&s.url) != failed_key)
        {
            return Some(YouTubeFallbackStream {
                url: prog.url.clone(),
                protocol: prog.protocol,
                headers: sanitize_youtube_stream_headers(&prog.url, &prog.required_headers),
                is_hls: prog.is_hls,
                description: format!(
                    "Verified {} progressive ({})",
                    fresh.extractor, prog.quality_label
                ),
            });
        }

        None
    }

    fn record_youtube_fallback_bundle(
        &self,
        video_id: &str,
        hls_manifest_url: Option<String>,
        hls_headers: HashMap<String, String>,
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
                sniffed_video,
                sniffed_audio,
                pot,
                cached_at: Instant::now(),
            });
    }

    async fn fetch_visitor_data(
        &self,
        sniffed_hint: Option<&str>,
        force_refresh: bool,
    ) -> Option<String> {
        if !force_refresh {
            if let Some(hint) = sniffed_hint.map(str::trim).filter(|s| !s.is_empty()) {
                *self.visitor_data.write() = Some((hint.to_string(), Instant::now()));
                return Some(hint.to_string());
            }

            let guard = self.visitor_data.read();
            if let Some((ref vd, ts)) = *guard {
                if ts.elapsed() < VISITOR_DATA_TTL && !vd.is_empty() {
                    return Some(vd.clone());
                }
            }
        }

        let client = self.network.client_for_url(INNERTUBE_VISITOR_ENDPOINT).ok()?;
        let attempts = [
            (
                "ANDROID_VR",
                "1.60.19",
                "28",
                ANDROID_VR_YT_USER_AGENT,
                json!({
                    "context": {
                        "client": {
                            "clientName": "ANDROID_VR",
                            "clientVersion": "1.60.19",
                            "deviceMake": "Oculus",
                            "deviceModel": "Quest 3",
                            "osName": "Android",
                            "osVersion": "12L",
                            "androidSdkVersion": 32,
                            "hl": "en",
                            "gl": "US"
                        }
                    }
                }),
            ),
            (
                "IOS",
                "19.29.1",
                "5",
                IOS_YT_USER_AGENT,
                json!({
                    "context": {
                        "client": {
                            "clientName": "IOS",
                            "clientVersion": "19.29.1",
                            "deviceMake": "Apple",
                            "deviceModel": "iPhone16,2",
                            "osName": "iPhone",
                            "osVersion": "17.5.1.21F90",
                            "hl": "en",
                            "gl": "US"
                        }
                    }
                }),
            ),
        ];

        for (name, ver, cid, ua, body) in attempts {
            let Ok(Ok(resp)) = tokio::time::timeout(
                Duration::from_secs(6),
                client
                    .post(INNERTUBE_VISITOR_ENDPOINT)
                    .header(USER_AGENT, ua)
                    .header("X-YouTube-Client-Name", cid)
                    .header("X-YouTube-Client-Version", ver)
                    .header("Content-Type", "application/json")
                    .json(&body)
                    .send(),
            )
            .await
            else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            if let Ok(root) = resp.json::<Value>().await {
                if let Some(vd) = root
                    .pointer("/responseContext/visitorData")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let vd_owned = vd.to_string();
                    *self.visitor_data.write() = Some((vd_owned.clone(), Instant::now()));
                    info!(
                        "Fetched fresh YouTube visitorData via {} ({} chars)",
                        name,
                        vd_owned.len()
                    );
                    return Some(vd_owned);
                }
            }
        }
        None
    }

    fn get_cached(&self, key: &str) -> Option<MediaFetchResult> {
        if let Some(entry) = self.cache.get(key) {
            if entry.cached_at.elapsed() < MEDIA_CACHE_TTL {
                return Some(entry.result.clone());
            }
        }
        self.cache.remove(key);
        None
    }

    fn put_cached(&self, key: String, result: MediaFetchResult) {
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
        self.cache.insert(
            key,
            CachedMediaEntry {
                result,
                cached_at: Instant::now(),
            },
        );
    }

    pub async fn fetch_media_formats(
        &self,
        page_url: &str,
        sniffed_entries: &[SniffedMediaEntry],
        settings: &AppSettings,
    ) -> MediaFetchResult {
        let trimmed = page_url.trim();
        let yt_video_id = extract_youtube_video_id(trimmed);

        // ALWAYS ingest live WebView pot= / cookies / googlevideo streams BEFORE checking cache
        // so we never serve a stale unauthenticated cache entry when WebView already captured auth.
        let active_wv_session =
            self.ingest_webview_youtube_session(yt_video_id.as_deref(), trimmed, sniffed_entries);

        let cache_key = build_cache_key(trimmed, yt_video_id.as_deref(), sniffed_entries);

        // 1. Fast path: 10-minute in-memory cache hit (always enriched with latest WebView session)
        if let Some(mut cached) = self.get_cached(&cache_key) {
            if let Some(ref session) = active_wv_session {
                if yt_video_id.is_some() && apply_webview_session_to_result(&mut cached, session) {
                    self.put_cached(cache_key.clone(), cached.clone());
                }
            }
            info!("MediaFetcher cache hit for {cache_key}");
            return cached;
        }

        // 2. Race-free in-flight coalescing via level-triggered watch::channel
        loop {
            if let Some(mut existing_rx) = self.inflight.get(&cache_key).map(|e| e.value().clone())
            {
                info!("MediaFetcher coalescing duplicate in-flight request for {cache_key}");
                let _ = existing_rx.wait_for(|done| *done).await;
                if let Some(mut cached) = self.get_cached(&cache_key) {
                    if let Some(ref session) = active_wv_session {
                        if yt_video_id.is_some()
                            && apply_webview_session_to_result(&mut cached, session)
                        {
                            self.put_cached(cache_key.clone(), cached.clone());
                        }
                    }
                    return cached;
                }
                continue;
            }

            let (tx, rx) = watch::channel(false);
            let mut acquired = false;
            self.inflight.entry(cache_key.clone()).or_insert_with(|| {
                acquired = true;
                rx
            });

            if acquired {
                let guard = InflightGuard {
                    inflight: &self.inflight,
                    key: cache_key.clone(),
                    tx,
                    final_value: Some(true),
                };
                let result = self
                    .fetch_media_formats_uncached(
                        trimmed,
                        yt_video_id.as_deref(),
                        sniffed_entries,
                        active_wv_session.as_ref(),
                        settings,
                    )
                    .await;
                self.put_cached(cache_key, result.clone());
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
        settings: &AppSettings,
    ) -> MediaFetchResult {
        if let Some(video_id) = yt_video_id {
            let sniffed_yt = extract_sniffed_youtube_context(sniffed_entries, trimmed);
            let effective_pot = sniffed_yt
                .pot
                .as_deref()
                .or_else(|| active_wv_session.and_then(|s| s.pot.as_deref()));
            let effective_visitor = sniffed_yt
                .visitor_data
                .as_deref()
                .or_else(|| active_wv_session.and_then(|s| s.visitor_data.as_deref()));
            let effective_cookie = sniffed_yt
                .cookie
                .as_deref()
                .or_else(|| active_wv_session.and_then(|s| s.cookie.as_deref()));

            let visitor = self.fetch_visitor_data(effective_visitor, false).await;

            // Step 1: Verify live WebView-sniffed streams (if any) via fast 16 KiB probe so
            // verified active-tab streams always take priority without risking stale 403 URLs.
            let verified_wv_session = if let Some(session) = active_wv_session {
                let mut filtered = session.clone();
                let v_fut = async {
                    if let Some(top_v) = filtered.adaptive_video.first() {
                        self.verify_stream_16kb(&top_v.url, &top_v.required_headers, settings)
                            .await
                    } else {
                        false
                    }
                };
                let a_fut = async {
                    if let Some(top_a) = filtered.adaptive_audio.first() {
                        self.verify_stream_16kb(&top_a.url, &top_a.required_headers, settings)
                            .await
                    } else {
                        false
                    }
                };
                let p_fut = async {
                    if let Some(top_p) = filtered.progressive.first() {
                        self.verify_stream_16kb(&top_p.url, &top_p.required_headers, settings)
                            .await
                    } else {
                        false
                    }
                };
                let (vid_ok, aud_ok, prog_ok) = tokio::join!(v_fut, a_fut, p_fut);
                if !vid_ok {
                    filtered.adaptive_video.clear();
                }
                if !aud_ok {
                    filtered.adaptive_audio.clear();
                }
                if !prog_ok {
                    filtered.progressive.clear();
                }
                Some(filtered)
            } else {
                None
            };

            let mut yt_res = self
                .fetch_youtube_innertube(
                    trimmed,
                    video_id,
                    effective_pot,
                    visitor.as_deref(),
                    effective_cookie,
                    &[],
                    false,
                    settings,
                )
                .await
                .unwrap_or_else(|| MediaFetchResult {
                    source_url: trimmed.to_string(),
                    extractor: "webview_sniffed_youtube".to_string(),
                    video_id: Some(video_id.to_string()),
                    title: format!("YouTube Video ({video_id})"),
                    author: None,
                    thumbnail_url: Some(format!(
                        "https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"
                    )),
                    duration_secs: sniffed_yt
                        .max_duration_secs
                        .max(active_wv_session.map(|s| s.max_duration_secs).unwrap_or(0)),
                    progressive_streams: Vec::new(),
                    adaptive_video_streams: Vec::new(),
                    adaptive_audio_streams: Vec::new(),
                    error: None,
                });

            // Merge verified live WebViewYouTubeSession ahead of InnerTube streams
            if let Some(ref session) = verified_wv_session {
                apply_webview_session_to_result(&mut yt_res, session);
            }

            // Record all discovered stream URLs & sniffed/HLS fallbacks for 403 self-healing
            let all_urls: Vec<String> = yt_res
                .progressive_streams
                .iter()
                .chain(yt_res.adaptive_video_streams.iter())
                .chain(yt_res.adaptive_audio_streams.iter())
                .map(|s| s.url.clone())
                .collect();
            let hls_fallback = yt_res
                .progressive_streams
                .iter()
                .find(|s| s.is_hls)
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
        visitor_data: Option<&str>,
        webview_cookie: Option<&str>,
        excluded_clients: &[&str],
        hls_only_for_excluded: bool,
        settings: &AppSettings,
    ) -> Option<MediaFetchResult> {
        let client = self.network.client_for_url(INNERTUBE_PLAYER_ENDPOINT).ok()?;
        let mut unverified_fallback: Option<MediaFetchResult> = None;

        for profile in INNERTUBE_PROFILES {
            let is_excluded = excluded_clients
                .iter()
                .any(|c| c.eq_ignore_ascii_case(profile.name));
            let hls_only_mode =
                is_excluded && hls_only_for_excluded && profile.name.eq_ignore_ascii_case("IOS");
            if is_excluded && !hls_only_mode {
                info!(
                    "InnerTube ladder skipping excluded failing client '{}' for {}",
                    profile.name, video_id
                );
                continue;
            }

            let mut client_obj = (profile.extra_client_fields)();
            if let Some(map) = client_obj.as_object_mut() {
                map.insert("clientName".into(), json!(profile.name));
                map.insert("clientVersion".into(), json!(profile.version));
                if let Some(vd) = visitor_data.filter(|s| !s.trim().is_empty()) {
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

            let mut payload = json!({
                "videoId": video_id,
                "context": context_obj,
                "contentCheckOk": true,
                "racyCheckOk": true
            });
            // Only send WebView poToken on non-mobile web clients (sending WEB pot on
            // ANDROID_VR / IOS triggers client-mismatch HTTP 403 on googlevideo.com).
            let effective_profile_pot = if profile.is_mobile { None } else { pot };
            if let Some(po_token) = effective_profile_pot.filter(|p| !p.trim().is_empty()) {
                if let Some(root_map) = payload.as_object_mut() {
                    root_map.insert(
                        "serviceIntegrityDimensions".into(),
                        json!({ "poToken": po_token }),
                    );
                }
            }

            let mut req = client
                .post(INNERTUBE_PLAYER_ENDPOINT)
                .header(USER_AGENT, profile.user_agent)
                .header("X-YouTube-Client-Name", profile.client_header_id)
                .header("X-YouTube-Client-Version", profile.version)
                .header("Content-Type", "application/json");
            if let Some(vd) = visitor_data.filter(|s| !s.trim().is_empty()) {
                req = req.header("X-Goog-Visitor-Id", vd);
            }
            // NEVER send web Origin/Referer/Cookie on mobile InnerTube clients (ANDROID_VR / IOS)
            if !profile.is_mobile {
                if !profile.name.starts_with("TVHTML5") {
                    req = req
                        .header("Origin", "https://www.youtube.com")
                        .header("Referer", "https://www.youtube.com/");
                }
                if let Some(cookie) = webview_cookie.filter(|c| !c.trim().is_empty()) {
                    req = req.header("Cookie", cookie);
                }
            }

            let Ok(resp_res) =
                tokio::time::timeout(Duration::from_secs(12), req.json(&payload).send()).await
            else {
                warn!("InnerTube {} request timed out for {video_id}", profile.name);
                continue;
            };
            let Ok(resp) = resp_res else {
                warn!("InnerTube {} request failed for {video_id}", profile.name);
                continue;
            };
            if !resp.status().is_success() {
                warn!(
                    "InnerTube {} returned HTTP {} for {video_id}",
                    profile.name,
                    resp.status().as_u16()
                );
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
                    "InnerTube {} playability status '{}' for {video_id}",
                    profile.name, playability
                );
                continue;
            }

            let title = root
                .pointer("/videoDetails/title")
                .and_then(Value::as_str)
                .unwrap_or("YouTube Video")
                .to_string();
            let author = root
                .pointer("/videoDetails/author")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let duration_secs = root
                .pointer("/videoDetails/lengthSeconds")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let thumbnail_url = root
                .pointer("/videoDetails/thumbnail/thumbnails")
                .and_then(Value::as_array)
                .and_then(|arr| arr.last())
                .and_then(|t| t.get("url"))
                .and_then(Value::as_str)
                .map(ToString::to_string);

            // Build clean per-client playback headers:
            // Mobile clients (ANDROID_VR / IOS): ONLY User-Agent + Accept: */* + Accept-Encoding: identity
            let mut stream_headers = HashMap::new();
            stream_headers.insert("User-Agent".to_string(), profile.user_agent.to_string());
            stream_headers.insert("Accept".to_string(), "*/*".to_string());
            stream_headers.insert("Accept-Encoding".to_string(), "identity".to_string());
            if !profile.is_mobile {
                if !profile.name.starts_with("TVHTML5") {
                    stream_headers
                        .insert("Origin".to_string(), "https://www.youtube.com".to_string());
                    stream_headers.insert(
                        "Referer".to_string(),
                        "https://www.youtube.com/".to_string(),
                    );
                }
                if let Some(cookie) = webview_cookie.filter(|c| !c.trim().is_empty()) {
                    stream_headers.insert("Cookie".to_string(), cookie.to_string());
                }
            }

            let mut hls_progressive = Vec::new();
            let mut non_hls_progressive = Vec::new();
            let mut adaptive_video = Vec::new();
            let mut adaptive_audio = Vec::new();
            let mut discovered_hls_manifest: Option<String> = None;

            // 1. ALWAYS check and parse streamingData.hlsManifestUrl FIRST (especially on IOS:
            //    combined video+audio HLS variants rarely hit 403 and require zero muxing!)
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
                if !hls_outcome.streams.is_empty() {
                    info!(
                        "InnerTube {} expanded {} HLS combined variant(s) for {}",
                        profile.name,
                        hls_outcome.streams.len(),
                        video_id
                    );
                    for mut stream in hls_outcome.streams {
                        if stream.content_length_bytes == 0
                            && stream.bitrate_bps > 0
                            && duration_secs > 0
                        {
                            let est = (stream.bitrate_bps / 8).saturating_mul(duration_secs);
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
                }
            }

            if !hls_only_mode {
                if let Some(formats) = root
                    .pointer("/streamingData/formats")
                    .and_then(Value::as_array)
                {
                    for item in formats {
                        if let Some(stream) =
                            parse_innertube_format(item, true, &stream_headers, effective_profile_pot)
                        {
                            non_hls_progressive.push(stream);
                        }
                    }
                }

                if let Some(adaptive) = root
                    .pointer("/streamingData/adaptiveFormats")
                    .and_then(Value::as_array)
                {
                    for item in adaptive {
                        if let Some(stream) =
                            parse_innertube_format(item, false, &stream_headers, effective_profile_pot)
                        {
                            if stream.has_video {
                                adaptive_video.push(stream);
                            } else if stream.has_audio {
                                adaptive_audio.push(stream);
                            }
                        }
                    }
                }
            }

            if hls_progressive.is_empty()
                && non_hls_progressive.is_empty()
                && adaptive_video.is_empty()
                && adaptive_audio.is_empty()
            {
                continue;
            }

            // Sort streams BEFORE 16 KiB verification so we verify the actual top streams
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
                    .then_with(|| b.bitrate_bps.cmp(&a.bitrate_bps))
            });
            non_hls_progressive.sort_by(|a, b| {
                b.height
                    .unwrap_or(0)
                    .cmp(&a.height.unwrap_or(0))
                    .then_with(|| b.bitrate_bps.cmp(&a.bitrate_bps))
            });

            // Fast parallel 16 KiB byte-verify probe on top HLS, adaptive video, adaptive audio,
            // and progressive URLs using the EXACT download client + sanitized headers.
            let hls_check = async {
                if let Some(top) = hls_progressive.first() {
                    self.verify_stream_16kb(&top.url, &top.required_headers, settings)
                        .await
                } else {
                    false
                }
            };
            let vid_check = async {
                if let Some(top) = adaptive_video.first() {
                    self.verify_stream_16kb(&top.url, &top.required_headers, settings)
                        .await
                } else {
                    false
                }
            };
            let aud_check = async {
                if let Some(top) = adaptive_audio.first() {
                    self.verify_stream_16kb(&top.url, &top.required_headers, settings)
                        .await
                } else {
                    false
                }
            };
            let prog_check = async {
                if let Some(top) = non_hls_progressive.first() {
                    self.verify_stream_16kb(&top.url, &top.required_headers, settings)
                        .await
                } else {
                    false
                }
            };

            let (hls_ok, vid_ok, aud_ok, prog_ok) =
                tokio::join!(hls_check, vid_check, aud_check, prog_check);

            let any_verified = hls_ok || vid_ok || aud_ok || prog_ok;
            if !any_verified {
                warn!(
                    "InnerTube {} failed 16 KiB byte-verify (403/empty) for {}; advancing to next client in ladder",
                    profile.name, video_id
                );
                if unverified_fallback.is_none() {
                    let mut all_prog = hls_progressive;
                    all_prog.extend(non_hls_progressive);
                    pair_adaptive_video_with_audio(&mut adaptive_video, &adaptive_audio);
                    unverified_fallback = Some(MediaFetchResult {
                        source_url: source_url.to_string(),
                        extractor: format!(
                            "innertube:{}_unverified",
                            profile.name.to_ascii_lowercase()
                        ),
                        video_id: Some(video_id.to_string()),
                        title,
                        author,
                        thumbnail_url,
                        duration_secs,
                        progressive_streams: all_prog,
                        adaptive_video_streams: adaptive_video,
                        adaptive_audio_streams: adaptive_audio,
                        error: None,
                    });
                }
                continue;
            }

            // Retain ONLY stream classes that passed the 16 KiB real payload verification
            if !hls_ok {
                hls_progressive.clear();
            }
            if !prog_ok {
                non_hls_progressive.clear();
            }
            if !vid_ok {
                adaptive_video.clear();
            }
            if !aud_ok {
                adaptive_audio.clear();
            }

            let mut progressive = hls_progressive;
            progressive.extend(non_hls_progressive);

            // Fill missing contentLength via fast Range 0-65535 probes + bitrate fallback
            self.fill_missing_sizes(&mut progressive, duration_secs, settings)
                .await;
            self.fill_missing_sizes(&mut adaptive_video, duration_secs, settings)
                .await;
            self.fill_missing_sizes(&mut adaptive_audio, duration_secs, settings)
                .await;

            progressive.sort_by(|a, b| {
                b.height
                    .unwrap_or(0)
                    .cmp(&a.height.unwrap_or(0))
                    .then_with(|| u8::from(b.is_hls).cmp(&u8::from(a.is_hls)))
                    .then_with(|| b.bitrate_bps.cmp(&a.bitrate_bps))
            });

            pair_adaptive_video_with_audio(&mut adaptive_video, &adaptive_audio);

            info!(
                "InnerTube {} PASSED 16 KiB byte-verify: {} progressive/HLS, {} video, {} audio streams for {}",
                profile.name,
                progressive.len(),
                adaptive_video.len(),
                adaptive_audio.len(),
                video_id
            );

            let res = MediaFetchResult {
                source_url: source_url.to_string(),
                extractor: format!("innertube:{}", profile.name.to_ascii_lowercase()),
                video_id: Some(video_id.to_string()),
                title,
                author,
                thumbnail_url,
                duration_secs,
                progressive_streams: progressive,
                adaptive_video_streams: adaptive_video,
                adaptive_audio_streams: adaptive_audio,
                error: None,
            };

            if hls_ok {
                if let Some(ref hls_url) = discovered_hls_manifest {
                    self.record_youtube_fallback_bundle(
                        video_id,
                        Some(hls_url.clone()),
                        sanitize_youtube_stream_headers(hls_url, &stream_headers),
                        Vec::new(),
                        Vec::new(),
                        pot.map(ToString::to_string),
                        &[],
                    );
                }
            }

            // STOP at the FIRST client whose streams pass the 16 KiB byte-verify check!
            return Some(res);
        }

        unverified_fallback
    }

    async fn fill_missing_sizes(
        &self,
        streams: &mut [MediaStreamFormat],
        duration_secs: u64,
        settings: &AppSettings,
    ) {
        let indices_to_probe: Vec<usize> = streams
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.is_hls && s.content_length_bytes == 0 && !s.url.is_empty())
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
            let headers = self
                .network
                .build_request_headers(&probe_url, settings, &clean_hdrs, None);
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
                required_headers: req_headers,
            }],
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
                    for s in &mut cached.streams {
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
                        for s in &mut outcome.streams {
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
                        for s in &mut cached.streams {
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
                    "Native Rust HLS probe expanded {} variant(s) for {} (duration={:.1}s, fmp4={})",
                    probe.variants.len(),
                    url,
                    probe.total_duration_secs,
                    probe.is_fmp4
                );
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
                            required_headers: req_headers.clone(),
                        }
                    })
                    .collect();

                SingleProbeOutcome {
                    streams,
                    duration_secs: probe.total_duration_secs.round().max(0.0) as u64,
                    was_hls: true,
                    drm_error: None,
                }
            }
            Err(HlsError::DrmUnsupported) => SingleProbeOutcome {
                streams: Vec::new(),
                duration_secs: 0,
                was_hls: true,
                drm_error: Some(HlsError::DrmUnsupported.to_string()),
            },
            Err(err) => {
                warn!("Native Rust HLS probe failed for {url}: {err}");
                SingleProbeOutcome::empty()
            }
        };

        if !outcome.streams.is_empty() || outcome.drm_error.is_some() {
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
    duration_secs: u64,
    was_hls: bool,
    drm_error: Option<String>,
}

impl SingleProbeOutcome {
    fn empty() -> Self {
        Self {
            streams: Vec::new(),
            duration_secs: 0,
            was_hls: false,
            drm_error: None,
        }
    }
}

struct SniffedYouTubeContext {
    pot: Option<String>,
    visitor_data: Option<String>,
    cookie: Option<String>,
    user_agent: Option<String>,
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

/// Parses WebView-sniffed `googlevideo.com/videoplayback` URLs + `pot` + `Cookie` + `visitorData`,
/// strips transient playback range params (`range`, `rn`, `rbuf`, `ump`, `srfvp`), and groups by
/// `itag` with exact `clen=` sizes so verified WebView streams work without ever hitting HTTP 403.
fn extract_sniffed_youtube_context(
    sniffed_entries: &[SniffedMediaEntry],
    page_url: &str,
) -> SniffedYouTubeContext {
    let mut pot: Option<String> = None;
    let mut visitor_data: Option<String> = None;
    let mut cookie: Option<String> = None;
    let mut user_agent: Option<String> = None;
    let mut max_duration_secs: u64 = 0;

    let mut inputs: Vec<SniffedMediaInput> = Vec::with_capacity(sniffed_entries.len());
    for entry in sniffed_entries {
        let input = entry.clone().into_input();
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
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| extract_query_param_str(&input.url, "visitor_data"));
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
        inputs.push(input);
    }

    let mut by_itag: HashMap<u32, MediaStreamFormat> = HashMap::new();

    for input in &inputs {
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
            if !has_pot_in_url {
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
        if !is_mobile_googlevideo_url(&final_url) {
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
        pot,
        visitor_data,
        cookie,
        user_agent,
        max_duration_secs,
        progressive,
        adaptive_video,
        adaptive_audio,
    }
}

fn merge_webview_session(
    existing: &mut WebViewYouTubeSession,
    incoming: &WebViewYouTubeSession,
) {
    if incoming.pot.is_some() {
        existing.pot = incoming.pot.clone();
    }
    if incoming.cookie.is_some() {
        existing.cookie = incoming.cookie.clone();
    }
    if incoming.user_agent.is_some() {
        existing.user_agent = incoming.user_agent.clone();
    }
    if incoming.visitor_data.is_some() {
        existing.visitor_data = incoming.visitor_data.clone();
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
            s.url = append_pot_if_missing(&s.url, Some(pot));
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

pub fn append_pot_if_missing(url_str: &str, pot: Option<&str>) -> String {
    let Some(token) = pot.map(str::trim).filter(|s| !s.is_empty()) else {
        return url_str.to_string();
    };
    if !is_googlevideo_url(url_str) || !url_str.contains("videoplayback") {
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
) -> String {
    if let Some(vid) = yt_video_id {
        let mut sniffed_itags: Vec<u32> = Vec::new();
        let mut has_pot = false;
        for entry in sniffed_entries {
            let input = entry.clone().into_input();
            if input.pot.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false)
                || extract_query_param_str(&input.url, "pot").is_some()
            {
                has_pot = true;
            }
            if is_googlevideo_url(&input.url) {
                if let Some(it) = extract_query_param_u64(&input.url, "itag") {
                    sniffed_itags.push(it as u32);
                }
            }
        }
        sniffed_itags.sort_unstable();
        sniffed_itags.dedup();
        if sniffed_itags.is_empty() && !has_pot {
            return format!("yt:{vid}");
        }
        let itag_sig: String = sniffed_itags
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        return format!("yt:{vid}|pot:{has_pot}|itags:{itag_sig}");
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
        .find(|a| a.container == "m4a" || a.mime_type.contains("mp4"));
    let best_webm_audio = adaptive_audio
        .iter()
        .find(|a| a.container == "webm" || a.mime_type.contains("webm"));
    let best_overall = adaptive_audio.first();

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

fn parse_innertube_format(
    item: &Value,
    is_progressive: bool,
    stream_headers: &HashMap<String, String>,
    pot: Option<&str>,
) -> Option<MediaStreamFormat> {
    let raw_url = item.get("url").and_then(Value::as_str)?;
    if raw_url.is_empty() {
        return None;
    }
    let url = append_pot_if_missing(raw_url, pot);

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
    let itag = item.get("itag").and_then(Value::as_u64).map(|v| v as u32);
    let width = item.get("width").and_then(Value::as_u64).map(|v| v as u32);
    let height = item.get("height").and_then(Value::as_u64).map(|v| v as u32);
    let fps = item.get("fps").and_then(Value::as_u64).map(|v| v as u32);
    let bitrate_bps = item
        .get("averageBitrate")
        .or_else(|| item.get("bitrate"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let content_length_bytes = item
        .get("contentLength")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| item.get("contentLength").and_then(Value::as_u64))
        .or_else(|| extract_query_param_u64(&url, "clen"))
        .unwrap_or(0);

    let quality_label = item
        .get("qualityLabel")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            if let Some(h) = height {
                format!("{h}p")
            } else if has_audio {
                format!("{} kbps {}", bitrate_bps / 1000, container.to_uppercase())
            } else {
                container.to_uppercase()
            }
        });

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
        required_headers: clean_headers,
    })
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
