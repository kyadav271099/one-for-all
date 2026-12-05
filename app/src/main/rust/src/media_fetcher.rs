use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::join_all;
use log::{info, warn};
use regex::Regex;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::Url;

use crate::models::AppSettings;
use crate::network::NetworkManager;
use crate::protocols::{run_supervised_tool, ProtocolError};

const INNERTUBE_PLAYER_ENDPOINT: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaStreamFormat {
    pub itag: Option<u32>,
    pub url: String,
    pub audio_url: Option<String>,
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
    pub codec: Option<String>,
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

struct InnerTubeClientProfile {
    name: &'static str,
    version: &'static str,
    client_header_id: &'static str,
    user_agent: &'static str,
    extra_client_fields: fn() -> Value,
}

const INNERTUBE_PROFILES: &[InnerTubeClientProfile] = &[
    InnerTubeClientProfile {
        name: "ANDROID_VR",
        version: "1.61.48",
        client_header_id: "28",
        user_agent: "com.google.android.apps.youtube.vr.oculus/1.61.48 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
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
        version: "20.10.4",
        client_header_id: "5",
        user_agent: "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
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
        name: "WEB",
        version: "2.20250312.01.00",
        client_header_id: "1",
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36",
        extra_client_fields: || {
            json!({
                "hl": "en",
                "gl": "US"
            })
        },
    },
];

/// Native Rust port of Flow / NewPipeExtractor's direct YouTube InnerTube extraction pipeline
/// combined with parallel browser-sniffed media HEAD probes and C++20 `yt-dlp`/`ffmpeg` support.
pub struct MediaFetcher {
    network: Arc<NetworkManager>,
    tools_dir: PathBuf,
}

impl MediaFetcher {
    pub fn new(network: Arc<NetworkManager>, tools_dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            network,
            tools_dir: tools_dir.to_path_buf(),
        })
    }

    pub async fn fetch_media_formats(
        &self,
        page_url: &str,
        sniffed_urls: &[String],
        settings: &AppSettings,
    ) -> MediaFetchResult {
        let trimmed = page_url.trim();
        if let Some(video_id) = extract_youtube_video_id(trimmed) {
            if let Some(mut yt_res) = self.fetch_youtube_innertube(trimmed, &video_id, settings).await
            {
                if !yt_res.progressive_streams.is_empty()
                    || !yt_res.adaptive_video_streams.is_empty()
                    || !yt_res.adaptive_audio_streams.is_empty()
                {
                    return yt_res;
                }
                // Fall back to yt-dlp if InnerTube returned no playable stream URLs
                if settings.yt_dlp_enabled {
                    if let Ok(dlp_res) = self.fetch_via_yt_dlp(trimmed, settings).await {
                        return dlp_res;
                    }
                }
                yt_res.error = Some("No direct playable streams extracted".into());
                return yt_res;
            }
        }

        // Non-YouTube path: combine browser-intercepted media URLs + parallel HEAD probes + yt-dlp fallback
        let mut probed = self.probe_sniffed_urls(trimmed, sniffed_urls, settings).await;

        if settings.yt_dlp_enabled {
            let yt_dlp_bin = self.tools_dir.join("yt-dlp");
            if yt_dlp_bin.exists() {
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

            let payload = json!({
                "videoId": video_id,
                "context": {
                    "client": client_obj
                },
                "contentCheckOk": true,
                "racyCheckOk": true
            });

            let resp = client
                .post(INNERTUBE_PLAYER_ENDPOINT)
                .header(USER_AGENT, profile.user_agent)
                .header("X-YouTube-Client-Name", profile.client_header_id)
                .header("X-YouTube-Client-Version", profile.version)
                .header("Origin", "https://www.youtube.com")
                .header("Content-Type", "application/json")
                .json(&payload)
                .send()
                .await;

            let Ok(resp) = resp else {
                warn!("InnerTube {} request failed for {video_id}", profile.name);
                continue;
            };
            if !resp.status().is_success() {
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

            let mut progressive = Vec::new();
            let mut adaptive_video = Vec::new();
            let mut adaptive_audio = Vec::new();

            if let Some(formats) = root
                .pointer("/streamingData/formats")
                .and_then(Value::as_array)
            {
                for item in formats {
                    if let Some(stream) = parse_innertube_format(item, true, duration_secs) {
                        progressive.push(stream);
                    }
                }
            }

            if let Some(adaptive) = root
                .pointer("/streamingData/adaptiveFormats")
                .and_then(Value::as_array)
            {
                for item in adaptive {
                    if let Some(stream) = parse_innertube_format(item, false, duration_secs) {
                        if stream.has_video {
                            adaptive_video.push(stream);
                        } else if stream.has_audio {
                            adaptive_audio.push(stream);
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

            // Attach best adaptive audio URL to each adaptive video stream for 1-tap ffmpeg muxing
            adaptive_audio.sort_by(|a, b| b.bitrate_bps.cmp(&a.bitrate_bps));
            adaptive_video.sort_by(|a, b| {
                b.height
                    .unwrap_or(0)
                    .cmp(&a.height.unwrap_or(0))
                    .then_with(|| b.fps.unwrap_or(0).cmp(&a.fps.unwrap_or(0)))
                    .then_with(|| b.bitrate_bps.cmp(&a.bitrate_bps))
            });
            progressive.sort_by(|a, b| b.height.unwrap_or(0).cmp(&a.height.unwrap_or(0)));

            let best_audio_url = adaptive_audio.first().map(|a| a.url.clone());
            for v in &mut adaptive_video {
                v.audio_url = best_audio_url.clone();
                v.needs_ffmpeg_mux = best_audio_url.is_some();
            }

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
            .filter(|(_, s)| s.content_length_bytes == 0 && !s.url.is_empty())
            .take(8)
            .map(|(i, _)| i)
            .collect();

        if !indices_to_probe.is_empty() {
            let futs = indices_to_probe.iter().map(|&idx| {
                let url = streams[idx].url.clone();
                let settings_clone = settings.clone();
                async move {
                    let size = self.head_content_length(&url, &settings_clone).await;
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

    async fn head_content_length(&self, url: &str, settings: &AppSettings) -> Option<u64> {
        let client = self.network.client_for_url(url).ok()?;
        let headers = self
            .network
            .build_request_headers(url, settings, &Default::default(), None);
        let resp = client.head(url).headers(headers).send().await.ok()?;
        resp.headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
    }

    async fn probe_sniffed_urls(
        &self,
        page_url: &str,
        sniffed_urls: &[String],
        settings: &AppSettings,
    ) -> MediaFetchResult {
        let mut unique = BTreeSet::new();
        for u in sniffed_urls {
            let trimmed = u.trim();
            if is_candidate_media_url(trimmed) {
                unique.insert(trimmed.to_string());
            }
        }
        if is_candidate_media_url(page_url) {
            unique.insert(page_url.to_string());
        }

        let probe_futs = unique.into_iter().take(24).map(|url| {
            let settings_clone = settings.clone();
            async move { self.probe_single_media_url(&url, &settings_clone).await }
        });

        let mut progressive = Vec::new();
        let mut audio = Vec::new();

        for maybe_fmt in join_all(probe_futs).await {
            if let Some(fmt) = maybe_fmt {
                if fmt.has_video {
                    progressive.push(fmt);
                } else {
                    audio.push(fmt);
                }
            }
        }

        let fallback_title = Url::parse(page_url)
            .ok()
            .and_then(|u| {
                u.path_segments()
                    .and_then(|mut s| s.rfind(|seg| !seg.is_empty()))
                    .map(ToString::to_string)
                    .or_else(|| u.host_str().map(ToString::to_string))
            })
            .unwrap_or_else(|| "Media Download".to_string());

        MediaFetchResult {
            source_url: page_url.to_string(),
            extractor: "sniffed_probe".to_string(),
            video_id: None,
            title: fallback_title,
            author: None,
            thumbnail_url: None,
            duration_secs: 0,
            progressive_streams: progressive,
            adaptive_video_streams: Vec::new(),
            adaptive_audio_streams: audio,
            error: None,
        }
    }

    async fn probe_single_media_url(
        &self,
        url: &str,
        settings: &AppSettings,
    ) -> Option<MediaStreamFormat> {
        let client = self.network.client_for_url(url).ok()?;
        let headers = self
            .network
            .build_request_headers(url, settings, &Default::default(), None);

        let (mime, content_len) = match client.head(url).headers(headers).send().await {
            Ok(resp) if resp.status().is_success() => {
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
            _ => (infer_mime_from_extension(url).to_string(), 0),
        };

        let container = infer_container(&mime, url);
        let is_audio_only = mime.starts_with("audio/")
            || matches!(container.as_str(), "m4a" | "mp3" | "opus" | "ogg" | "aac");
        let quality_label = match container.as_str() {
            "m3u8" => "HLS Stream".to_string(),
            "mpd" => "DASH Stream".to_string(),
            _ if is_audio_only => format!("Audio ({})", container.to_uppercase()),
            _ => format!("Video ({})", container.to_uppercase()),
        };

        Some(MediaStreamFormat {
            itag: None,
            url: url.to_string(),
            audio_url: None,
            mime_type: if mime.is_empty() {
                infer_mime_from_extension(url).to_string()
            } else {
                mime
            },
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
            codec: None,
        })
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
                let l = line
                    .strip_prefix("[out] ")
                    .unwrap_or(line)
                    .trim();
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

                let stream = MediaStreamFormat {
                    itag: f
                        .get("format_id")
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse::<u32>().ok()),
                    url: url.to_string(),
                    audio_url: None,
                    mime_type: infer_mime_from_extension(&format!("file.{ext}")).to_string(),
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
                    codec: Some(if has_video {
                        vcodec.to_string()
                    } else {
                        acodec.to_string()
                    }),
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

        let best_audio = adaptive_audio
            .iter()
            .max_by_key(|a| a.bitrate_bps)
            .map(|a| a.url.clone());
        for v in &mut adaptive_video {
            v.audio_url = best_audio.clone();
            v.needs_ffmpeg_mux = best_audio.is_some();
        }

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
    duration_secs: u64,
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

    let mut content_length_bytes = item
        .get("contentLength")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| item.get("contentLength").and_then(Value::as_u64))
        .unwrap_or(0);

    if content_length_bytes == 0 && bitrate_bps > 0 && duration_secs > 0 {
        // Will be refined by HEAD probe if available; bitrate estimate serves as immediate baseline
        content_length_bytes = 0;
    }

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
        codec,
    })
}

fn is_candidate_media_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return false;
    }
    let path_part = lower.split('?').next().unwrap_or(&lower);
    [
        ".m3u8", ".mpd", ".mp4", ".webm", ".m4a", ".mp3", ".opus", ".ogg", ".mkv", ".ts", ".m4v",
        ".mov", ".aac",
    ]
    .iter()
    .any(|ext| path_part.ends_with(ext))
        || lower.contains("mime=video")
        || lower.contains("mime=audio")
}

fn infer_mime_from_extension(url: &str) -> &'static str {
    let lower = url.to_ascii_lowercase();
    let path_part = lower.split('?').next().unwrap_or(&lower);
    if path_part.ends_with(".m3u8") {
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
    "mp4".to_string()
}

fn merge_unique_streams(target: &mut Vec<MediaStreamFormat>, incoming: Vec<MediaStreamFormat>) {
    for item in incoming {
        if !target.iter().any(|existing| existing.url == item.url) {
            target.push(item);
        }
    }
}

fn bytes_to_mb(bytes: u64) -> f64 {
    ((bytes as f64) / (1024.0 * 1024.0) * 100.0).round() / 100.0
}
