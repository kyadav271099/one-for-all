use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use futures_util::future::join_all;
use log::{info, warn};
use regex::Regex;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, USER_AGENT};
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
const MEDIA_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_MEDIA_CACHE_ENTRIES: usize = 64;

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

struct CachedMediaEntry {
    result: MediaFetchResult,
    cached_at: Instant,
}

struct CachedHlsEntry {
    outcome: SingleProbeOutcome,
    cached_at: Instant,
}

struct InflightGuard<'a> {
    inflight: &'a DashMap<String, watch::Receiver<bool>>,
    key: String,
    tx: watch::Sender<bool>,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.inflight.remove(&self.key);
        let _ = self.tx.send(true);
    }
}

struct InnerTubeClientProfile {
    name: &'static str,
    version: &'static str,
    client_header_id: &'static str,
    user_agent: &'static str,
    include_third_party_embed: bool,
    extra_client_fields: fn() -> Value,
}

/// InnerTube client fallback order tuned for zero `LOGIN_REQUIRED` churn:
/// 1. `IOS` (reliable high-res adaptive streams + HLS/progressive without sign-in)
/// 2. `TV_EMBEDDED` (`TVHTML5_SIMPLY_EMBEDDED_PLAYER`, strong fallback for age/bot checks)
/// 3. `WEB`
/// 4. `ANDROID_VR` (last-resort fallback)
const INNERTUBE_PROFILES: &[InnerTubeClientProfile] = &[
    InnerTubeClientProfile {
        name: "IOS",
        version: "20.10.4",
        client_header_id: "5",
        user_agent: "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
        include_third_party_embed: false,
        extra_client_fields: || {
            json!({
                "deviceMake": "Apple",
                "deviceModel": "iPhone16,2",
                "osName": "iPhone",
                "osVersion": "18.3.2.22D82",
                "hl": "en",
                "gl": "US"
            })
        },
    },
    InnerTubeClientProfile {
        name: "TVHTML5_SIMPLY_EMBEDDED_PLAYER",
        version: "2.0",
        client_header_id: "85",
        user_agent: "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version",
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
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36",
        include_third_party_embed: false,
        extra_client_fields: || {
            json!({
                "hl": "en",
                "gl": "US"
            })
        },
    },
    InnerTubeClientProfile {
        name: "ANDROID_VR",
        version: "1.61.48",
        client_header_id: "28",
        user_agent: "com.google.android.apps.youtube.vr.oculus/1.61.48 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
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
];

/// Native Rust port of Flow / NewPipeExtractor's direct YouTube InnerTube extraction pipeline
/// with 10-minute result caching, in-flight request deduplication, native HLS master playlist
/// quality expansion, captured request headers, and C++20 `yt-dlp`/`ffmpeg` support.
pub struct MediaFetcher {
    network: Arc<NetworkManager>,
    tools_dir: PathBuf,
    cache: DashMap<String, CachedMediaEntry>,
    hls_probe_cache: DashMap<String, CachedHlsEntry>,
    inflight: DashMap<String, watch::Receiver<bool>>,
}

impl MediaFetcher {
    pub fn new(network: Arc<NetworkManager>, tools_dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            network,
            tools_dir: tools_dir.to_path_buf(),
            cache: DashMap::new(),
            hls_probe_cache: DashMap::new(),
            inflight: DashMap::new(),
        })
    }

    pub fn has_ffmpeg_binary(&self) -> bool {
        self.tools_dir.join("ffmpeg").is_file()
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
        // Evict expired entries if cache grows above soft cap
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
        let cache_key = build_cache_key(trimmed, yt_video_id.as_deref(), sniffed_entries);

        // 1. Fast path: 10-minute in-memory cache hit
        if let Some(cached) = self.get_cached(&cache_key) {
            info!("MediaFetcher cache hit for {cache_key}");
            return cached;
        }

        // 2. Race-free in-flight coalescing via level-triggered watch::channel
        loop {
            if let Some(mut existing_rx) = self.inflight.get(&cache_key).map(|e| e.value().clone())
            {
                info!("MediaFetcher coalescing duplicate in-flight request for {cache_key}");
                let _ = existing_rx.wait_for(|done| *done).await;
                if let Some(cached) = self.get_cached(&cache_key) {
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
                let _guard = InflightGuard {
                    inflight: &self.inflight,
                    key: cache_key.clone(),
                    tx,
                };
                let result = self
                    .fetch_media_formats_uncached(
                        trimmed,
                        yt_video_id.as_deref(),
                        sniffed_entries,
                        settings,
                    )
                    .await;
                self.put_cached(cache_key, result.clone());
                return result;
            }
        }
    }

    async fn fetch_media_formats_uncached(
        &self,
        trimmed: &str,
        yt_video_id: Option<&str>,
        sniffed_entries: &[SniffedMediaEntry],
        settings: &AppSettings,
    ) -> MediaFetchResult {
        if let Some(video_id) = yt_video_id {
            if let Some(mut yt_res) = self.fetch_youtube_innertube(trimmed, video_id, settings).await
            {
                if yt_res.has_any_streams() {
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

    async fn fetch_youtube_innertube(
        &self,
        source_url: &str,
        video_id: &str,
        settings: &AppSettings,
    ) -> Option<MediaFetchResult> {
        let client = self.network.client_for_url(INNERTUBE_PLAYER_ENDPOINT).ok()?;

        for profile in INNERTUBE_PROFILES {
            let mut client_obj = (profile.extra_client_fields)();
            if let Some(map) = client_obj.as_object_mut() {
                map.insert("clientName".into(), json!(profile.name));
                map.insert("clientVersion".into(), json!(profile.version));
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

            let payload = json!({
                "videoId": video_id,
                "context": context_obj,
                "contentCheckOk": true,
                "racyCheckOk": true
            });

            let resp = client
                .post(INNERTUBE_PLAYER_ENDPOINT)
                .header(USER_AGENT, profile.user_agent)
                .header("X-YouTube-Client-Name", profile.client_header_id)
                .header("X-YouTube-Client-Version", profile.version)
                .header("Origin", "https://www.youtube.com")
                .header("Referer", "https://www.youtube.com/")
                .header("Content-Type", "application/json")
                .json(&payload)
                .send()
                .await;

            let Ok(resp) = resp else {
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

            // Attach the exact client headers required by YouTube's googlevideo CDN
            let mut stream_headers = HashMap::new();
            stream_headers.insert("User-Agent".to_string(), profile.user_agent.to_string());
            stream_headers.insert("Origin".to_string(), "https://www.youtube.com".to_string());
            stream_headers.insert("Referer".to_string(), "https://www.youtube.com/".to_string());

            let mut progressive = Vec::new();
            let mut adaptive_video = Vec::new();
            let mut adaptive_audio = Vec::new();

            if let Some(formats) = root
                .pointer("/streamingData/formats")
                .and_then(Value::as_array)
            {
                for item in formats {
                    if let Some(stream) = parse_innertube_format(item, true, &stream_headers) {
                        progressive.push(stream);
                    }
                }
            }

            if let Some(adaptive) = root
                .pointer("/streamingData/adaptiveFormats")
                .and_then(Value::as_array)
            {
                for item in adaptive {
                    if let Some(stream) = parse_innertube_format(item, false, &stream_headers) {
                        if stream.has_video {
                            adaptive_video.push(stream);
                        } else if stream.has_audio {
                            adaptive_audio.push(stream);
                        }
                    }
                }
            }

            // Also inspect iOS HLS manifest URL if InnerTube provided one and progressive is empty
            if progressive.is_empty() {
                if let Some(hls_manifest_url) = root
                    .pointer("/streamingData/hlsManifestUrl")
                    .and_then(Value::as_str)
                    .filter(|u| !u.trim().is_empty())
                {
                    if let Ok(hls_probe) =
                        probe_hls_playlist(&self.network, hls_manifest_url, &stream_headers, settings)
                            .await
                    {
                        for v in hls_probe.variants {
                            let est_bytes = if v.estimated_bytes > 0 {
                                v.estimated_bytes
                            } else if v.bandwidth_bps > 0 && duration_secs > 0 {
                                (v.bandwidth_bps / 8).saturating_mul(duration_secs)
                            } else {
                                0
                            };
                            progressive.push(MediaStreamFormat {
                                itag: None,
                                url: v.url,
                                audio_url: v.audio_url.clone(),
                                paired_audio_url: v.audio_url,
                                paired_audio_mime: None,
                                paired_audio_bytes: 0,
                                mime_type: "application/vnd.apple.mpegurl".to_string(),
                                container: if v.is_fmp4 {
                                    "mp4".to_string()
                                } else {
                                    "ts".to_string()
                                },
                                quality_label: v.label,
                                width: v.width,
                                height: v.height,
                                fps: v.fps,
                                bitrate_bps: v.bandwidth_bps,
                                content_length_bytes: est_bytes,
                                size_mb: bytes_to_mb(est_bytes),
                                is_progressive: true,
                                has_video: true,
                                has_audio: true,
                                needs_ffmpeg_mux: false,
                                is_hls: true,
                                protocol: DownloadProtocol::Hls,
                                codec: v.codecs,
                                required_headers: stream_headers.clone(),
                            });
                        }
                    }
                }
            }

            if progressive.is_empty() && adaptive_video.is_empty() && adaptive_audio.is_empty() {
                continue;
            }

            // Fill missing contentLength via fast parallel HEAD probes + bitrate fallback
            self.fill_missing_sizes(&mut progressive, duration_secs, settings)
                .await;
            self.fill_missing_sizes(&mut adaptive_video, duration_secs, settings)
                .await;
            self.fill_missing_sizes(&mut adaptive_audio, duration_secs, settings)
                .await;

            // Sort streams cleanly by resolution / fps / bitrate DESC
            adaptive_audio.sort_by(|a, b| b.bitrate_bps.cmp(&a.bitrate_bps));
            adaptive_video.sort_by(|a, b| {
                b.height
                    .unwrap_or(0)
                    .cmp(&a.height.unwrap_or(0))
                    .then_with(|| b.fps.unwrap_or(0).cmp(&a.fps.unwrap_or(0)))
                    .then_with(|| b.bitrate_bps.cmp(&a.bitrate_bps))
            });
            progressive.sort_by(|a, b| {
                b.height
                    .unwrap_or(0)
                    .cmp(&a.height.unwrap_or(0))
                    .then_with(|| b.bitrate_bps.cmp(&a.bitrate_bps))
            });

            // Pair every adaptive video stream (360p-2160p) with best container-matched audio track
            // (MP4/M4A AAC for MP4 video -> lossless Android MediaMuxer / ffmpeg copy; WebM/Opus for WebM)
            pair_adaptive_video_with_audio(&mut adaptive_video, &adaptive_audio);

            info!(
                "InnerTube {} extracted {} progressive, {} video, {} audio streams for {}",
                profile.name,
                progressive.len(),
                adaptive_video.len(),
                adaptive_audio.len(),
                video_id
            );

            return Some(MediaFetchResult {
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
            });
        }

        None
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
                        .head_content_length(&url, &req_headers, &settings_clone)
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

    async fn head_content_length(
        &self,
        url: &str,
        extra_headers: &HashMap<String, String>,
        settings: &AppSettings,
    ) -> Option<u64> {
        let client = self.network.client_for_url(url).ok()?;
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
        // Reject non-media HTML/JSON/JS pages unless extension matched explicitly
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

    async fn probe_as_hls(
        &self,
        url: &str,
        req_headers: &HashMap<String, String>,
        settings: &AppSettings,
    ) -> SingleProbeOutcome {
        let cache_key = canonical_hls_probe_key(url);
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

        // Strip "[out] " prefixes added by C++20 ToolSupervisor output multiplexer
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

fn build_cache_key(
    page_url: &str,
    yt_video_id: Option<&str>,
    sniffed_entries: &[SniffedMediaEntry],
) -> String {
    if let Some(vid) = yt_video_id {
        return format!("yt:{vid}");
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

    let best_mp4_audio = adaptive_audio
        .iter()
        .find(|a| a.container == "m4a" || a.mime_type.contains("mp4"));
    let best_webm_audio = adaptive_audio
        .iter()
        .find(|a| a.container == "webm" || a.mime_type.contains("webm"));
    let best_overall = adaptive_audio.first();

    for v in adaptive_video.iter_mut() {
        let chosen = if v.container == "mp4" || v.mime_type.contains("mp4") {
            best_mp4_audio.or(best_overall)
        } else if v.container == "webm" || v.mime_type.contains("webm") {
            best_webm_audio.or(best_overall)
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
    let re = Regex::new(r"^[A-Za-z0-9_-]{11}$").ok()?;
    if re.is_match(candidate) {
        Some(candidate.to_string())
    } else {
        None
    }
}

fn parse_innertube_format(
    item: &Value,
    is_progressive: bool,
    stream_headers: &HashMap<String, String>,
) -> Option<MediaStreamFormat> {
    let url = item.get("url").and_then(Value::as_str)?.to_string();
    if url.is_empty() {
        return None;
    }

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
        required_headers: stream_headers.clone(),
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
    // Common child/rendition playlist filenames should run after master playlists
    !(filename.starts_with("index_")
        || filename.starts_with("chunklist")
        || filename.starts_with("level_")
        || filename.starts_with("prog_index")
        || filename.starts_with("media_"))
}

fn stream_richness_score(s: &MediaStreamFormat) -> (u8, u32, u64) {
    let has_res = u8::from(s.height.is_some());
    (has_res, s.height.unwrap_or(0), s.bitrate_bps.max(s.content_length_bytes))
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
