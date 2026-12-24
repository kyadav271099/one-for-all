use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant};

use log::{info, warn};
use reqwest::header::{ACCEPT, CONTENT_TYPE, ORIGIN, USER_AGENT};
use reqwest::Client;
use serde_json::{json, Value};
use url::Url;

use crate::media_fetcher::{
    build_youtube_media_result, is_sabr_or_youtube_hls_url, is_valid_youtube_id,
    parse_fps_from_note, parse_height_from_text, parse_json_f64, parse_json_u64,
    resolve_youtube_standard_tier, split_mime_and_codecs, strip_gvs_transient_params,
    MediaFetchResult, ParsedYouTubeMeta, RawYtDlpFormat,
};
use crate::models::{now_epoch_secs, DownloadProtocol};

const INNERTUBE_PLAYER_ENDPOINT: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const INNERTUBE_REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const INNERTUBE_EXPIRE_SAFETY_MARGIN_SECS: u64 = 120;
const INNERTUBE_DEFAULT_TTL_SECS: u64 = 20 * 60;

/// Extractor tag stored on `MediaFetchResult::extractor` for pure-Rust InnerTube direct results.
pub const INNERTUBE_EXTRACTOR_NAME: &str = "youtube-innertube";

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
    device_make: &'static str,
    device_model: &'static str,
    os_name: &'static str,
    os_version: &'static str,
    user_agent: &'static str,
    strategy_id: i32,
}

const CLIENT_PROFILES: [InnerTubeClientProfile; 3] = [
    InnerTubeClientProfile {
        client_name: "ANDROID_VR",
        client_name_id: "28",
        client_version: "1.62.27",
        android_sdk_version: Some(32),
        device_make: "Oculus",
        device_model: "Quest 3",
        os_name: "Android",
        os_version: "12L",
        user_agent: "com.google.android.apps.youtube.vr.oculus/1.62.27 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
        strategy_id: -10,
    },
    InnerTubeClientProfile {
        client_name: "IOS",
        client_name_id: "5",
        client_version: "20.10.4",
        android_sdk_version: None,
        device_make: "Apple",
        device_model: "iPhone16,2",
        os_name: "iPhone",
        os_version: "18.3.2.22D82",
        user_agent: "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
        strategy_id: -11,
    },
    InnerTubeClientProfile {
        client_name: "ANDROID",
        client_name_id: "3",
        client_version: "20.10.38",
        android_sdk_version: Some(35),
        device_make: "Google",
        device_model: "Pixel 9",
        os_name: "Android",
        os_version: "15",
        user_agent: "com.google.android.youtube/20.10.38 (Linux; U; Android 15; US) gzip",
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

fn build_request_body(video_id: &str, profile: &InnerTubeClientProfile) -> Value {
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
    if let (Some(sdk), Some(map)) = (profile.android_sdk_version, client_obj.as_object_mut()) {
        map.insert("androidSdkVersion".to_string(), json!(sdk));
    }
    json!({
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "context": {
            "client": client_obj
        }
    })
}

fn parse_innertube_player_response(
    video_id: &str,
    canonical_webpage: &str,
    profile: &InnerTubeClientProfile,
    root: &Value,
) -> Result<(MediaFetchResult, usize, u64), InnerTubeError> {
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
        // the EXACT matching InnerTube client User-Agent so GVS never rejects with HTTP 403.
        let clean_url = strip_gvs_transient_params(raw_url);
        let mut headers = HashMap::with_capacity(3);
        headers.insert("User-Agent".to_string(), profile.user_agent.to_string());
        headers.insert("Accept".to_string(), "*/*".to_string());
        headers.insert("Accept-Encoding".to_string(), "identity".to_string());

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

    let result = build_youtube_media_result(
        ParsedYouTubeMeta {
            extractor: INNERTUBE_EXTRACTOR_NAME.to_string(),
            video_id: Some(video_id.to_string()),
            webpage_url: canonical_webpage.to_string(),
            title,
            author,
            thumbnail_url,
            duration_secs,
            strategy: profile.strategy_id,
        },
        raw_formats,
    )
    .map_err(|detail| InnerTubeError::Parse {
        client: profile.client_name,
        detail,
    })?;

    Ok((result, direct_count, expires_at_epoch_secs))
}

/// Resolves direct, cipher-free YouTube stream URLs in pure Rust by querying InnerTube
/// `/youtubei/v1/player?prettyPrint=false` across prioritized client profiles
/// (`ANDROID_VR` -> `IOS` -> `ANDROID`), reusing the app's persistent HTTP/2+TLS `reqwest::Client`.
///
/// Stops on the first profile returning `playabilityStatus.status == "OK"` and direct unciphered
/// `adaptiveFormats` URLs. Never spawns Python or `yt-dlp`.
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

    let mut last_err = InnerTubeError::NoDirectFormats {
        client: CLIENT_PROFILES[0].client_name,
    };

    for profile in &CLIENT_PROFILES {
        let started = Instant::now();
        let body = build_request_body(clean_vid, profile);
        let resp = match client
            .post(INNERTUBE_PLAYER_ENDPOINT)
            .timeout(INNERTUBE_REQUEST_TIMEOUT)
            .header(ORIGIN, "https://www.youtube.com")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .header(USER_AGENT, profile.user_agent)
            .header("X-YouTube-Client-Name", profile.client_name_id)
            .header("X-YouTube-Client-Version", profile.client_version)
            .json(&body)
            .send()
            .await
        {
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

        match parse_innertube_player_response(clean_vid, &canonical_webpage, profile, &json_val) {
            Ok((result, direct_count, expires_at_epoch_secs)) => {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                info!(
                    "Rust InnerTube ({}) resolved {} direct formats for {} in {}ms",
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
            Err(err) => {
                warn!(
                    "Rust InnerTube ({}) unusable for {} in {}ms: {}",
                    profile.client_name,
                    clean_vid,
                    started.elapsed().as_millis(),
                    err
                );
                last_err = err;
            }
        }
    }

    Err(last_err)
}
