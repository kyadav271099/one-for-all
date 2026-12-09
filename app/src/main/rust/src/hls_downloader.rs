use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use log::{info, warn};
use parking_lot::Mutex;
use reqwest::header::{HeaderValue, ACCEPT_ENCODING, CONNECTION, CONTENT_TYPE};
use reqwest::StatusCode;
use thiserror::Error;
use tokio::sync::{mpsc, watch};
use url::Url;

use crate::models::{now_epoch_secs, AppSettings, SegmentStatus, MAX_CONNECTIONS};
use crate::network::{NetworkError, NetworkManager};
use crate::storage::{crc32c_buffer_fast, NativeFileHandle, StorageError};

const MAX_PLAYLIST_BYTES: usize = 4 * 1024 * 1024;
const MAX_SINGLE_SEGMENT_BYTES: u64 = 128 * 1024 * 1024;
const MAX_SEGMENT_RETRIES: u32 = 6;
const PLAYLIST_TIMEOUT_SECS: u64 = 15;
const HLS_CONNECT_TIMEOUT_SECS: u64 = 12;
const HLS_CHUNK_IDLE_TIMEOUT_SECS: u64 = 15;
const HLS_INITIAL_START_CAP: usize = 16;
const HLS_MIN_CONCURRENCY_FLOOR: usize = 4;
const HLS_RAMP_SUCCESS_STREAK: u32 = 4;
const HLS_RAMP_COOLDOWN_MS: u64 = 1_500;
const HLS_FAST_SEGMENT_MS: u64 = 10_000;
const HLS_MAX_RAM_STAGING_BYTES: usize = 8 * 1024 * 1024; // 8 MiB out-of-order RAM cap
const WRITE_COALESCE_BYTES: usize = 128 * 1024; // 128 KiB write-coalescing buffer
const MAX_RECYCLED_BUF_CAP: usize = 2 * 1024 * 1024; // Cap recycled segment Vec at 2 MiB

static SPOOL_NONCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum HlsError {
    #[error("DRM-protected streams are not supported")]
    DrmUnsupported,
    #[error("Invalid HLS URL: {0}")]
    InvalidUrl(String),
    #[error("Invalid HLS playlist: {0}")]
    InvalidPlaylist(String),
    #[error("Network error: {0}")]
    Network(#[from] NetworkError),
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("HTTP {0} while fetching HLS resource")]
    HttpStatus(u16),
    #[error("Storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("HLS download cancelled")]
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HlsByteRange {
    pub offset: u64,
    pub length: u64,
}

#[derive(Debug, Clone)]
pub struct HlsSegment {
    pub sequence: usize,
    pub url: String,
    pub duration_secs: f64,
    pub byte_range: Option<HlsByteRange>,
}

#[derive(Debug, Clone)]
pub struct HlsInitSegment {
    pub url: String,
    pub byte_range: Option<HlsByteRange>,
}

#[derive(Debug, Clone)]
pub struct HlsAudioRendition {
    pub group_id: String,
    pub name: String,
    pub language: Option<String>,
    pub uri: String,
    pub is_default: bool,
}

#[derive(Debug, Clone)]
pub struct HlsVariant {
    pub url: String,
    pub bandwidth: u64,
    pub average_bandwidth: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<f32>,
    pub codecs: Option<String>,
    pub audio_group: Option<String>,
    pub audio_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HlsMasterPlaylist {
    pub variants: Vec<HlsVariant>,
    pub audio_renditions: Vec<HlsAudioRendition>,
}

#[derive(Debug, Clone)]
pub struct HlsMediaPlaylist {
    pub target_duration_secs: f64,
    pub total_duration_secs: f64,
    pub init_segment: Option<HlsInitSegment>,
    pub segments: Vec<HlsSegment>,
    pub is_fmp4: bool,
    pub is_endlist: bool,
}

#[derive(Debug, Clone)]
pub enum ParsedHlsPlaylist {
    Master(HlsMasterPlaylist),
    Media(HlsMediaPlaylist),
}

#[derive(Debug, Clone)]
pub struct HlsProbedVariant {
    pub url: String,
    pub label: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bandwidth_bps: u64,
    pub fps: Option<u32>,
    pub codecs: Option<String>,
    pub estimated_bytes: u64,
    pub duration_secs: f64,
    pub is_fmp4: bool,
    pub audio_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HlsProbeResult {
    pub is_master: bool,
    pub variants: Vec<HlsProbedVariant>,
    pub audio_renditions: Vec<HlsAudioRendition>,
    pub total_duration_secs: f64,
    pub is_fmp4: bool,
    pub first_segment_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HlsDownloadSummary {
    pub total_bytes_written: u64,
    pub segments_downloaded: usize,
    pub is_fmp4: bool,
    pub duration_secs: f64,
}

pub trait HlsProgressSink: Send + Sync + 'static {
    fn on_playlist_ready(&self, total_segments: usize, estimated_bytes: u64, worker_count: u8);
    fn on_worker_status(&self, worker_idx: u8, status: SegmentStatus, last_error: Option<String>);
    fn on_worker_bytes(&self, worker_idx: u8, delta_bytes: u64);
    fn on_worker_bytes_rollback(&self, worker_idx: u8, rollback_bytes: u64);
    fn on_worker_retry(&self, worker_idx: u8, err: &str);
    fn on_segment_fetched(&self, worker_idx: u8, fetched_segments: usize, total_segments: usize);
    fn on_segment_committed(
        &self,
        worker_idx: u8,
        committed_segments: usize,
        total_segments: usize,
        total_written_bytes: u64,
    );
}

/// Returns true if a URL strongly looks like an HLS playlist (.m3u8 / .m3u).
pub fn is_hls_url(url_str: &str) -> bool {
    let lower = url_str.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    let path_part = lower
        .split('?')
        .next()
        .unwrap_or(&lower)
        .split('#')
        .next()
        .unwrap_or(&lower);
    if path_part.ends_with(".m3u8") || path_part.ends_with(".m3u") {
        return true;
    }
    lower.contains(".m3u8?")
        || lower.contains(".m3u8&")
        || lower.contains("format=m3u8")
        || lower.contains("type=m3u8")
        || (lower.contains("/hls/")
            && (lower.contains("master") || lower.contains("playlist") || lower.contains("index")))
}

/// Returns true if a MIME / Content-Type string indicates an HLS playlist.
pub fn is_hls_mime(mime: &str) -> bool {
    let lower = mime.trim().to_ascii_lowercase();
    lower.contains("application/vnd.apple.mpegurl")
        || lower.contains("application/x-mpegurl")
        || lower.contains("audio/mpegurl")
        || lower.contains("audio/x-mpegurl")
        || lower.contains("vnd.apple.mpegurl")
}

/// Returns true if the decoded text begins with the RFC 8216 `#EXTM3U` header.
pub fn looks_like_m3u8_body(body: &str) -> bool {
    let stripped = body.trim_start_matches('\u{feff}').trim_start();
    stripped.starts_with("#EXTM3U")
}

fn ensure_http_url(url: &Url) -> Result<(), HlsError> {
    match url.scheme() {
        "http" | "https" => Ok(()),
        other => Err(HlsError::InvalidUrl(format!(
            "Unsupported HLS scheme: {other}"
        ))),
    }
}

fn resolve_hls_uri(base_url: &Url, raw_uri: &str) -> Result<String, HlsError> {
    let trimmed = raw_uri.trim();
    if trimmed.is_empty() {
        return Err(HlsError::InvalidPlaylist("Empty URI in playlist".into()));
    }
    let joined = base_url
        .join(trimmed)
        .map_err(|e| HlsError::InvalidUrl(format!("Failed to resolve '{trimmed}': {e}")))?;
    ensure_http_url(&joined)?;
    Ok(joined.to_string())
}

/// Parses RFC 8216 attribute list `KEY=VALUE,KEY2="quoted,value"` into uppercase keys.
fn parse_m3u8_attributes(attr_str: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = attr_str.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        while i < len && (bytes[i] == b' ' || bytes[i] == b'\t' || bytes[i] == b',') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let key_start = i;
        while i < len && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        let key = attr_str[key_start..i].trim().to_ascii_uppercase();
        if i >= len || bytes[i] != b'=' {
            while i < len && bytes[i] != b',' {
                i += 1;
            }
            continue;
        }
        i += 1; // skip '='

        let value = if i < len && bytes[i] == b'"' {
            i += 1; // skip opening quote
            let val_start = i;
            while i < len && bytes[i] != b'"' {
                i += 1;
            }
            let v = attr_str[val_start..i].to_string();
            if i < len && bytes[i] == b'"' {
                i += 1;
            }
            v
        } else {
            let val_start = i;
            while i < len && bytes[i] != b',' {
                i += 1;
            }
            attr_str[val_start..i].trim().to_string()
        };

        if !key.is_empty() {
            map.insert(key, value);
        }
    }
    map
}

fn check_key_tag_for_drm(attr_str: &str) -> Result<(), HlsError> {
    let attrs = parse_m3u8_attributes(attr_str);
    let method = attrs
        .get("METHOD")
        .map(|s| s.trim().to_ascii_uppercase())
        .unwrap_or_default();

    if !method.is_empty() && method != "NONE" {
        warn!("Rejected encrypted/DRM HLS stream (METHOD={method})");
        return Err(HlsError::DrmUnsupported);
    }

    if let Some(kf) = attrs.get("KEYFORMAT") {
        let lower_kf = kf.to_ascii_lowercase();
        if lower_kf.contains("streamingkeydelivery")
            || lower_kf.contains("widevine")
            || lower_kf.contains("playready")
            || lower_kf.contains("edef8ba9")
            || lower_kf.contains("9a04f079")
            || lower_kf.contains("drm")
        {
            warn!("Rejected DRM HLS stream (KEYFORMAT={kf})");
            return Err(HlsError::DrmUnsupported);
        }
    }

    Ok(())
}

fn parse_byte_range(spec: &str, prev_end: Option<u64>) -> Option<HlsByteRange> {
    let trimmed = spec.trim().trim_matches('"');
    let mut parts = trimmed.split('@');
    let length = parts.next()?.trim().parse::<u64>().ok()?;
    if length == 0 {
        return None;
    }
    let offset = match parts.next() {
        Some(off_str) => off_str.trim().parse::<u64>().ok()?,
        None => prev_end.unwrap_or(0),
    };
    Some(HlsByteRange { offset, length })
}

fn parse_resolution(res: &str) -> (Option<u32>, Option<u32>) {
    let lower = res.trim().to_ascii_lowercase();
    let mut parts = lower.split('x');
    let w = parts.next().and_then(|s| s.parse::<u32>().ok());
    let h = parts.next().and_then(|s| s.parse::<u32>().ok());
    (w, h)
}

fn uri_looks_fmp4(uri: &str) -> bool {
    let lower = uri
        .split('?')
        .next()
        .unwrap_or(uri)
        .to_ascii_lowercase();
    lower.ends_with(".m4s")
        || lower.ends_with(".mp4")
        || lower.ends_with(".m4v")
        || lower.ends_with(".m4a")
        || lower.ends_with(".cmfv")
        || lower.ends_with(".cmfa")
}

/// Parses either a master or media M3U8 playlist, cleanly rejecting any encrypted/DRM streams.
pub fn parse_hls_playlist(base_url: &Url, content: &str) -> Result<ParsedHlsPlaylist, HlsError> {
    let cleaned = content.trim_start_matches('\u{feff}');
    if !looks_like_m3u8_body(cleaned) {
        return Err(HlsError::InvalidPlaylist(
            "Missing #EXTM3U header".to_string(),
        ));
    }

    let is_master = cleaned
        .lines()
        .any(|line| line.trim_start().starts_with("#EXT-X-STREAM-INF:"));

    if is_master {
        parse_master_playlist(base_url, cleaned).map(ParsedHlsPlaylist::Master)
    } else {
        parse_media_playlist(base_url, cleaned).map(ParsedHlsPlaylist::Media)
    }
}

pub fn parse_master_playlist(
    base_url: &Url,
    content: &str,
) -> Result<HlsMasterPlaylist, HlsError> {
    let mut audio_renditions: Vec<HlsAudioRendition> = Vec::new();
    let mut variants: Vec<HlsVariant> = Vec::new();
    let mut pending_stream_attrs: Option<HashMap<String, String>> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-SESSION-KEY:") {
            check_key_tag_for_drm(rest)?;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            check_key_tag_for_drm(rest)?;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
            let attrs = parse_m3u8_attributes(rest);
            let media_type = attrs
                .get("TYPE")
                .map(|s| s.to_ascii_uppercase())
                .unwrap_or_default();
            if media_type == "AUDIO" {
                if let (Some(group_id), Some(uri_raw)) = (attrs.get("GROUP-ID"), attrs.get("URI")) {
                    if let Ok(resolved_uri) = resolve_hls_uri(base_url, uri_raw) {
                        audio_renditions.push(HlsAudioRendition {
                            group_id: group_id.clone(),
                            name: attrs
                                .get("NAME")
                                .cloned()
                                .unwrap_or_else(|| "Audio".to_string()),
                            language: attrs.get("LANGUAGE").cloned(),
                            uri: resolved_uri,
                            is_default: attrs
                                .get("DEFAULT")
                                .map(|v| v.eq_ignore_ascii_case("YES"))
                                .unwrap_or(false),
                        });
                    }
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending_stream_attrs = Some(parse_m3u8_attributes(rest));
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        if let Some(attrs) = pending_stream_attrs.take() {
            let resolved = resolve_hls_uri(base_url, line)?;
            let bandwidth = attrs
                .get("BANDWIDTH")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let average_bandwidth = attrs
                .get("AVERAGE-BANDWIDTH")
                .and_then(|v| v.parse::<u64>().ok());
            let (width, height) = attrs
                .get("RESOLUTION")
                .map(|r| parse_resolution(r))
                .unwrap_or((None, None));
            let frame_rate = attrs
                .get("FRAME-RATE")
                .and_then(|f| f.parse::<f32>().ok());
            let codecs = attrs.get("CODECS").cloned();
            let audio_group = attrs.get("AUDIO").cloned();

            variants.push(HlsVariant {
                url: resolved,
                bandwidth,
                average_bandwidth,
                width,
                height,
                frame_rate,
                codecs,
                audio_group,
                audio_url: None,
            });
        }
    }

    // Attach matching audio rendition URLs if declared in #EXT-X-MEDIA
    for variant in &mut variants {
        if let Some(ref group_id) = variant.audio_group {
            let chosen = audio_renditions
                .iter()
                .find(|a| a.group_id == *group_id && a.is_default)
                .or_else(|| audio_renditions.iter().find(|a| a.group_id == *group_id));
            if let Some(audio) = chosen {
                variant.audio_url = Some(audio.uri.clone());
            }
        }
    }

    // Deduplicate variants by URL and sort highest quality first
    let mut seen_urls = std::collections::HashSet::new();
    variants.retain(|v| seen_urls.insert(v.url.clone()));
    variants.sort_by(|a, b| {
        b.height
            .unwrap_or(0)
            .cmp(&a.height.unwrap_or(0))
            .then_with(|| b.bandwidth.cmp(&a.bandwidth))
    });

    if variants.is_empty() {
        return Err(HlsError::InvalidPlaylist(
            "Master playlist contained no playable variants".into(),
        ));
    }

    Ok(HlsMasterPlaylist {
        variants,
        audio_renditions,
    })
}

pub fn parse_media_playlist(
    base_url: &Url,
    content: &str,
) -> Result<HlsMediaPlaylist, HlsError> {
    let mut target_duration_secs = 0.0f64;
    let mut total_duration_secs = 0.0f64;
    let mut init_segment: Option<HlsInitSegment> = None;
    let mut segments: Vec<HlsSegment> = Vec::new();
    let mut is_endlist = false;

    let mut pending_duration: Option<f64> = None;
    let mut pending_byte_range: Option<HlsByteRange> = None;
    let mut prev_range_end: Option<u64> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            check_key_tag_for_drm(rest)?;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-SESSION-KEY:") {
            check_key_tag_for_drm(rest)?;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            if let Ok(d) = rest.trim().parse::<f64>() {
                target_duration_secs = d;
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let attrs = parse_m3u8_attributes(rest);
            if let Some(uri_raw) = attrs.get("URI") {
                let resolved = resolve_hls_uri(base_url, uri_raw)?;
                let br = attrs
                    .get("BYTERANGE")
                    .and_then(|spec| parse_byte_range(spec, None));
                init_segment = Some(HlsInitSegment {
                    url: resolved,
                    byte_range: br,
                });
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            if let Some(br) = parse_byte_range(rest, prev_range_end) {
                prev_range_end = Some(br.offset.saturating_add(br.length));
                pending_byte_range = Some(br);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let dur_str = rest.split(',').next().unwrap_or("").trim();
            if let Ok(d) = dur_str.parse::<f64>() {
                pending_duration = Some(d.max(0.0));
            }
            continue;
        }
        if line.starts_with("#EXT-X-ENDLIST") {
            is_endlist = true;
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        let resolved = resolve_hls_uri(base_url, line)?;
        let dur = pending_duration.take().unwrap_or(target_duration_secs);
        total_duration_secs += dur;
        let br = pending_byte_range.take();
        if br.is_none() {
            prev_range_end = None;
        }
        let seq = segments.len();
        segments.push(HlsSegment {
            sequence: seq,
            url: resolved,
            duration_secs: dur,
            byte_range: br,
        });
    }

    if segments.is_empty() {
        return Err(HlsError::InvalidPlaylist(
            "Media playlist contained zero segments".into(),
        ));
    }

    let is_fmp4 = init_segment.is_some()
        || segments
            .first()
            .map(|s| uri_looks_fmp4(&s.url))
            .unwrap_or(false);

    Ok(HlsMediaPlaylist {
        target_duration_secs,
        total_duration_secs,
        init_segment,
        segments,
        is_fmp4,
        is_endlist,
    })
}

/// Fetches an HLS playlist body using the multi-socket HTTP/1.1 client (falling back cleanly to
/// the HTTP/2+HTTP/3 client if the origin rejects HTTP/1.1), using `Accept-Encoding: identity`
/// so raw `#EXTM3U` arrives without decompression mismatch.
async fn fetch_playlist_text(
    network: &NetworkManager,
    url_str: &str,
    custom_headers: &HashMap<String, String>,
    settings: &AppSettings,
) -> Result<(Url, String), HlsError> {
    let parsed_req_url =
        Url::parse(url_str.trim()).map_err(|e| HlsError::InvalidUrl(e.to_string()))?;
    ensure_http_url(&parsed_req_url)?;

    let is_googlevideo = parsed_req_url
        .host_str()
        .map(|h| {
            let lower = h.to_ascii_lowercase();
            lower == "googlevideo.com" || lower.ends_with(".googlevideo.com")
        })
        .unwrap_or(false);

    let headers = if is_googlevideo {
        let mut hmap = reqwest::header::HeaderMap::new();
        for (k, v) in custom_headers {
            let kl = k.trim().to_ascii_lowercase();
            let vt = v.trim();
            if kl.is_empty() || vt.is_empty() || kl == "range" {
                continue;
            }
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(kl.as_bytes()),
                HeaderValue::from_str(vt),
            ) {
                hmap.insert(name, val);
            }
        }
        if !hmap.contains_key(reqwest::header::ACCEPT) {
            hmap.insert(reqwest::header::ACCEPT, HeaderValue::from_static("*/*"));
        }
        hmap.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        hmap
    } else {
        let mut hmap = network.build_request_headers(
            parsed_req_url.as_str(),
            settings,
            custom_headers,
            None,
        );
        hmap.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        hmap
    };

    let playlist_timeout = Duration::from_secs(if settings.orbot_enabled {
        40
    } else {
        PLAYLIST_TIMEOUT_SECS
    });

    // For YouTube/googlevideo.com HLS manifests, ALWAYS use HTTP/2+ (`client_for_url`) first
    // to match mobile/Safari TLS & HTTP/2 fingerprints; keep multi-socket HTTP/1.1 first for
    // non-YouTube HLS origins (e.g. Vidara) to preserve maximum parallel throughput.
    let mut resp = if is_googlevideo {
        let h2_client = network.client_for_url(parsed_req_url.as_str())?;
        tokio::time::timeout(
            playlist_timeout,
            h2_client
                .get(parsed_req_url.as_str())
                .headers(headers)
                .send(),
        )
        .await
        .map_err(|_| HlsError::InvalidPlaylist("Timed out fetching YouTube HLS playlist".into()))??
    } else {
        let primary_client = network.multisocket_http1_client(parsed_req_url.as_str())?;
        let primary_resp = tokio::time::timeout(
            playlist_timeout,
            primary_client
                .get(parsed_req_url.as_str())
                .headers(headers.clone())
                .send(),
        )
        .await;

        match primary_resp {
            Ok(Ok(r)) if !matches!(r.status().as_u16(), 426 | 505) => r,
            Ok(Ok(_)) | Ok(Err(_)) => {
                // Fallback to HTTP/2 + HTTP/3 client if origin strictly requires HTTP/2+
                let fallback_client = network.client_for_url(parsed_req_url.as_str())?;
                tokio::time::timeout(
                    playlist_timeout,
                    fallback_client
                        .get(parsed_req_url.as_str())
                        .headers(headers)
                        .send(),
                )
                .await
                .map_err(|_| HlsError::InvalidPlaylist("Timed out fetching HLS playlist".into()))??
            }
            Err(_) => {
                return Err(HlsError::InvalidPlaylist(
                    "Timed out fetching HLS playlist".into(),
                ));
            }
        }
    };

    let status = resp.status();
    if !status.is_success() {
        return Err(HlsError::HttpStatus(status.as_u16()));
    }

    let final_url = resp.url().clone();
    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    // Stream with 15s per-chunk timeout and 4 MiB hard cap
    let mut buf: Vec<u8> = Vec::with_capacity(16 * 1024);
    while let Some(chunk) = tokio::time::timeout(
        Duration::from_secs(HLS_CHUNK_IDLE_TIMEOUT_SECS),
        resp.chunk(),
    )
    .await
    .map_err(|_| HlsError::InvalidPlaylist("Timed out reading HLS playlist".into()))??
    {
        if buf.len().saturating_add(chunk.len()) > MAX_PLAYLIST_BYTES {
            return Err(HlsError::InvalidPlaylist(
                "Response exceeded 4 MiB HLS playlist limit".into(),
            ));
        }
        buf.extend_from_slice(&chunk);
    }

    let text = String::from_utf8_lossy(&buf).into_owned();
    if !looks_like_m3u8_body(&text) {
        return Err(HlsError::InvalidPlaylist(format!(
            "Not an #EXTM3U playlist (Content-Type: {content_type})"
        )));
    }

    Ok((final_url, text))
}

fn format_variant_label(variant: &HlsVariant) -> String {
    if let Some(h) = variant.height {
        let fps_suffix = variant
            .frame_rate
            .filter(|f| *f >= 48.0)
            .map(|f| format!("{}", f.round() as u32))
            .unwrap_or_default();
        format!("{h}p{fps_suffix} HLS")
    } else if variant.bandwidth > 0 {
        let kbps = variant.bandwidth / 1000;
        format!("HLS {kbps} kbps")
    } else {
        "HLS Stream".to_string()
    }
}

/// Probes an HLS master or media playlist and expands all playable quality variants with size estimates.
pub async fn probe_hls_playlist(
    network: &NetworkManager,
    url_str: &str,
    custom_headers: &HashMap<String, String>,
    settings: &AppSettings,
) -> Result<HlsProbeResult, HlsError> {
    let (final_url, text) =
        fetch_playlist_text(network, url_str, custom_headers, settings).await?;
    let parsed = parse_hls_playlist(&final_url, &text)?;

    match parsed {
        ParsedHlsPlaylist::Master(master) => {
            // Probe the first variant's media playlist to discover duration, fMP4 vs TS, first segment, and DRM
            let mut duration_secs = 0.0f64;
            let mut is_fmp4 = false;
            let mut first_segment_url: Option<String> = None;
            let audio_renditions = master.audio_renditions.clone();

            if let Some(first) = master.variants.first() {
                match fetch_playlist_text(network, &first.url, custom_headers, settings).await {
                    Ok((var_url, var_text)) => {
                        match parse_media_playlist(&var_url, &var_text) {
                            Ok(media) => {
                                duration_secs = media.total_duration_secs;
                                is_fmp4 = media.is_fmp4;
                                first_segment_url = media
                                    .init_segment
                                    .as_ref()
                                    .map(|i| i.url.clone())
                                    .or_else(|| media.segments.first().map(|s| s.url.clone()));
                            }
                            Err(HlsError::DrmUnsupported) => return Err(HlsError::DrmUnsupported),
                            Err(err) => {
                                warn!(
                                    "Optional media playlist probe failed for {}: {err}",
                                    first.url
                                );
                            }
                        }
                    }
                    Err(err) => {
                        warn!("Optional variant fetch failed for {}: {err}", first.url);
                    }
                }
            }

            let variants = master
                .variants
                .into_iter()
                .map(|v| {
                    let effective_bps = v.average_bandwidth.unwrap_or(v.bandwidth);
                    let estimated_bytes = if duration_secs > 0.0 && effective_bps > 0 {
                        ((effective_bps as f64 * duration_secs) / 8.0) as u64
                    } else {
                        0
                    };
                    HlsProbedVariant {
                        label: format_variant_label(&v),
                        url: v.url,
                        width: v.width,
                        height: v.height,
                        bandwidth_bps: effective_bps,
                        fps: v.frame_rate.map(|f| f.round().max(1.0) as u32),
                        codecs: v.codecs,
                        estimated_bytes,
                        duration_secs,
                        is_fmp4,
                        audio_url: v.audio_url,
                    }
                })
                .collect();

            Ok(HlsProbeResult {
                is_master: true,
                variants,
                audio_renditions,
                total_duration_secs: duration_secs,
                is_fmp4,
                first_segment_url,
            })
        }
        ParsedHlsPlaylist::Media(media) => {
            let first_segment_url = media
                .init_segment
                .as_ref()
                .map(|i| i.url.clone())
                .or_else(|| media.segments.first().map(|s| s.url.clone()));
            let single = HlsProbedVariant {
                url: final_url.to_string(),
                label: if media.is_fmp4 {
                    "HLS fMP4 Stream".to_string()
                } else {
                    "HLS Stream".to_string()
                },
                width: None,
                height: None,
                bandwidth_bps: 0,
                fps: None,
                codecs: None,
                estimated_bytes: 0,
                duration_secs: media.total_duration_secs,
                is_fmp4: media.is_fmp4,
                audio_url: None,
            };
            Ok(HlsProbeResult {
                is_master: false,
                variants: vec![single],
                audio_renditions: Vec::new(),
                total_duration_secs: media.total_duration_secs,
                is_fmp4: media.is_fmp4,
                first_segment_url,
            })
        }
    }
}

/// Fast end-to-end verification of an HLS playlist URL (master or media variant):
/// 1. Confirms the M3U8 playlist returns HTTP 200 and parses cleanly (no DRM).
/// 2. Confirms BOTH the first media segment (or init segment) AND the last media segment
///    (when multiple segments exist) return HTTP 200/206 with >= 1 payload byte so 60s-capped
///    streams cannot pass as full-range playable.
pub async fn verify_hls_variant_playable(
    network: &NetworkManager,
    playlist_url: &str,
    custom_headers: &HashMap<String, String>,
    settings: &AppSettings,
) -> bool {
    let Ok((final_url, text)) =
        fetch_playlist_text(network, playlist_url, custom_headers, settings).await
    else {
        return false;
    };
    let Ok(parsed) = parse_hls_playlist(&final_url, &text) else {
        return false;
    };

    let (first_seg_url, last_seg_url) = match parsed {
        ParsedHlsPlaylist::Media(media) => {
            let first = media
                .init_segment
                .map(|i| i.url)
                .or_else(|| media.segments.first().map(|s| s.url.clone()));
            let last = if media.segments.len() > 1 {
                media.segments.last().map(|s| s.url.clone())
            } else {
                None
            };
            (first, last)
        }
        ParsedHlsPlaylist::Master(master) => {
            let Some(var) = master.variants.first() else {
                return false;
            };
            let Ok((var_url, var_text)) =
                fetch_playlist_text(network, &var.url, custom_headers, settings).await
            else {
                return false;
            };
            let Ok(media) = parse_media_playlist(&var_url, &var_text) else {
                return false;
            };
            let first = media
                .init_segment
                .map(|i| i.url)
                .or_else(|| media.segments.first().map(|s| s.url.clone()));
            let last = if media.segments.len() > 1 {
                media.segments.last().map(|s| s.url.clone())
            } else {
                None
            };
            (first, last)
        }
    };

    let Some(first_url) = first_seg_url else {
        return false;
    };

    if !probe_hls_segment_bytes(network, &first_url, custom_headers, settings).await {
        return false;
    }
    if let Some(last_url) = last_seg_url {
        if last_url != first_url
            && !probe_hls_segment_bytes(network, &last_url, custom_headers, settings).await
        {
            return false;
        }
    }
    true
}

async fn probe_hls_segment_bytes(
    network: &NetworkManager,
    seg_url: &str,
    custom_headers: &HashMap<String, String>,
    settings: &AppSettings,
) -> bool {
    let Ok(client) = network.client_for_url(seg_url) else {
        return false;
    };
    let is_googlevideo = Url::parse(seg_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .map(|h| h == "googlevideo.com" || h.ends_with(".googlevideo.com"))
        .unwrap_or(false);

    let headers = if is_googlevideo {
        let mut hmap = reqwest::header::HeaderMap::new();
        for (k, v) in custom_headers {
            let kl = k.trim().to_ascii_lowercase();
            let vt = v.trim();
            if kl.is_empty() || vt.is_empty() || kl == "range" {
                continue;
            }
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(kl.as_bytes()),
                HeaderValue::from_str(vt),
            ) {
                hmap.insert(name, val);
            }
        }
        if !hmap.contains_key(reqwest::header::ACCEPT) {
            hmap.insert(reqwest::header::ACCEPT, HeaderValue::from_static("*/*"));
        }
        hmap.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        hmap
    } else {
        let mut hmap = network.build_request_headers(seg_url, settings, custom_headers, None);
        hmap.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        hmap
    };

    let Ok(Ok(mut resp)) = tokio::time::timeout(
        Duration::from_secs(7),
        client.get(seg_url).headers(headers).send(),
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
        tokio::time::timeout(Duration::from_secs(5), resp.chunk()).await,
        Ok(Ok(Some(bytes))) if !bytes.is_empty()
    )
}

#[derive(Debug, Clone)]
struct HlsFetchJob {
    seq: usize,
    url: String,
    byte_range: Option<HlsByteRange>,
}

// ============================================================================
// Rate-Limit-Only Adaptive Concurrency Controller (No Death Spiral on Timeouts)
// ============================================================================

struct AimdInner {
    active_limit: usize,
    min_limit: usize,
    max_limit: usize,
    in_flight: usize,
    fast_streak: u32,
    last_adjust: Instant,
}

struct AdaptiveConcurrency {
    inner: Mutex<AimdInner>,
    wake_tx: watch::Sender<u64>,
    wake_rx: watch::Receiver<u64>,
}

struct AimdPermit {
    controller: Arc<AdaptiveConcurrency>,
}

impl Drop for AimdPermit {
    fn drop(&mut self) {
        {
            let mut inner = self.controller.inner.lock();
            inner.in_flight = inner.in_flight.saturating_sub(1);
        }
        let _ = self
            .controller
            .wake_tx
            .send_modify(|v| *v = v.wrapping_add(1));
    }
}

impl AdaptiveConcurrency {
    fn new(initial: usize, min_limit: usize, max_limit: usize) -> Arc<Self> {
        let clamped_max = max_limit.max(1);
        let clamped_min = min_limit.clamp(1, clamped_max);
        let clamped_init = initial.clamp(clamped_min, clamped_max);
        let (wake_tx, wake_rx) = watch::channel(0u64);
        Arc::new(Self {
            inner: Mutex::new(AimdInner {
                active_limit: clamped_init,
                min_limit: clamped_min,
                max_limit: clamped_max,
                in_flight: 0,
                fast_streak: 0,
                last_adjust: Instant::now(),
            }),
            wake_tx,
            wake_rx,
        })
    }

    async fn acquire(
        self: &Arc<Self>,
        cancel_rx: &mut watch::Receiver<bool>,
        abort_rx: &mut watch::Receiver<bool>,
    ) -> Option<AimdPermit> {
        let mut rx = self.wake_rx.clone();
        loop {
            // Level-triggered watch synchronization before checking predicate (zero lost-wakeup race)
            let _ = rx.borrow_and_update();
            if *cancel_rx.borrow() || *abort_rx.borrow() {
                return None;
            }
            {
                let mut inner = self.inner.lock();
                if inner.in_flight < inner.active_limit {
                    inner.in_flight += 1;
                    return Some(AimdPermit {
                        controller: Arc::clone(self),
                    });
                }
            }
            tokio::select! {
                res = rx.changed() => {
                    if res.is_err() {
                        return None;
                    }
                }
                _ = cancel_rx.changed() => return None,
                _ = abort_rx.changed() => return None,
            }
        }
    }

    /// Ramps concurrency up by +1 toward `max_limit` after every 4 consecutive fast completions.
    fn on_fast_success(&self, elapsed: Duration) {
        let mut ramped: Option<(usize, usize)> = None;
        {
            let mut inner = self.inner.lock();
            if elapsed <= Duration::from_millis(HLS_FAST_SEGMENT_MS) {
                inner.fast_streak = inner.fast_streak.saturating_add(1);
                if inner.fast_streak >= HLS_RAMP_SUCCESS_STREAK
                    && inner.active_limit < inner.max_limit
                    && inner.last_adjust.elapsed() >= Duration::from_millis(HLS_RAMP_COOLDOWN_MS)
                {
                    inner.active_limit += 1;
                    inner.fast_streak = 0;
                    inner.last_adjust = Instant::now();
                    ramped = Some((inner.active_limit, inner.max_limit));
                }
            } else {
                inner.fast_streak = 0;
            }
        }
        if let Some((now, max)) = ramped {
            info!("HLS concurrency ramped up to {now}/{max}");
            let _ = self.wake_tx.send_modify(|v| *v = v.wrapping_add(1));
        }
    }

    /// Invoked STRICTLY on explicit server rate-limiting (HTTP 429, 503, 509) — NEVER on
    /// transient read timeouts or socket resets. Backs off by 2 while preserving the floor
    /// of `min(max_connections, 4)`.
    fn on_explicit_rate_limit(&self, status_code: u16) {
        let backed_off = {
            let mut inner = self.inner.lock();
            inner.fast_streak = 0;
            let new_limit = inner.active_limit.saturating_sub(2).max(inner.min_limit);
            if new_limit < inner.active_limit {
                inner.active_limit = new_limit;
                inner.last_adjust = Instant::now();
                Some((inner.active_limit, inner.max_limit))
            } else {
                None
            }
        };
        if let Some((now, max)) = backed_off {
            warn!(
                "HLS backed off concurrency to {now}/{max} on explicit server rate-limit HTTP {status_code}"
            );
        }
    }
}

// ============================================================================
// RAII Indexed Temp Spooling for Zero Head-of-Line Blocking
// ============================================================================

struct SpoolDirGuard {
    dir: PathBuf,
    created: bool,
}

impl SpoolDirGuard {
    fn new_next_to(output_file_path: &str) -> Self {
        let parent = Path::new(output_file_path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("/data/local/tmp"));
        let nonce = SPOOL_NONCE.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!(
            ".oneforall_hls_spool_{}_{}_{}",
            std::process::id(),
            now_epoch_secs(),
            nonce
        ));
        Self {
            dir,
            created: false,
        }
    }

    fn segment_path(&mut self, seq: usize) -> Result<PathBuf, HlsError> {
        if !self.created {
            std::fs::create_dir_all(&self.dir).map_err(StorageError::Io)?;
            self.created = true;
        }
        Ok(self.dir.join(format!("seg_{seq:06}.bin")))
    }
}

impl Drop for SpoolDirGuard {
    fn drop(&mut self) {
        if self.created {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

enum StagedSegment {
    Ram(Vec<u8>),
    SpoolFile(PathBuf),
}

enum SegmentAttemptError {
    Cancelled {
        bytes_counted: u64,
    },
    Retryable {
        err: HlsError,
        rate_limit_status: Option<u16>,
        force_http2_fallback: bool,
        bytes_counted: u64,
    },
    Fatal {
        err: HlsError,
        bytes_counted: u64,
    },
}

fn retry_backoff_ms(attempt: u32) -> u64 {
    match attempt {
        0 => 150,
        1 => 400,
        2 => 800,
        _ => 1_500,
    }
}

/// Downloads an unencrypted HLS stream in parallel across independent TCP sockets:
/// - True Multi-Socket HTTP/1.1 Accelerator Client (`network.multisocket_http1_client`) so all
///   workers (1..=32) get separate TCP congestion windows instead of HTTP/2 single-socket multiplexing
/// - Honors user's full configured connections (starts directly at `min(max_connections, 16)`,
///   ramps smoothly up to user's configured `max_connections` up to `32`)
/// - 15-second per-chunk idle timeout; NEVER slashes concurrency on transient read timeouts;
///   only backs off `-2` (floor `min(max_connections, 4)`) on explicit HTTP 429/503/509
/// - Retries failed/timed-out segments immediately over a brand-new unpooled TCP socket
///   (`network.fresh_single_socket_client` + `Connection: close`)
/// - Zero head-of-line blocking via bounded 8 MiB RAM staging + automatic RAII temp spool files
///   continuously flushed via 128 KiB write-coalesced `pwrite64` and deleted right after commit
#[allow(clippy::too_many_arguments)]
pub async fn run_hls_download(
    network: Arc<NetworkManager>,
    settings: AppSettings,
    playlist_url: &str,
    custom_headers: HashMap<String, String>,
    file_handle: Arc<NativeFileHandle>,
    max_connections: u8,
    cancel_rx: watch::Receiver<bool>,
    progress: Arc<dyn HlsProgressSink>,
) -> Result<HlsDownloadSummary, HlsError> {
    if *cancel_rx.borrow() {
        return Err(HlsError::Cancelled);
    }

    info!("HLS download fetching playlist: {playlist_url}");
    let (resolved_url, body) =
        fetch_playlist_text(&network, playlist_url, &custom_headers, &settings).await?;

    let (media_playlist, selected_bandwidth_bps) = match parse_hls_playlist(&resolved_url, &body)? {
        ParsedHlsPlaylist::Media(media) => (media, 0u64),
        ParsedHlsPlaylist::Master(master) => {
            let best = master
                .variants
                .first()
                .ok_or_else(|| HlsError::InvalidPlaylist("Empty master playlist".into()))?;
            let bw = best.average_bandwidth.unwrap_or(best.bandwidth);
            info!(
                "HLS master playlist auto-selected top variant ({}x{}, {} bps): {}",
                best.width.unwrap_or(0),
                best.height.unwrap_or(0),
                bw,
                best.url
            );
            let (var_url, var_body) =
                fetch_playlist_text(&network, &best.url, &custom_headers, &settings).await?;
            let media = parse_media_playlist(&var_url, &var_body)?;
            (media, bw)
        }
    };

    let mut jobs: Vec<HlsFetchJob> = Vec::with_capacity(
        media_playlist.segments.len() + usize::from(media_playlist.init_segment.is_some()),
    );

    if let Some(ref init) = media_playlist.init_segment {
        jobs.push(HlsFetchJob {
            seq: 0,
            url: init.url.clone(),
            byte_range: init.byte_range,
        });
    }
    for seg in &media_playlist.segments {
        let seq = jobs.len();
        jobs.push(HlsFetchJob {
            seq,
            url: seg.url.clone(),
            byte_range: seg.byte_range,
        });
    }

    let total_jobs = jobs.len();
    if total_jobs == 0 {
        return Err(HlsError::InvalidPlaylist(
            "HLS playlist has no downloadable segments".into(),
        ));
    }

    let estimated_bytes = if selected_bandwidth_bps > 0 && media_playlist.total_duration_secs > 0.0 {
        ((selected_bandwidth_bps as f64 * media_playlist.total_duration_secs) / 8.0) as u64
    } else {
        0
    };

    // Honor the user's full configured connections (1..=32): start directly at min(max_conns, 16)
    // and ramp smoothly up to max_conns (up to 32) on fast completions; floor at min(max_conns, 4).
    let max_workers = max_connections
        .clamp(1, MAX_CONNECTIONS)
        .min(total_jobs.min(MAX_CONNECTIONS as usize) as u8)
        .max(1);
    let initial_concurrency = (max_workers as usize).min(HLS_INITIAL_START_CAP).max(1);
    let min_concurrency = (max_workers as usize).min(HLS_MIN_CONCURRENCY_FLOOR).max(1);

    info!(
        "HLS playlist ready: {} segments (+init={}), duration={:.1}s, fmp4={}, multisocket_workers={initial_concurrency}..={max_workers} (floor={min_concurrency})",
        media_playlist.segments.len(),
        media_playlist.init_segment.is_some(),
        media_playlist.total_duration_secs,
        media_playlist.is_fmp4
    );
    progress.on_playlist_ready(total_jobs, estimated_bytes, max_workers);

    let aimd = AdaptiveConcurrency::new(initial_concurrency, min_concurrency, max_workers as usize);
    let use_http2_fallback = Arc::new(AtomicBool::new(false));
    let jobs_arc = Arc::new(jobs);

    // Shared work queue enabling non-blocking retry re-queuing (zero worker pinning on slow retries)
    let mut initial_queue: VecDeque<(usize, u32)> = VecDeque::with_capacity(total_jobs);
    for seq in 0..total_jobs {
        initial_queue.push_back((seq, 0));
    }
    let work_queue: Arc<Mutex<VecDeque<(usize, u32)>>> = Arc::new(Mutex::new(initial_queue));
    let remaining_unfinished = Arc::new(AtomicUsize::new(total_jobs));
    let fetched_segments = Arc::new(AtomicUsize::new(0));
    let (queue_wake_tx, queue_wake_rx) = watch::channel(0u64);

    let (next_write_tx, next_write_rx) = watch::channel(0usize);
    let total_written_bytes = Arc::new(AtomicU64::new(0));
    let (abort_tx, abort_rx) = watch::channel(false);

    // Writer drains immediately without blocking workers (out-of-order segments spill to temp spool
    // files once RAM staging exceeds 8 MiB -> zero head-of-line blocking!).
    let (tx, mut rx) = mpsc::channel::<(usize, u8, Vec<u8>)>(64);
    let (recycle_tx, recycle_rx) = mpsc::channel::<Vec<u8>>(64);
    let recycle_rx = Arc::new(tokio::sync::Mutex::new(recycle_rx));

    let writer_file = Arc::clone(&file_handle);
    let writer_total_bytes = Arc::clone(&total_written_bytes);
    let writer_progress = Arc::clone(&progress);
    let writer_abort_tx = abort_tx.clone();
    let writer_output_path = file_handle.path().to_string();

    let writer_handle = tokio::spawn(async move {
        let mut spool_guard = SpoolDirGuard::new_next_to(&writer_output_path);
        let mut pending: BTreeMap<usize, (u8, StagedSegment)> = BTreeMap::new();
        let mut ram_seqs: BTreeSet<usize> = BTreeSet::new();
        let mut ram_staged_bytes: usize = 0;

        let mut coalesce_buf: Vec<u8> = Vec::with_capacity(WRITE_COALESCE_BYTES);
        let mut spool_read_buf: Vec<u8> = vec![0u8; WRITE_COALESCE_BYTES];
        let mut disk_offset: u64 = 0;
        let mut logical_written: u64 = 0;
        let mut in_flight_crc32c: u32 = 0;
        let mut expected_seq: usize = 0;

        let flush_coalesced = |buf: &mut Vec<u8>, off: &mut u64| -> Result<(), HlsError> {
            if !buf.is_empty() {
                writer_file.pwrite_all(*off, buf)?;
                *off = off.saturating_add(buf.len() as u64);
                buf.clear();
            }
            Ok(())
        };

        let write_slice_coalesced = |data: &[u8],
                                     coalesce: &mut Vec<u8>,
                                     d_off: &mut u64,
                                     l_written: &mut u64,
                                     crc: &mut u32|
         -> Result<(), HlsError> {
            if data.is_empty() {
                return Ok(());
            }
            *crc = crc32c_buffer_fast(data, *crc);
            let seg_len = data.len();
            if coalesce.is_empty() && seg_len >= WRITE_COALESCE_BYTES {
                writer_file.pwrite_all(*d_off, data)?;
                *d_off = d_off.saturating_add(seg_len as u64);
            } else if coalesce.len().saturating_add(seg_len) >= WRITE_COALESCE_BYTES {
                flush_coalesced(coalesce, d_off)?;
                if seg_len >= WRITE_COALESCE_BYTES {
                    writer_file.pwrite_all(*d_off, data)?;
                    *d_off = d_off.saturating_add(seg_len as u64);
                } else {
                    coalesce.extend_from_slice(data);
                }
            } else {
                coalesce.extend_from_slice(data);
            }
            *l_written = l_written.saturating_add(seg_len as u64);
            writer_total_bytes.store(*l_written, Ordering::Relaxed);
            Ok(())
        };

        let commit_ready = |pending_map: &mut BTreeMap<usize, (u8, StagedSegment)>,
                            ram_set: &mut BTreeSet<usize>,
                            ram_bytes: &mut usize,
                            coalesce: &mut Vec<u8>,
                            read_scratch: &mut [u8],
                            d_off: &mut u64,
                            l_written: &mut u64,
                            crc: &mut u32,
                            exp_seq: &mut usize|
         -> Result<(), HlsError> {
            while let Some((w_idx, staged)) = pending_map.remove(exp_seq) {
                match staged {
                    StagedSegment::Ram(mut seg_buf) => {
                        ram_set.remove(exp_seq);
                        *ram_bytes = ram_bytes.saturating_sub(seg_buf.len());
                        write_slice_coalesced(&seg_buf, coalesce, d_off, l_written, crc)?;
                        if seg_buf.capacity() <= MAX_RECYCLED_BUF_CAP {
                            seg_buf.clear();
                            let _ = recycle_tx.try_send(seg_buf);
                        }
                    }
                    StagedSegment::SpoolFile(spool_path) => {
                        let mut f = std::fs::File::open(&spool_path).map_err(StorageError::Io)?;
                        loop {
                            let n = f.read(read_scratch).map_err(StorageError::Io)?;
                            if n == 0 {
                                break;
                            }
                            write_slice_coalesced(
                                &read_scratch[..n],
                                coalesce,
                                d_off,
                                l_written,
                                crc,
                            )?;
                        }
                        drop(f);
                        let _ = std::fs::remove_file(&spool_path);
                    }
                }
                *exp_seq += 1;
                let _ = next_write_tx.send(*exp_seq);
                writer_progress.on_segment_committed(w_idx, *exp_seq, total_jobs, *l_written);
            }
            Ok(())
        };

        while let Some((seq, worker_idx, mut data)) = rx.recv().await {
            if seq < expected_seq {
                if data.capacity() <= MAX_RECYCLED_BUF_CAP {
                    data.clear();
                    let _ = recycle_tx.try_send(data);
                }
                continue;
            }

            if seq == expected_seq {
                // Fast path: in-order segment commits directly without BTreeMap or spool overhead
                if let Err(err) = write_slice_coalesced(
                    &data,
                    &mut coalesce_buf,
                    &mut disk_offset,
                    &mut logical_written,
                    &mut in_flight_crc32c,
                ) {
                    let _ = writer_abort_tx.send(true);
                    return Err(err);
                }
                if data.capacity() <= MAX_RECYCLED_BUF_CAP {
                    data.clear();
                    let _ = recycle_tx.try_send(data);
                }
                expected_seq += 1;
                let _ = next_write_tx.send(expected_seq);
                writer_progress.on_segment_committed(
                    worker_idx,
                    expected_seq,
                    total_jobs,
                    logical_written,
                );

                if let Err(err) = commit_ready(
                    &mut pending,
                    &mut ram_seqs,
                    &mut ram_staged_bytes,
                    &mut coalesce_buf,
                    &mut spool_read_buf,
                    &mut disk_offset,
                    &mut logical_written,
                    &mut in_flight_crc32c,
                    &mut expected_seq,
                ) {
                    let _ = writer_abort_tx.send(true);
                    return Err(err);
                }
            } else {
                // Out-of-order segment: stage in RAM up to 8 MiB, spilling highest-seq segments
                // to temp spool files so low-seq segments stay hot in RAM and workers never stall.
                let data_len = data.len();
                pending.insert(seq, (worker_idx, StagedSegment::Ram(data)));
                ram_seqs.insert(seq);
                ram_staged_bytes = ram_staged_bytes.saturating_add(data_len);

                while ram_staged_bytes > HLS_MAX_RAM_STAGING_BYTES {
                    let Some(spill_seq) = ram_seqs.pop_last() else {
                        break;
                    };
                    if let Some((_, staged_slot)) = pending.get_mut(&spill_seq) {
                        let spool_path = match spool_guard.segment_path(spill_seq) {
                            Ok(p) => p,
                            Err(err) => {
                                let _ = writer_abort_tx.send(true);
                                return Err(err);
                            }
                        };
                        let prev = std::mem::replace(
                            staged_slot,
                            StagedSegment::SpoolFile(spool_path.clone()),
                        );
                        if let StagedSegment::Ram(mut ram_buf) = prev {
                            let spilled_len = ram_buf.len();
                            ram_staged_bytes = ram_staged_bytes.saturating_sub(spilled_len);
                            if let Err(io_err) = std::fs::write(&spool_path, &ram_buf) {
                                let _ = writer_abort_tx.send(true);
                                return Err(HlsError::Storage(StorageError::Io(io_err)));
                            }
                            if ram_buf.capacity() <= MAX_RECYCLED_BUF_CAP {
                                ram_buf.clear();
                                let _ = recycle_tx.try_send(ram_buf);
                            }
                        }
                    }
                }
            }
        }

        if expected_seq < total_jobs {
            commit_ready(
                &mut pending,
                &mut ram_seqs,
                &mut ram_staged_bytes,
                &mut coalesce_buf,
                &mut spool_read_buf,
                &mut disk_offset,
                &mut logical_written,
                &mut in_flight_crc32c,
                &mut expected_seq,
            )?;
        }

        flush_coalesced(&mut coalesce_buf, &mut disk_offset)?;
        writer_total_bytes.store(disk_offset, Ordering::Release);
        let _ = in_flight_crc32c;

        // `spool_guard` drops here and deletes the temporary spool directory cleanly
        Ok::<u64, HlsError>(disk_offset)
    });

    // Spawn parallel HLS segment workers using independent HTTP/1.1 TCP sockets
    let shared_error: Arc<Mutex<Option<HlsError>>> = Arc::new(Mutex::new(None));
    let mut worker_handles = Vec::with_capacity(max_workers as usize);

    for worker_idx in 0..max_workers {
        let w_network = Arc::clone(&network);
        let w_settings = settings.clone();
        let w_headers = custom_headers.clone();
        let w_jobs = Arc::clone(&jobs_arc);
        let w_aimd = Arc::clone(&aimd);
        let w_http2_fallback = Arc::clone(&use_http2_fallback);
        let w_queue = Arc::clone(&work_queue);
        let w_remaining = Arc::clone(&remaining_unfinished);
        let w_fetched = Arc::clone(&fetched_segments);
        let w_queue_wake_tx = queue_wake_tx.clone();
        let mut w_queue_wake_rx = queue_wake_rx.clone();
        let w_tx = tx.clone();
        let w_recycle_rx = Arc::clone(&recycle_rx);
        let w_progress = Arc::clone(&progress);
        let mut w_cancel = cancel_rx.clone();
        let mut w_abort = abort_rx.clone();
        let w_abort_tx = abort_tx.clone();
        let w_err_slot = Arc::clone(&shared_error);

        worker_handles.push(tokio::spawn(async move {
            let mut local_buf: Option<Vec<u8>> = None;

            loop {
                if *w_cancel.borrow() || *w_abort.borrow() {
                    w_progress.on_worker_status(worker_idx, SegmentStatus::Idle, None);
                    return;
                }

                // Wait until ready work exists (or all segments finished) BEFORE taking a permit
                loop {
                    let _ = w_queue_wake_rx.borrow_and_update();
                    if *w_cancel.borrow() || *w_abort.borrow() {
                        w_progress.on_worker_status(worker_idx, SegmentStatus::Idle, None);
                        return;
                    }
                    if !w_queue.lock().is_empty() {
                        break;
                    }
                    if w_remaining.load(Ordering::Acquire) == 0 {
                        w_progress.on_worker_status(worker_idx, SegmentStatus::Completed, None);
                        return;
                    }
                    w_progress.on_worker_status(worker_idx, SegmentStatus::Idle, None);
                    tokio::select! {
                        res = w_queue_wake_rx.changed() => {
                            if res.is_err() {
                                w_progress.on_worker_status(worker_idx, SegmentStatus::Completed, None);
                                return;
                            }
                        }
                        _ = w_cancel.changed() => {
                            w_progress.on_worker_status(worker_idx, SegmentStatus::Idle, None);
                            return;
                        }
                        _ = w_abort.changed() => {
                            w_progress.on_worker_status(worker_idx, SegmentStatus::Idle, None);
                            return;
                        }
                    }
                }

                let Some(permit) = w_aimd.acquire(&mut w_cancel, &mut w_abort).await else {
                    w_progress.on_worker_status(worker_idx, SegmentStatus::Idle, None);
                    return;
                };

                let Some((seq, attempt)) = w_queue.lock().pop_front() else {
                    drop(permit);
                    continue;
                };

                let job = &w_jobs[seq];
                w_progress.on_worker_status(worker_idx, SegmentStatus::Connecting, None);

                let mut scratch = local_buf.take().unwrap_or_else(|| {
                    w_recycle_rx
                        .try_lock()
                        .ok()
                        .and_then(|mut g| g.try_recv().ok())
                        .unwrap_or_else(|| Vec::with_capacity(256 * 1024))
                });

                let started = Instant::now();
                let attempt_res = fetch_hls_segment_once(
                    &w_network,
                    &w_settings,
                    &w_headers,
                    job,
                    attempt,
                    worker_idx,
                    w_http2_fallback.load(Ordering::Acquire),
                    &mut scratch,
                    &w_progress,
                    &mut w_cancel,
                    &mut w_abort,
                )
                .await;
                let elapsed = started.elapsed();

                // Drop concurrency permit immediately after network transfer finishes
                drop(permit);

                match attempt_res {
                    Ok(()) => {
                        w_aimd.on_fast_success(elapsed);
                        let done_count = w_fetched.fetch_add(1, Ordering::AcqRel) + 1;
                        w_progress.on_segment_fetched(worker_idx, done_count, total_jobs);

                        if w_tx.send((seq, worker_idx, scratch)).await.is_err() {
                            return;
                        }
                        let prev_rem = w_remaining.fetch_sub(1, Ordering::AcqRel);
                        if prev_rem <= 1 {
                            let _ = w_queue_wake_tx.send_modify(|v| *v = v.wrapping_add(1));
                        }
                    }
                    Err(SegmentAttemptError::Cancelled { bytes_counted }) => {
                        if bytes_counted > 0 {
                            w_progress.on_worker_bytes_rollback(worker_idx, bytes_counted);
                        }
                        w_progress.on_worker_status(worker_idx, SegmentStatus::Idle, None);
                        return;
                    }
                    Err(SegmentAttemptError::Retryable {
                        err,
                        rate_limit_status,
                        force_http2_fallback,
                        bytes_counted,
                    }) => {
                        if force_http2_fallback {
                            w_http2_fallback.store(true, Ordering::Release);
                        }
                        // Reuse scratch allocation on next iteration
                        if scratch.capacity() <= MAX_RECYCLED_BUF_CAP {
                            scratch.clear();
                            local_buf = Some(scratch);
                        }
                        if bytes_counted > 0 {
                            w_progress.on_worker_bytes_rollback(worker_idx, bytes_counted);
                        }
                        let err_str = err.to_string();
                        // ONLY reduce concurrency on explicit server rate-limiting (HTTP 429/503/509)
                        if let Some(code) = rate_limit_status {
                            w_aimd.on_explicit_rate_limit(code);
                        }
                        let next_attempt = attempt + 1;
                        warn!(
                            "HLS worker {} segment #{} attempt {}/{} failed: {}",
                            worker_idx, seq, next_attempt, MAX_SEGMENT_RETRIES, err_str
                        );
                        w_progress.on_worker_retry(worker_idx, &err_str);

                        if next_attempt > MAX_SEGMENT_RETRIES {
                            w_progress.on_worker_status(
                                worker_idx,
                                SegmentStatus::Idle,
                                Some(err_str),
                            );
                            {
                                let mut guard = w_err_slot.lock();
                                if guard.is_none() {
                                    *guard = Some(err);
                                }
                            }
                            let _ = w_abort_tx.send(true);
                            let _ = w_queue_wake_tx.send_modify(|v| *v = v.wrapping_add(1));
                            return;
                        }

                        // Non-blocking retry timer: releases this worker immediately to fetch other segments
                        let backoff_ms = retry_backoff_ms(attempt);
                        let r_queue = Arc::clone(&w_queue);
                        let r_wake_tx = w_queue_wake_tx.clone();
                        let mut r_cancel = w_cancel.clone();
                        let mut r_abort = w_abort.clone();
                        tokio::spawn(async move {
                            tokio::select! {
                                _ = r_cancel.changed() => return,
                                _ = r_abort.changed() => return,
                                _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                            }
                            if *r_cancel.borrow() || *r_abort.borrow() {
                                return;
                            }
                            {
                                let mut q = r_queue.lock();
                                // Prioritize stalled earlier segments ahead of newer ones
                                q.push_front((seq, next_attempt));
                            }
                            let _ = r_wake_tx.send_modify(|v| *v = v.wrapping_add(1));
                        });
                    }
                    Err(SegmentAttemptError::Fatal { err, bytes_counted }) => {
                        if bytes_counted > 0 {
                            w_progress.on_worker_bytes_rollback(worker_idx, bytes_counted);
                        }
                        let msg = err.to_string();
                        w_progress.on_worker_status(worker_idx, SegmentStatus::Idle, Some(msg));
                        {
                            let mut guard = w_err_slot.lock();
                            if guard.is_none() {
                                *guard = Some(err);
                            }
                        }
                        let _ = w_abort_tx.send(true);
                        let _ = w_queue_wake_tx.send_modify(|v| *v = v.wrapping_add(1));
                        return;
                    }
                }
            }
        }));
    }

    // Drop our sender clone so writer exits cleanly once all workers finish
    drop(tx);

    for h in worker_handles {
        let _ = h.await;
    }

    let writer_res = match writer_handle.await {
        Ok(res) => res,
        Err(join_err) => Err(HlsError::InvalidPlaylist(format!(
            "HLS writer task failed: {join_err}"
        ))),
    };

    if *abort_rx.borrow() {
        if let Some(err) = shared_error.lock().take() {
            return Err(err);
        }
    }

    let bytes_written = writer_res?;
    if let Some(err) = shared_error.lock().take() {
        return Err(err);
    }

    let final_seq = *next_write_rx.borrow();
    if final_seq < total_jobs {
        return Err(HlsError::Cancelled);
    }

    info!(
        "HLS download complete: {} segments, {} bytes written",
        total_jobs, bytes_written
    );

    Ok(HlsDownloadSummary {
        total_bytes_written: bytes_written,
        segments_downloaded: total_jobs,
        is_fmp4: media_playlist.is_fmp4,
        duration_secs: media_playlist.total_duration_secs,
    })
}

#[allow(clippy::too_many_arguments)]
async fn fetch_hls_segment_once(
    network: &NetworkManager,
    settings: &AppSettings,
    custom_headers: &HashMap<String, String>,
    job: &HlsFetchJob,
    attempt: u32,
    worker_idx: u8,
    use_http2_fallback: bool,
    scratch_buf: &mut Vec<u8>,
    progress: &Arc<dyn HlsProgressSink>,
    cancel_rx: &mut watch::Receiver<bool>,
    abort_rx: &mut watch::Receiver<bool>,
) -> Result<(), SegmentAttemptError> {
    if *cancel_rx.borrow() || *abort_rx.borrow() {
        return Err(SegmentAttemptError::Cancelled { bytes_counted: 0 });
    }

    let range_spec = job.byte_range.map(|br| {
        let end = br.offset.saturating_add(br.length).saturating_sub(1);
        format!("bytes={}-{end}", br.offset)
    });

    let is_googlevideo = Url::parse(&job.url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .map(|h| h == "googlevideo.com" || h.ends_with(".googlevideo.com"))
        .unwrap_or(false);

    // Primary path for non-YouTube HLS (e.g. Vidara): True Multi-Socket HTTP/1.1 client so every
    // worker opens an independent TCP socket; retries use zero-pool fresh TCP connection.
    // YouTube/googlevideo.com HLS segments ALWAYS use HTTP/2+ (`client_for_url`) with clean
    // sanitized headers to preserve mobile/Safari TLS & HTTP/2 parity and avoid 403s.
    let client = if is_googlevideo || use_http2_fallback {
        network.client_for_url(&job.url)
    } else if attempt > 0 {
        network.fresh_single_socket_client(&job.url)
    } else {
        network.multisocket_http1_client(&job.url)
    }
    .map_err(|err| SegmentAttemptError::Fatal {
        err: HlsError::Network(err),
        bytes_counted: 0,
    })?;

    let headers = if is_googlevideo {
        let mut hmap = reqwest::header::HeaderMap::new();
        for (k, v) in custom_headers {
            let kl = k.trim().to_ascii_lowercase();
            let vt = v.trim();
            if kl.is_empty() || vt.is_empty() || kl == "range" {
                continue;
            }
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(kl.as_bytes()),
                HeaderValue::from_str(vt),
            ) {
                hmap.insert(name, val);
            }
        }
        if let Some(ref range_val) = range_spec {
            if let Ok(val) = HeaderValue::from_str(range_val) {
                hmap.insert(reqwest::header::RANGE, val);
            }
        }
        if !hmap.contains_key(reqwest::header::ACCEPT) {
            hmap.insert(reqwest::header::ACCEPT, HeaderValue::from_static("*/*"));
        }
        hmap.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        hmap
    } else {
        let mut hmap = network.build_request_headers(
            &job.url,
            settings,
            custom_headers,
            range_spec.as_deref(),
        );
        hmap.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        if attempt > 0 && !use_http2_fallback {
            hmap.insert(CONNECTION, HeaderValue::from_static("close"));
        }
        hmap
    };

    let connect_timeout_secs = if settings.orbot_enabled {
        40
    } else {
        HLS_CONNECT_TIMEOUT_SECS
    };
    let send_fut = client.get(&job.url).headers(headers).send();
    let resp_res = tokio::select! {
        _ = cancel_rx.changed() => return Err(SegmentAttemptError::Cancelled { bytes_counted: 0 }),
        _ = abort_rx.changed() => return Err(SegmentAttemptError::Cancelled { bytes_counted: 0 }),
        r = tokio::time::timeout(Duration::from_secs(connect_timeout_secs), send_fut) => r,
    };

    let mut resp = match resp_res {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => {
            return Err(SegmentAttemptError::Retryable {
                err: HlsError::Http(err),
                rate_limit_status: None,
                force_http2_fallback: false,
                bytes_counted: 0,
            });
        }
        Err(_) => {
            // Never slash concurrency on transient connect timeout — retry on a fresh TCP socket
            return Err(SegmentAttemptError::Retryable {
                err: HlsError::InvalidPlaylist(format!(
                    "Connect timeout ({connect_timeout_secs}s) on segment #{}",
                    job.seq
                )),
                rate_limit_status: None,
                force_http2_fallback: false,
                bytes_counted: 0,
            });
        }
    };

    let status = resp.status();
    if !status.is_success() {
        let code = status.as_u16();
        // If server explicitly refuses HTTP/1.1, switch seamlessly to HTTP/2 + HTTP/3 client
        if !use_http2_fallback && matches!(code, 426 | 505) {
            return Err(SegmentAttemptError::Retryable {
                err: HlsError::HttpStatus(code),
                rate_limit_status: None,
                force_http2_fallback: true,
                bytes_counted: 0,
            });
        }
        // Fail fast on permanent client errors after 1 transient edge retry
        if (code == 403 || code == 404 || code == 410) && attempt >= 1 {
            return Err(SegmentAttemptError::Fatal {
                err: HlsError::HttpStatus(code),
                bytes_counted: 0,
            });
        }
        let rate_limit = if matches!(code, 429 | 503 | 509) {
            Some(code)
        } else {
            None
        };
        return Err(SegmentAttemptError::Retryable {
            err: HlsError::HttpStatus(code),
            rate_limit_status: rate_limit,
            force_http2_fallback: false,
            bytes_counted: 0,
        });
    }

    progress.on_worker_status(worker_idx, SegmentStatus::Active, None);
    scratch_buf.clear();
    if let Some(cl) = resp.content_length() {
        let target_cap = cl.min(16 * 1024 * 1024) as usize;
        if scratch_buf.capacity() < target_cap {
            scratch_buf.reserve(target_cap - scratch_buf.len());
        }
    }

    let idle_timeout_secs = if settings.orbot_enabled {
        40
    } else {
        HLS_CHUNK_IDLE_TIMEOUT_SECS
    };
    let mut bytes_counted: u64 = 0;

    loop {
        let next_chunk = tokio::select! {
            _ = cancel_rx.changed() => {
                return Err(SegmentAttemptError::Cancelled { bytes_counted });
            }
            _ = abort_rx.changed() => {
                return Err(SegmentAttemptError::Cancelled { bytes_counted });
            }
            c = tokio::time::timeout(
                Duration::from_secs(idle_timeout_secs),
                resp.chunk(),
            ) => c,
        };

        match next_chunk {
            Ok(Ok(Some(chunk))) => {
                if chunk.is_empty() {
                    continue;
                }
                let n = chunk.len() as u64;
                bytes_counted = bytes_counted.saturating_add(n);
                if bytes_counted > MAX_SINGLE_SEGMENT_BYTES {
                    return Err(SegmentAttemptError::Fatal {
                        err: HlsError::InvalidPlaylist(format!(
                            "HLS segment #{} exceeded 128 MiB safety limit",
                            job.seq
                        )),
                        bytes_counted,
                    });
                }
                scratch_buf.extend_from_slice(&chunk);
                progress.on_worker_bytes(worker_idx, n);
            }
            Ok(Ok(None)) => return Ok(()),
            Ok(Err(err)) => {
                return Err(SegmentAttemptError::Retryable {
                    err: HlsError::Http(err),
                    rate_limit_status: None,
                    force_http2_fallback: false,
                    bytes_counted,
                });
            }
            Err(_) => {
                // 15-second idle timeout (40s on Orbot): drop stalled socket & retry on a fresh
                // TCP socket WITHOUT slashing concurrency so jitter never triggers a death spiral.
                return Err(SegmentAttemptError::Retryable {
                    err: HlsError::InvalidPlaylist(format!(
                        "Idle stall timeout ({idle_timeout_secs}s) reading segment #{}",
                        job.seq
                    )),
                    rate_limit_status: None,
                    force_http2_fallback: false,
                    bytes_counted,
                });
            }
        }
    }
}
