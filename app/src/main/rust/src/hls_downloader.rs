use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use log::{info, warn};
use parking_lot::Mutex;
use reqwest::header::CONTENT_TYPE;
use thiserror::Error;
use tokio::sync::{mpsc, watch};
use url::Url;

use crate::models::{AppSettings, SegmentStatus};
use crate::network::{NetworkError, NetworkManager};
use crate::storage::{crc32c_buffer_fast, NativeFileHandle, StorageError};

const MAX_PLAYLIST_BYTES: usize = 4 * 1024 * 1024;
const MAX_SEGMENT_RETRIES: u32 = 6;
const PLAYLIST_TIMEOUT_SECS: u64 = 20;
const SEGMENT_TIMEOUT_SECS: u64 = 30;
const WRITE_COALESCE_BYTES: usize = 128 * 1024; // 128 KiB write-coalescing buffer
const MAX_RECYCLED_BUF_CAP: usize = 2 * 1024 * 1024; // Cap recycled segment Vec at 2 MiB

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
    pub total_duration_secs: f64,
    pub is_fmp4: bool,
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
    fn on_worker_retry(&self, worker_idx: u8, err: &str);
    fn on_segment_committed(&self, worker_idx: u8, committed_segments: usize, total_segments: usize, total_written_bytes: u64);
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
        || (lower.contains("/hls/") && (lower.contains("master") || lower.contains("playlist") || lower.contains("index")))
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

/// Fetches an HLS playlist body via `NetworkManager` (honoring Orbot `socks5h` & captured headers).
async fn fetch_playlist_text(
    network: &NetworkManager,
    url_str: &str,
    custom_headers: &HashMap<String, String>,
    settings: &AppSettings,
) -> Result<(Url, String), HlsError> {
    let parsed_req_url =
        Url::parse(url_str.trim()).map_err(|e| HlsError::InvalidUrl(e.to_string()))?;
    ensure_http_url(&parsed_req_url)?;

    let client = network.client_for_url(parsed_req_url.as_str())?;
    let headers = network.build_request_headers(
        parsed_req_url.as_str(),
        settings,
        custom_headers,
        None,
    );

    let resp = tokio::time::timeout(
        Duration::from_secs(PLAYLIST_TIMEOUT_SECS),
        client.get(parsed_req_url.as_str()).headers(headers).send(),
    )
    .await
    .map_err(|_| HlsError::InvalidPlaylist("Timed out fetching HLS playlist".into()))??;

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

    // Stream with hard cap so huge non-playlist responses never blow up memory
    let mut buf: Vec<u8> = Vec::with_capacity(16 * 1024);
    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res?;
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
            // Probe the first variant's media playlist to discover duration, fMP4 vs TS, and DRM
            let mut duration_secs = 0.0f64;
            let mut is_fmp4 = false;
            if let Some(first) = master.variants.first() {
                match fetch_playlist_text(network, &first.url, custom_headers, settings).await {
                    Ok((var_url, var_text)) => {
                        match parse_media_playlist(&var_url, &var_text) {
                            Ok(media) => {
                                duration_secs = media.total_duration_secs;
                                is_fmp4 = media.is_fmp4;
                            }
                            Err(HlsError::DrmUnsupported) => return Err(HlsError::DrmUnsupported),
                            Err(err) => {
                                warn!("Optional media playlist probe failed for {}: {err}", first.url);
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
                total_duration_secs: duration_secs,
                is_fmp4,
            })
        }
        ParsedHlsPlaylist::Media(media) => {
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
                total_duration_secs: media.total_duration_secs,
                is_fmp4: media.is_fmp4,
            })
        }
    }
}

#[derive(Debug, Clone)]
struct HlsFetchJob {
    seq: usize,
    url: String,
    byte_range: Option<HlsByteRange>,
}

/// Downloads an unencrypted HLS stream in parallel (1..=32 connections) directly into `file_handle`
/// in exact sequential order with bounded memory and zero external `ffmpeg` dependency.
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

    let mut jobs: Vec<HlsFetchJob> =
        Vec::with_capacity(media_playlist.segments.len() + usize::from(media_playlist.init_segment.is_some()));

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

    let worker_count = max_connections
        .clamp(1, 32)
        .min(total_jobs.min(32) as u8)
        .max(1);

    info!(
        "HLS playlist ready: {} segments (+init={}), duration={:.1}s, fmp4={}, workers={}",
        media_playlist.segments.len(),
        media_playlist.init_segment.is_some(),
        media_playlist.total_duration_secs,
        media_playlist.is_fmp4,
        worker_count
    );
    progress.on_playlist_ready(total_jobs, estimated_bytes, worker_count);

    // Bounded sliding window prevents OOM while remaining 100% deadlock-free and race-free
    // via a level-triggered watch::channel tracking committed sequence progress.
    let window_size = ((worker_count as usize) * 2).max(8);
    let jobs_arc = Arc::new(jobs);
    let next_job_idx = Arc::new(AtomicUsize::new(0));
    let (next_write_tx, next_write_rx) = watch::channel(0usize);
    let total_written_bytes = Arc::new(AtomicU64::new(0));

    let (tx, mut rx) = mpsc::channel::<(usize, u8, Vec<u8>)>(window_size + 4);
    let (recycle_tx, recycle_rx) = mpsc::channel::<Vec<u8>>(window_size + 4);
    let recycle_rx = Arc::new(tokio::sync::Mutex::new(recycle_rx));
    let (abort_tx, abort_rx) = watch::channel(false);

    // Ordered sequential disk writer task with reusable 128 KiB write-coalescing buffer
    // and in-flight hardware CRC32C tracking to minimize pwrite64 syscalls.
    let writer_file = Arc::clone(&file_handle);
    let writer_total_bytes = Arc::clone(&total_written_bytes);
    let writer_progress = Arc::clone(&progress);
    let writer_abort_tx = abort_tx.clone();

    let writer_handle = tokio::spawn(async move {
        let mut pending: BTreeMap<usize, (u8, Vec<u8>)> = BTreeMap::new();
        let mut coalesce_buf: Vec<u8> = Vec::with_capacity(WRITE_COALESCE_BYTES);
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

        let commit_ready = |pending_map: &mut BTreeMap<usize, (u8, Vec<u8>)>,
                            coalesce: &mut Vec<u8>,
                            d_off: &mut u64,
                            l_written: &mut u64,
                            crc: &mut u32,
                            exp_seq: &mut usize|
         -> Result<(), HlsError> {
            while let Some((w_idx, mut seg_buf)) = pending_map.remove(exp_seq) {
                if !seg_buf.is_empty() {
                    *crc = crc32c_buffer_fast(&seg_buf, *crc);
                    let seg_len = seg_buf.len();
                    if coalesce.is_empty() && seg_len >= WRITE_COALESCE_BYTES {
                        writer_file.pwrite_all(*d_off, &seg_buf)?;
                        *d_off = d_off.saturating_add(seg_len as u64);
                    } else if coalesce.len().saturating_add(seg_len) >= WRITE_COALESCE_BYTES {
                        flush_coalesced(coalesce, d_off)?;
                        if seg_len >= WRITE_COALESCE_BYTES {
                            writer_file.pwrite_all(*d_off, &seg_buf)?;
                            *d_off = d_off.saturating_add(seg_len as u64);
                        } else {
                            coalesce.extend_from_slice(&seg_buf);
                        }
                    } else {
                        coalesce.extend_from_slice(&seg_buf);
                    }
                    *l_written = l_written.saturating_add(seg_len as u64);
                    writer_total_bytes.store(*l_written, Ordering::Relaxed);
                }
                if seg_buf.capacity() <= MAX_RECYCLED_BUF_CAP {
                    seg_buf.clear();
                    let _ = recycle_tx.try_send(seg_buf);
                }
                *exp_seq += 1;
                let _ = next_write_tx.send(*exp_seq);
                writer_progress.on_segment_committed(w_idx, *exp_seq, total_jobs, *l_written);
            }
            Ok(())
        };

        while let Some((seq, worker_idx, data)) = rx.recv().await {
            pending.insert(seq, (worker_idx, data));
            if let Err(err) = commit_ready(
                &mut pending,
                &mut coalesce_buf,
                &mut disk_offset,
                &mut logical_written,
                &mut in_flight_crc32c,
                &mut expected_seq,
            ) {
                let _ = writer_abort_tx.send(true);
                return Err(err);
            }
        }

        if expected_seq < total_jobs {
            commit_ready(
                &mut pending,
                &mut coalesce_buf,
                &mut disk_offset,
                &mut logical_written,
                &mut in_flight_crc32c,
                &mut expected_seq,
            )?;
        }

        flush_coalesced(&mut coalesce_buf, &mut disk_offset)?;
        writer_total_bytes.store(disk_offset, Ordering::Release);
        let _ = in_flight_crc32c;

        Ok::<u64, HlsError>(disk_offset)
    });

    // Spawn parallel segment workers with recycled buffers to avoid per-segment heap churn
    let shared_error: Arc<Mutex<Option<HlsError>>> = Arc::new(Mutex::new(None));
    let mut worker_handles = Vec::with_capacity(worker_count as usize);

    for worker_idx in 0..worker_count {
        let w_network = Arc::clone(&network);
        let w_settings = settings.clone();
        let w_headers = custom_headers.clone();
        let w_jobs = Arc::clone(&jobs_arc);
        let w_next_job = Arc::clone(&next_job_idx);
        let mut w_write_rx = next_write_rx.clone();
        let w_tx = tx.clone();
        let w_recycle_rx = Arc::clone(&recycle_rx);
        let w_progress = Arc::clone(&progress);
        let mut w_cancel = cancel_rx.clone();
        let mut w_abort = abort_rx.clone();
        let w_abort_tx = abort_tx.clone();
        let w_err_slot = Arc::clone(&shared_error);

        worker_handles.push(tokio::spawn(async move {
            loop {
                if *w_cancel.borrow() || *w_abort.borrow() {
                    w_progress.on_worker_status(worker_idx, SegmentStatus::Idle, None);
                    return;
                }

                let seq = w_next_job.fetch_add(1, Ordering::AcqRel);
                if seq >= w_jobs.len() {
                    w_progress.on_worker_status(worker_idx, SegmentStatus::Completed, None);
                    return;
                }

                // Level-triggered sliding-window backpressure (zero lost-wakeup race)
                let window_open = tokio::select! {
                    r = w_write_rx.wait_for(|committed| seq < committed.saturating_add(window_size)) => r.is_ok(),
                    _ = w_cancel.changed() => false,
                    _ = w_abort.changed() => false,
                };
                if !window_open || *w_cancel.borrow() || *w_abort.borrow() {
                    w_progress.on_worker_status(worker_idx, SegmentStatus::Idle, None);
                    return;
                }

                let job = &w_jobs[seq];
                w_progress.on_worker_status(worker_idx, SegmentStatus::Connecting, None);

                let recycled_buf = {
                    let mut guard = w_recycle_rx.lock().await;
                    guard.try_recv().ok()
                };

                let fetch_res = fetch_hls_segment_with_retries(
                    &w_network,
                    &w_settings,
                    &w_headers,
                    job,
                    worker_idx,
                    recycled_buf,
                    &w_progress,
                    &mut w_cancel,
                    &mut w_abort,
                )
                .await;

                match fetch_res {
                    Ok(bytes) => {
                        if w_tx.send((seq, worker_idx, bytes)).await.is_err() {
                            return;
                        }
                    }
                    Err(HlsError::Cancelled) => {
                        w_progress.on_worker_status(worker_idx, SegmentStatus::Idle, None);
                        return;
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        w_progress.on_worker_status(
                            worker_idx,
                            SegmentStatus::Idle,
                            Some(msg),
                        );
                        {
                            let mut guard = w_err_slot.lock();
                            if guard.is_none() {
                                *guard = Some(err);
                            }
                        }
                        let _ = w_abort_tx.send(true);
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
async fn fetch_hls_segment_with_retries(
    network: &NetworkManager,
    settings: &AppSettings,
    custom_headers: &HashMap<String, String>,
    job: &HlsFetchJob,
    worker_idx: u8,
    recycled_buf: Option<Vec<u8>>,
    progress: &Arc<dyn HlsProgressSink>,
    cancel_rx: &mut watch::Receiver<bool>,
    abort_rx: &mut watch::Receiver<bool>,
) -> Result<Vec<u8>, HlsError> {
    let range_spec = job.byte_range.map(|br| {
        let end = br.offset.saturating_add(br.length).saturating_sub(1);
        format!("bytes={}-{end}", br.offset)
    });

    let mut scratch_buf = recycled_buf.unwrap_or_else(|| Vec::with_capacity(256 * 1024));
    let mut attempt: u32 = 0;
    loop {
        if *cancel_rx.borrow() || *abort_rx.borrow() {
            return Err(HlsError::Cancelled);
        }

        let client = network.client_for_url(&job.url)?;
        let headers = network.build_request_headers(
            &job.url,
            settings,
            custom_headers,
            range_spec.as_deref(),
        );

        let send_fut = client.get(&job.url).headers(headers).send();
        let resp_res = tokio::select! {
            _ = cancel_rx.changed() => return Err(HlsError::Cancelled),
            _ = abort_rx.changed() => return Err(HlsError::Cancelled),
            r = tokio::time::timeout(Duration::from_secs(SEGMENT_TIMEOUT_SECS), send_fut) => r,
        };

        let attempt_res: Result<(), HlsError> = match resp_res {
            Ok(Ok(resp)) => {
                let status = resp.status();
                if !status.is_success() {
                    if status.as_u16() == 403 || status.as_u16() == 404 || status.as_u16() == 410 {
                        // Fail fast on permanent client errors after 1 retry in case of transient CDN edge
                        if attempt >= 1 {
                            return Err(HlsError::HttpStatus(status.as_u16()));
                        }
                    }
                    Err(HlsError::HttpStatus(status.as_u16()))
                } else {
                    progress.on_worker_status(worker_idx, SegmentStatus::Active, None);
                    scratch_buf.clear();
                    if let Some(cl) = resp.content_length() {
                        let target_cap = cl.min(16 * 1024 * 1024) as usize;
                        if scratch_buf.capacity() < target_cap {
                            scratch_buf.reserve(target_cap - scratch_buf.len());
                        }
                    }
                    let mut stream = resp.bytes_stream();
                    let mut stream_err: Option<HlsError> = None;

                    loop {
                        let next_chunk = tokio::select! {
                            _ = cancel_rx.changed() => {
                                stream_err = Some(HlsError::Cancelled);
                                break;
                            }
                            _ = abort_rx.changed() => {
                                stream_err = Some(HlsError::Cancelled);
                                break;
                            }
                            c = tokio::time::timeout(Duration::from_secs(SEGMENT_TIMEOUT_SECS), stream.next()) => c,
                        };
                        match next_chunk {
                            Ok(Some(Ok(chunk))) => {
                                let n = chunk.len() as u64;
                                scratch_buf.extend_from_slice(&chunk);
                                progress.on_worker_bytes(worker_idx, n);
                            }
                            Ok(Some(Err(err))) => {
                                stream_err = Some(HlsError::Http(err));
                                break;
                            }
                            Ok(None) => break,
                            Err(_) => {
                                stream_err = Some(HlsError::InvalidPlaylist(
                                    "Timed out reading HLS segment".into(),
                                ));
                                break;
                            }
                        }
                    }

                    match stream_err {
                        Some(err) => Err(err),
                        None => Ok(()),
                    }
                }
            }
            Ok(Err(err)) => Err(HlsError::Http(err)),
            Err(_) => Err(HlsError::InvalidPlaylist(
                "Timed out connecting to HLS segment".into(),
            )),
        };

        match attempt_res {
            Ok(()) => return Ok(scratch_buf),
            Err(HlsError::Cancelled) => return Err(HlsError::Cancelled),
            Err(err) => {
                attempt += 1;
                let err_str = err.to_string();
                warn!(
                    "HLS worker {} segment #{} attempt {}/{} failed: {}",
                    worker_idx, job.seq, attempt, MAX_SEGMENT_RETRIES, err_str
                );
                progress.on_worker_retry(worker_idx, &err_str);
                if attempt > MAX_SEGMENT_RETRIES {
                    return Err(err);
                }
                let backoff_ms = (250u64 << attempt.min(5)).min(8_000);
                tokio::select! {
                    _ = cancel_rx.changed() => return Err(HlsError::Cancelled),
                    _ = abort_rx.changed() => return Err(HlsError::Cancelled),
                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                }
            }
        }
    }
}
