use std::collections::HashMap;
use std::fmt;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use log::{info, warn};
use parking_lot::RwLock;
use reqwest::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE, COOKIE, ORIGIN, USER_AGENT};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use url::Url;

use crate::media_fetcher::{
    build_youtube_media_result, is_sabr_or_youtube_hls_url, is_valid_youtube_id,
    parse_fps_from_note, parse_height_from_text, parse_json_f64, parse_json_u64,
    resolve_youtube_standard_tier, split_mime_and_codecs, strip_gvs_transient_params,
    MediaFetchResult, ParsedYouTubeMeta, RawYtDlpFormat,
};
use crate::models::{now_epoch_secs, DownloadProtocol};

const INNERTUBE_PLAYER_ENDPOINT: &str =
    "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const INNERTUBE_REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const INNERTUBE_EXPIRE_SAFETY_MARGIN_SECS: u64 = 120;
const INNERTUBE_DEFAULT_TTL_SECS: u64 = 20 * 60;

/// 1 MiB PO-token 403 wall preflight gate: probes 128 bytes starting at byte 1,048,576.
const PREFLIGHT_RANGE_START: u64 = 1_048_576;
const PREFLIGHT_RANGE_END: u64 = 1_048_703;
const PREFLIGHT_TIMEOUT: Duration = Duration::from_millis(2_500);
const MAX_SESSION_VIDEOS: usize = 64;

/// Extractor tag stored on `MediaFetchResult::extractor` for pure-Rust InnerTube direct results.
pub const INNERTUBE_EXTRACTOR_NAME: &str = "youtube-innertube";

// ============================================================================
// WebView YouTube Session Token Store (visitorData, poToken, cookies, direct URLs)
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct YoutubeSessionTokens {
    pub visitor_data: Option<String>,
    pub po_token: Option<String>,
    pub cookies: Option<String>,
    /// Optional `itag -> (url, user_agent)` captured directly from the playing WebView.
    pub direct_playback_urls: HashMap<u32, (String, String)>,
    pub updated_at_epoch: u64,
}

#[derive(Default)]
struct SessionTokenStore {
    by_video: HashMap<String, YoutubeSessionTokens>,
    latest: YoutubeSessionTokens,
}

fn session_store() -> &'static RwLock<SessionTokenStore> {
    static STORE: OnceLock<RwLock<SessionTokenStore>> = OnceLock::new();
    STORE.get_or_init(|| RwLock::new(SessionTokenStore::default()))
}

#[inline]
fn normalize_opt_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Updates per-`video_id` and global latest WebView YouTube session tokens.
/// Empty arguments preserve previously captured non-empty values.
pub fn update_youtube_session(
    video_id: &str,
    visitor_data: &str,
    po_token: &str,
    cookies: &str,
) {
    let now = now_epoch_secs();
    let v_tok = normalize_opt_token(visitor_data);
    let p_tok = normalize_opt_token(po_token);
    let c_tok = normalize_opt_token(cookies);

    if v_tok.is_none() && p_tok.is_none() && c_tok.is_none() {
        return;
    }

    let mut store = session_store().write();
    if let Some(ref v) = v_tok {
        store.latest.visitor_data = Some(v.clone());
    }
    if let Some(ref p) = p_tok {
        store.latest.po_token = Some(p.clone());
    }
    if let Some(ref c) = c_tok {
        store.latest.cookies = Some(c.clone());
    }
    store.latest.updated_at_epoch = now;

    let clean_vid = video_id.trim();
    if is_valid_youtube_id(clean_vid) {
        if store.by_video.len() >= MAX_SESSION_VIDEOS && !store.by_video.contains_key(clean_vid) {
            if let Some(oldest_key) = store
                .by_video
                .iter()
                .min_by_key(|(_, val)| val.updated_at_epoch)
                .map(|(k, _)| k.clone())
            {
                store.by_video.remove(&oldest_key);
            }
        }
        let entry = store.by_video.entry(clean_vid.to_string()).or_default();
        if let Some(v) = v_tok {
            entry.visitor_data = Some(v);
        }
        if let Some(p) = p_tok {
            entry.po_token = Some(p);
        }
        if let Some(c) = c_tok {
            entry.cookies = Some(c);
        }
        entry.updated_at_epoch = now;
    }
    info!(
        "Updated YouTube session tokens (vid='{}', visitor={}, pot={}, cookies={})",
        clean_vid,
        store.latest.visitor_data.is_some(),
        store.latest.po_token.is_some(),
        store.latest.cookies.is_some()
    );
}

/// Records a direct playback URL + User-Agent captured from the playing WebView for `itag`.
pub fn record_webview_playback_url(video_id: &str, itag: u32, url: &str, user_agent: &str) {
    let clean_vid = video_id.trim();
    let clean_url = url.trim();
    if !is_valid_youtube_id(clean_vid) || clean_url.is_empty() {
        return;
    }
    let now = now_epoch_secs();
    let mut store = session_store().write();
    if store.by_video.len() >= MAX_SESSION_VIDEOS && !store.by_video.contains_key(clean_vid) {
        if let Some(oldest_key) = store
            .by_video
            .iter()
            .min_by_key(|(_, val)| val.updated_at_epoch)
            .map(|(k, _)| k.clone())
        {
            store.by_video.remove(&oldest_key);
        }
    }
    let entry = store.by_video.entry(clean_vid.to_string()).or_default();
    entry
        .direct_playback_urls
        .insert(itag, (strip_gvs_transient_params(clean_url), user_agent.trim().to_string()));
    entry.updated_at_epoch = now;
}

/// Returns merged session tokens for `video_id`, falling back to global latest tokens per field.
pub fn get_youtube_session(video_id: &str) -> YoutubeSessionTokens {
    let store = session_store().read();
    let clean_vid = video_id.trim();
    if let Some(specific) = store.by_video.get(clean_vid) {
        YoutubeSessionTokens {
            visitor_data: specific
                .visitor_data
                .clone()
                .or_else(|| store.latest.visitor_data.clone()),
            po_token: specific
                .po_token
                .clone()
                .or_else(|| store.latest.po_token.clone()),
            cookies: specific
                .cookies
                .clone()
                .or_else(|| store.latest.cookies.clone()),
            direct_playback_urls: specific.direct_playback_urls.clone(),
            updated_at_epoch: specific.updated_at_epoch,
        }
    } else {
        YoutubeSessionTokens {
            visitor_data: store.latest.visitor_data.clone(),
            po_token: store.latest.po_token.clone(),
            cookies: store.latest.cookies.clone(),
            direct_playback_urls: HashMap::new(),
            updated_at_epoch: store.latest.updated_at_epoch,
        }
    }
}

// ============================================================================
// InnerTube Error & Profile Definitions
// ============================================================================

#[derive(Debug, Clone)]
pub enum InnerTubeError {
    InvalidVideoId(String),
    Network(String),
    HttpStatus {
        client: &'static str,
        status: u16,
    },
    NonOkPlayability {
        client: &'static str,
        status: String,
        reason: Option<String>,
    },
    NoDirectFormats {
        client: &'static str,
    },
    PreflightRejected {
        client: &'static str,
        status: u16,
    },
    Parse {
        client: &'static str,
        detail: String,
    },
}

impl fmt::Display for InnerTubeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InnerTubeError::InvalidVideoId(id) => {
                write!(f, "Invalid YouTube video ID for InnerTube: '{id}'")
            }
            InnerTubeError::Network(msg) => write!(f, "InnerTube network error: {msg}"),
            InnerTubeError::HttpStatus { client, status } => {
                write!(f, "InnerTube ({client}) returned HTTP {status}")
            }
            InnerTubeError::NonOkPlayability {
                client,
                status,
                reason,
            } => {
                if let Some(r) = reason.as_deref().filter(|s| !s.trim().is_empty()) {
                    write!(f, "InnerTube ({client}) playability={status}: {r}")
                } else {
                    write!(f, "InnerTube ({client}) playability={status}")
                }
            }
            InnerTubeError::NoDirectFormats { client } => {
                write!(f, "InnerTube ({client}) returned no direct unciphered formats")
            }
            InnerTubeError::PreflightRejected { client, status } => {
                write!(
                    f,
                    "InnerTube ({client}) failed 1 MiB preflight gate (HTTP {status})"
                )
            }
            InnerTubeError::Parse { client, detail } => {
                write!(f, "InnerTube ({client}) parse error: {detail}")
            }
        }
    }
}

impl std::error::Error for InnerTubeError {}

#[derive(Debug, Clone)]
pub struct InnerTubeResolved {
    pub result: MediaFetchResult,
    pub client_name: &'static str,
    pub user_agent: &'static str,
    pub direct_format_count: usize,
    pub expires_at_epoch_secs: u64,
    pub elapsed_ms: u64,
}

#[derive(Clone, Copy)]
struct InnerTubeClientProfile {
    client_name: &'static str,
    client_name_id: &'static str,
    client_version: &'static str,
    android_sdk_version: Option<u32>,
    embed_url: Option<&'static str>,
    device_make: &'static str,
    device_model: &'static str,
    os_name: &'static str,
    os_version: &'static str,
    user_agent: &'static str,
    strategy_id: i32,
}

/// Prioritized InnerTube client order:
/// 1. `TVHTML5_SIMPLY_EMBEDDED_PLAYER` (least prone to PO-tokenless 403 wall)
/// 2. `ANDROID_VR` with `X-Goog-Visitor-Id`
/// 3. `IOS` (strictly verified by the 1 MiB preflight gate before caching)
const CLIENT_PROFILES: [InnerTubeClientProfile; 3] = [
    InnerTubeClientProfile {
        client_name: "TVHTML5_SIMPLY_EMBEDDED_PLAYER",
        client_name_id: "85",
        client_version: "2.0",
        android_sdk_version: None,
        embed_url: Some("https://www.youtube.com/"),
        device_make: "Generic",
        device_model: "SmartTV",
        os_name: "SmartTV",
        os_version: "1.0",
        user_agent: "Mozilla/5.0 (SMART-TV; LINUX; Tizen 6.0) AppleWebKit/538.1 (KHTML, like Gecko) Version/6.0 TV Safari/538.1",
        strategy_id: -10,
    },
    InnerTubeClientProfile {
        client_name: "ANDROID_VR",
        client_name_id: "28",
        client_version: "1.62.27",
        android_sdk_version: Some(32),
        embed_url: None,
        device_make: "Oculus",
        device_model: "Quest 3",
        os_name: "Android",
        os_version: "12L",
        user_agent: "com.google.android.apps.youtube.vr.oculus/1.62.27 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
        strategy_id: -11,
    },
    InnerTubeClientProfile {
        client_name: "IOS",
        client_name_id: "5",
        client_version: "20.10.4",
        android_sdk_version: None,
        embed_url: None,
        device_make: "Apple",
        device_model: "iPhone16,2",
        os_name: "iPhone",
        os_version: "18.3.2.22D82",
        user_agent: "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
        strategy_id: -12,
    },
];

/// Extracts the `expire=<unix_epoch_secs>` query parameter from a `googlevideo.com` URL.
pub fn extract_url_expire_epoch(url: &str) -> Option<u64> {
    let parsed = Url::parse(url).ok()?;
    for (k, v) in parsed.query_pairs() {
        if k.eq_ignore_ascii_case("expire") {
            if let Ok(ts) = v.trim().parse::<u64>() {
                if ts > 0 {
                    return Some(ts);
                }
            }
        }
    }
    None
}

/// Computes a safe cache expiration epoch from the earliest stream `expire=` parameter
/// minus a 120-second safety margin, defaulting to 20 minutes from now when absent.
fn compute_cache_expiry_epoch(raw_formats: &[RawYtDlpFormat]) -> u64 {
    let now = now_epoch_secs();
    let min_expire = raw_formats
        .iter()
        .filter_map(|f| extract_url_expire_epoch(&f.url))
        .min();
    match min_expire {
        Some(exp) if exp > now.saturating_add(INNERTUBE_EXPIRE_SAFETY_MARGIN_SECS) => {
            exp.saturating_sub(INNERTUBE_EXPIRE_SAFETY_MARGIN_SECS)
        }
        Some(exp) if exp > now => now.saturating_add(30).min(exp),
        _ => now.saturating_add(INNERTUBE_DEFAULT_TTL_SECS),
    }
}

fn build_request_body(
    video_id: &str,
    profile: &InnerTubeClientProfile,
    session: &YoutubeSessionTokens,
) -> Value {
    let mut client_obj = json!({
        "clientName": profile.client_name,
        "clientVersion": profile.client_version,
        "deviceMake": profile.device_make,
        "deviceModel": profile.device_model,
        "osName": profile.os_name,
        "osVersion": profile.os_version,
        "hl": "en",
        "gl": "US"
    });
    if let Some(map) = client_obj.as_object_mut() {
        if let Some(sdk) = profile.android_sdk_version {
            map.insert("androidSdkVersion".to_string(), json!(sdk));
        }
        if let Some(ref visitor) = session.visitor_data {
            map.insert("visitorData".to_string(), json!(visitor));
        }
    }

    let mut context_obj = json!({
        "client": client_obj
    });
    if let (Some(embed_url), Some(ctx_map)) = (profile.embed_url, context_obj.as_object_mut()) {
        ctx_map.insert("thirdParty".to_string(), json!({ "embedUrl": embed_url }));
    }

    let mut body = json!({
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "context": context_obj
    });
    if let (Some(ref pot), Some(root_map)) = (session.po_token.as_ref(), body.as_object_mut()) {
        root_map.insert(
            "serviceIntegrityDimensions".to_string(),
            json!({ "poToken": pot }),
        );
    }
    body
}

fn build_preflight_url(clean_url: &str, start: u64, end: u64) -> String {
    let sep = if clean_url.contains('?') { '&' } else { '?' };
    format!("{clean_url}{sep}range={start}-{end}&rn=3&rbuf=0")
}

/// Mandatory 1 MiB PO-token 403 preflight gate:
/// Fires ONE lightweight 128-byte GET past YouTube's 1 MiB wall (`1048576-1048703&rn=3`)
/// using the exact matching client `User-Agent` (and `Cookie` if captured).
/// Returns `Ok(())` on HTTP `200`/`206`, or `Err(InnerTubeError::PreflightRejected)` otherwise.
async fn verify_1mib_preflight(
    client: &Client,
    profile: &InnerTubeClientProfile,
    raw_formats: &[RawYtDlpFormat],
    session: &YoutubeSessionTokens,
) -> Result<(), InnerTubeError> {
    // Prefer an adaptive audio stream > 1 MiB (matches exact logcat 403 failure point),
    // else an adaptive video stream > 1 MiB, else any stream.
    let candidate = raw_formats
        .iter()
        .find(|f| f.has_audio && !f.has_video && f.total_bytes > PREFLIGHT_RANGE_END)
        .or_else(|| {
            raw_formats
                .iter()
                .find(|f| f.has_video && !f.has_audio && f.total_bytes > PREFLIGHT_RANGE_END)
        })
        .or_else(|| raw_formats.iter().find(|f| f.total_bytes > PREFLIGHT_RANGE_END))
        .or_else(|| raw_formats.first());

    let Some(sample) = candidate else {
        return Err(InnerTubeError::NoDirectFormats {
            client: profile.client_name,
        });
    };

    let (range_start, range_end) = if sample.total_bytes > PREFLIGHT_RANGE_END {
        (PREFLIGHT_RANGE_START, PREFLIGHT_RANGE_END)
    } else {
        let end = sample.total_bytes.saturating_sub(1).min(127);
        (0, end)
    };
    let probe_url = build_preflight_url(&sample.url, range_start, range_end);
    let started = Instant::now();

    let mut req = client
        .get(&probe_url)
        .timeout(PREFLIGHT_TIMEOUT)
        .header(USER_AGENT, profile.user_agent)
        .header(ACCEPT, "*/*")
        .header(ACCEPT_ENCODING, "identity");
    if let Some(ref cookie) = session.cookies {
        req = req.header(COOKIE, cookie.as_str());
    }

    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let code = status.as_u16();
            drop(resp);
            if status == StatusCode::OK || status == StatusCode::PARTIAL_CONTENT {
                info!(
                    "Rust InnerTube ({}) passed 1 MiB preflight gate (range={}-{}, HTTP {}) in {}ms",
                    profile.client_name,
                    range_start,
                    range_end,
                    code,
                    started.elapsed().as_millis()
                );
                Ok(())
            } else {
                warn!(
                    "Rust InnerTube ({}) REJECTED by 1 MiB preflight gate (range={}-{}, HTTP {}) in {}ms",
                    profile.client_name,
                    range_start,
                    range_end,
                    code,
                    started.elapsed().as_millis()
                );
                Err(InnerTubeError::PreflightRejected {
                    client: profile.client_name,
                    status: code,
                })
            }
        }
        Err(err) => {
            warn!(
                "Rust InnerTube ({}) 1 MiB preflight network error in {}ms: {}",
                profile.client_name,
                started.elapsed().as_millis(),
                err
            );
            Err(InnerTubeError::PreflightRejected {
                client: profile.client_name,
                status: 0,
            })
        }
    }
}

fn parse_innertube_player_response(
    video_id: &str,
    canonical_webpage: &str,
    profile: &InnerTubeClientProfile,
    session: &YoutubeSessionTokens,
    root: &Value,
) -> Result<(Vec<RawYtDlpFormat>, ParsedYouTubeMeta, usize, u64), InnerTubeError> {
    let playability = root.get("playabilityStatus");
    let playability_status = playability
        .and_then(|p| p.get("status"))
        .and_then(|s| s.as_str())
        .map(str::trim)
        .unwrap_or("UNKNOWN");
    if !playability_status.eq_ignore_ascii_case("OK") {
        let reason = playability
            .and_then(|p| p.get("reason"))
            .and_then(|r| r.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        return Err(InnerTubeError::NonOkPlayability {
            client: profile.client_name,
            status: playability_status.to_string(),
            reason,
        });
    }

    let streaming_data = root
        .get("streamingData")
        .ok_or_else(|| InnerTubeError::NoDirectFormats {
            client: profile.client_name,
        })?;

    let adaptive_arr = streaming_data
        .get("adaptiveFormats")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let progressive_arr = streaming_data
        .get("formats")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let video_details = root.get("videoDetails");
    let title = video_details
        .and_then(|v| v.get("title"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "YouTube Video".to_string());
    let author = video_details
        .and_then(|v| v.get("author"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let thumbnail_url = video_details
        .and_then(|v| v.get("thumbnail"))
        .and_then(|v| v.get("thumbnails"))
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.last())
        .and_then(|t| t.get("url"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| Some(format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg")));
    let duration_f64 = parse_json_f64(video_details.and_then(|v| v.get("lengthSeconds")))
        .unwrap_or(0.0)
        .max(0.0);
    let duration_secs = duration_f64.round() as u64;

    let mut raw_formats: Vec<RawYtDlpFormat> =
        Vec::with_capacity(adaptive_arr.len() + progressive_arr.len());
    let mut adaptive_direct_count: usize = 0;

    let mut push_direct_entry = |entry: &Value, is_progressive_bucket: bool| {
        let Some(itag_u64) = entry.get("itag").and_then(|v| v.as_u64()) else {
            return;
        };
        let itag_u32 = itag_u64 as u32;
        if entry
            .get("drmFamilies")
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty())
        {
            return;
        }
        // Strictly reject ciphered / signatureCipher entries — pure-Rust InnerTube accepts ONLY direct URLs.
        let has_cipher = entry
            .get("signatureCipher")
            .or_else(|| entry.get("cipher"))
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty());
        if has_cipher {
            return;
        }
        let Some(raw_url) = entry
            .get("url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| {
                (s.starts_with("https://") || s.starts_with("http://"))
                    && !is_sabr_or_youtube_hls_url(s, DownloadProtocol::YouTube)
            })
        else {
            return;
        };

        let mime_raw = entry
            .get("mimeType")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let (mime_base, mut vcodec, mut acodec) = split_mime_and_codecs(mime_raw);
        if mime_base.is_empty() || mime_base.starts_with("image/") {
            return;
        }
        let is_video_mime = mime_base.starts_with("video/");
        let is_audio_mime = mime_base.starts_with("audio/");
        if !is_video_mime && !is_audio_mime {
            return;
        }

        if is_video_mime && vcodec.is_empty() {
            vcodec = if mime_base.contains("webm") {
                "vp9".to_string()
            } else {
                "avc1".to_string()
            };
        }
        if (is_audio_mime || is_progressive_bucket) && acodec.is_empty() {
            acodec = if mime_base.contains("webm") {
                "opus".to_string()
            } else {
                "mp4a.40.2".to_string()
            };
        }

        let ext = if is_audio_mime {
            if mime_base.contains("webm") {
                "webm".to_string()
            } else {
                "m4a".to_string()
            }
        } else if mime_base.contains("webm") {
            "webm".to_string()
        } else {
            "mp4".to_string()
        };

        let width = entry
            .get("width")
            .and_then(|v| v.as_u64())
            .filter(|&w| w > 0)
            .map(|w| w as u32);
        let raw_height = entry
            .get("height")
            .and_then(|v| v.as_u64())
            .filter(|&h| h > 0)
            .map(|h| h as u32);
        if is_video_mime {
            if let Some(rh) = raw_height {
                if rh < 72 && width.unwrap_or(0) < 128 {
                    return;
                }
            }
        }
        let quality_label_hint = entry
            .get("qualityLabel")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let parsed_height = raw_height.or_else(|| parse_height_from_text(quality_label_hint));
        let tier_height = if is_video_mime {
            resolve_youtube_standard_tier(width, parsed_height)
        } else {
            None
        };

        let has_video = is_video_mime && tier_height.is_some();
        let has_audio = is_audio_mime || is_progressive_bucket || !acodec.is_empty();
        if !has_video && !has_audio {
            return;
        }

        let fps = entry
            .get("fps")
            .and_then(|v| v.as_f64())
            .filter(|&f| f > 0.0)
            .or_else(|| parse_fps_from_note(quality_label_hint));
        let bitrate_bps = parse_json_u64(entry.get("averageBitrate"))
            .or_else(|| parse_json_u64(entry.get("bitrate")))
            .unwrap_or(0);
        let kbps = (bitrate_bps as f64) / 1000.0;
        let total_bytes = parse_json_u64(entry.get("contentLength"))
            .filter(|&n| n > 0)
            .unwrap_or_else(|| {
                if bitrate_bps > 0 && duration_f64 > 0.0 {
                    (((bitrate_bps as f64) / 8.0) * duration_f64) as u64
                } else {
                    0
                }
            });

        // Strip transient params so segment_engine controls `&range=&rn=&rbuf=0`, while storing
        // the EXACT matching InnerTube client User-Agent (and Cookie if captured).
        let clean_url = strip_gvs_transient_params(raw_url);
        let mut headers = HashMap::with_capacity(4);
        headers.insert("User-Agent".to_string(), profile.user_agent.to_string());
        headers.insert("Accept".to_string(), "*/*".to_string());
        headers.insert("Accept-Encoding".to_string(), "identity".to_string());
        if let Some(ref cookie) = session.cookies {
            headers.insert("Cookie".to_string(), cookie.clone());
        }

        if !is_progressive_bucket {
            adaptive_direct_count += 1;
        }

        raw_formats.push(RawYtDlpFormat {
            format_id: itag_u32.to_string(),
            itag: Some(itag_u32),
            url: clean_url,
            ext,
            vcodec,
            acodec,
            width,
            height: tier_height,
            fps,
            tbr_kbps: kbps,
            abr_kbps: if has_audio && !has_video { kbps } else { 0.0 },
            total_bytes,
            protocol: "https".to_string(),
            is_hls: false,
            has_video,
            has_audio,
            needs_ytdlp_url_resolve: false,
            http_headers: headers,
        });
    };

    for entry in adaptive_arr {
        push_direct_entry(entry, false);
    }
    for entry in progressive_arr {
        push_direct_entry(entry, true);
    }

    if raw_formats.is_empty() || adaptive_direct_count == 0 {
        return Err(InnerTubeError::NoDirectFormats {
            client: profile.client_name,
        });
    }

    let expires_at_epoch_secs = compute_cache_expiry_epoch(&raw_formats);
    let direct_count = raw_formats.len();
    let meta = ParsedYouTubeMeta {
        extractor: INNERTUBE_EXTRACTOR_NAME.to_string(),
        video_id: Some(video_id.to_string()),
        webpage_url: canonical_webpage.to_string(),
        title,
        author,
        thumbnail_url,
        duration_secs,
        strategy: profile.strategy_id,
    };

    Ok((raw_formats, meta, direct_count, expires_at_epoch_secs))
}

/// Resolves direct, cipher-free YouTube stream URLs in pure Rust by querying InnerTube
/// `/youtubei/v1/player?prettyPrint=false` across prioritized client profiles:
/// `TVHTML5_SIMPLY_EMBEDDED_PLAYER` -> `ANDROID_VR` -> `IOS`.
///
/// Attaches captured WebView `visitorData` (`X-Goog-Visitor-Id`), `poToken`, and `Cookie`
/// when available, and **MANDATORILY verifies every winning profile with the 1 MiB
/// (`1048576-1048703&rn=3`) preflight gate** before caching or returning URLs.
pub async fn resolve_youtube_formats(
    client: &Client,
    video_id: &str,
    _webpage_url: &str,
) -> Result<InnerTubeResolved, InnerTubeError> {
    let clean_vid = video_id.trim();
    if !is_valid_youtube_id(clean_vid) {
        return Err(InnerTubeError::InvalidVideoId(clean_vid.to_string()));
    }
    let canonical_webpage = format!("https://www.youtube.com/watch?v={clean_vid}");
    let session = get_youtube_session(clean_vid);

    let mut last_err = InnerTubeError::NoDirectFormats {
        client: CLIENT_PROFILES[0].client_name,
    };

    for profile in &CLIENT_PROFILES {
        let started = Instant::now();
        let body = build_request_body(clean_vid, profile, &session);
        let mut req = client
            .post(INNERTUBE_PLAYER_ENDPOINT)
            .timeout(INNERTUBE_REQUEST_TIMEOUT)
            .header(ORIGIN, "https://www.youtube.com")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .header(USER_AGENT, profile.user_agent)
            .header("X-YouTube-Client-Name", profile.client_name_id)
            .header("X-YouTube-Client-Version", profile.client_version);
        if let Some(ref visitor) = session.visitor_data {
            req = req.header("X-Goog-Visitor-Id", visitor.as_str());
        }
        if let Some(ref cookie) = session.cookies {
            req = req.header(COOKIE, cookie.as_str());
        }

        let resp = match req.json(&body).send().await {
            Ok(r) => r,
            Err(err) => {
                warn!(
                    "Rust InnerTube ({}) request failed for {} in {}ms: {}",
                    profile.client_name,
                    clean_vid,
                    started.elapsed().as_millis(),
                    err
                );
                last_err = InnerTubeError::Network(err.to_string());
                continue;
            }
        };

        let status = resp.status();
        if !status.is_success() {
            warn!(
                "Rust InnerTube ({}) returned HTTP {} for {} in {}ms",
                profile.client_name,
                status.as_u16(),
                clean_vid,
                started.elapsed().as_millis()
            );
            last_err = InnerTubeError::HttpStatus {
                client: profile.client_name,
                status: status.as_u16(),
            };
            continue;
        }

        let json_val: Value = match resp.json().await {
            Ok(v) => v,
            Err(err) => {
                warn!(
                    "Rust InnerTube ({}) JSON decode failed for {} in {}ms: {}",
                    profile.client_name,
                    clean_vid,
                    started.elapsed().as_millis(),
                    err
                );
                last_err = InnerTubeError::Parse {
                    client: profile.client_name,
                    detail: err.to_string(),
                };
                continue;
            }
        };

        let (raw_formats, meta, direct_count, expires_at_epoch_secs) =
            match parse_innertube_player_response(
                clean_vid,
                &canonical_webpage,
                profile,
                &session,
                &json_val,
            ) {
                Ok(parsed) => parsed,
                Err(err) => {
                    warn!(
                        "Rust InnerTube ({}) unusable for {} in {}ms: {}",
                        profile.client_name,
                        clean_vid,
                        started.elapsed().as_millis(),
                        err
                    );
                    last_err = err;
                    continue;
                }
            };

        // Mandatory 1 MiB PO-token 403 preflight gate: NEVER cache an unverified 403 URL!
        if let Err(preflight_err) =
            verify_1mib_preflight(client, profile, &raw_formats, &session).await
        {
            last_err = preflight_err;
            continue;
        }

        match build_youtube_media_result(meta, raw_formats) {
            Ok(result) => {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                info!(
                    "Rust InnerTube ({}) VERIFIED {} direct formats for {} in {}ms",
                    profile.client_name, direct_count, clean_vid, elapsed_ms
                );
                return Ok(InnerTubeResolved {
                    result,
                    client_name: profile.client_name,
                    user_agent: profile.user_agent,
                    direct_format_count: direct_count,
                    expires_at_epoch_secs,
                    elapsed_ms,
                });
            }
            Err(detail) => {
                warn!(
                    "Rust InnerTube ({}) format assembly error for {}: {}",
                    profile.client_name, clean_vid, detail
                );
                last_err = InnerTubeError::Parse {
                    client: profile.client_name,
                    detail,
                };
            }
        }
    }

    Err(last_err)
}
