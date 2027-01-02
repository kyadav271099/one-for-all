pub mod adblock_engine;
pub mod ffmpeg_bridge;
pub mod hls_downloader;
pub mod integrity_engine;
pub mod jni_bridge;
pub mod media_fetcher;
pub mod models;
pub mod network;
pub mod post_checksum_repair;
pub mod protocols;
pub mod segment_engine;
pub mod storage;
pub mod torrent_trackers;
pub mod ui_snapshot;
pub mod universal_fetcher;
pub mod youtube_innertube;

use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jbyteArray, jint, jlong, jstring, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;
use log::{error, info, warn, LevelFilter};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};

use crate::adblock_engine::AdblockManager;
use crate::integrity_engine::{is_strong_etag, IntegrityHints};
use crate::media_fetcher::{
    extract_youtube_video_id, is_googlevideo_url, is_youtube_audio_stream_url,
    is_ytdlp_resolve_uri, parse_ytdlp_resolve_uri, sanitize_youtube_stream_headers,
    truncate_url_for_log, MediaFetcher, SniffedMediaInput, UrlProbeResult,
};
use crate::models::{
    now_epoch_secs, sanitize_download_filename, AppSettings, BrowserFavorite, ChecksumAlgorithm,
    DownloadProtocol, DownloadStatus, EngineSnapshot, EnqueueResponse, NetworkType,
    PieceHashManifest, DEFAULT_MAX_FILENAME_STEM_CHARS,
};
use crate::network::{
    canonicalize_media_url, is_onion_url, strip_poisoned_browser_headers, NetworkManager,
};
use crate::protocols::{
    build_ed2k_task, cancel_all_native_tools, fetch_and_cache_favicon, parse_ed2k_uri,
    Aria2RpcClient, DEFAULT_ARIA2_RPC_PORT,
};
use crate::segment_engine::{
    compute_yt_audio_conns_for_size, gvs_audio_connection_cap, normalize_download_protocol,
    CreateTaskRequest, SegmentEngine,
};
use crate::storage::{
    enforce_preserved_extension, is_downloadable_file_badge, normalize_extension,
    resolve_display_extension, resolve_non_colliding_public_path, resolve_unique_output_path,
    StorageDb,
};
use crate::torrent_trackers::TrackerManager;

#[derive(Clone, Debug, Default, Serialize)]
pub struct CachedSettingsMetrics {
    pub settings: AppSettings,
    pub quic_enabled: bool,
    pub tor_socks5h_enabled: bool,
    pub orbot_reachable: bool,
    pub adblock_rules_loaded: u32,
    pub mux_staging_bytes: u64,
    pub player_js_bytes: u64,
    pub ejs_bundles_bytes: u64,
    pub cache_dir_bytes: u64,
    pub sqlite_task_count: u64,
    pub metrics_updated_at_epoch: u64,
}

const SETTINGS_METRICS_TTL_SECS: u64 = 10;
const SETTINGS_DIR_WALK_MAX_ENTRIES: usize = 4096;

pub struct AppEngine {
    runtime: Runtime,
    storage: Arc<StorageDb>,
    network: Arc<NetworkManager>,
    segment_engine: Arc<SegmentEngine>,
    adblock: Arc<AdblockManager>,
    trackers: Arc<TrackerManager>,
    media_fetcher: Arc<MediaFetcher>,
    aria2: Arc<Aria2RpcClient>,
    settings: Arc<RwLock<AppSettings>>,
    settings_metrics_cache: Arc<RwLock<CachedSettingsMetrics>>,
    settings_metrics_refreshing: Arc<AtomicBool>,
    cache_dir: PathBuf,
    tools_dir: PathBuf,
    mux_staging_dir: PathBuf,
}

fn compute_dir_size_bounded(root: &Path, max_entries: usize) -> u64 {
    if !root.exists() {
        return 0;
    }
    let mut total: u64 = 0;
    let mut seen: usize = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if seen >= max_entries {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if seen >= max_entries {
                break;
            }
            seen += 1;
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_file() {
                total = total.saturating_add(meta.len());
            } else if ft.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    total
}

impl AppEngine {
    fn refresh_settings_metrics_sync(&self) -> CachedSettingsMetrics {
        let mux_staging_bytes =
            compute_dir_size_bounded(&self.mux_staging_dir, SETTINGS_DIR_WALK_MAX_ENTRIES);
        let player_js_cache = self.cache_dir.join("yt_player_js");
        let player_js_tmp = std::env::temp_dir().join("oneforall_yt_player_js");
        let player_js_bytes = compute_dir_size_bounded(
            &player_js_cache,
            SETTINGS_DIR_WALK_MAX_ENTRIES,
        )
        .saturating_add(if player_js_tmp != player_js_cache {
            compute_dir_size_bounded(&player_js_tmp, SETTINGS_DIR_WALK_MAX_ENTRIES)
        } else {
            0
        });
        let ejs_bundles_bytes = compute_dir_size_bounded(
            &self.cache_dir.join("ytdlp_ejs_bundles"),
            SETTINGS_DIR_WALK_MAX_ENTRIES,
        );
        let cache_dir_bytes =
            compute_dir_size_bounded(&self.cache_dir, SETTINGS_DIR_WALK_MAX_ENTRIES);
        let sqlite_task_count = self.storage.count_visible_tasks();
        let orbot_reachable = self.network.is_orbot_reachable();
        let mut settings = self.settings.read().clone();
        settings.continue_downloads_screen_off = true;
        let fresh = CachedSettingsMetrics {
            settings,
            quic_enabled: self.network.is_quic_available(),
            tor_socks5h_enabled: self.network.is_orbot_enabled(),
            orbot_reachable,
            adblock_rules_loaded: self.adblock.rules_count(),
            mux_staging_bytes,
            player_js_bytes,
            ejs_bundles_bytes,
            cache_dir_bytes,
            sqlite_task_count,
            metrics_updated_at_epoch: now_epoch_secs(),
        };
        *self.settings_metrics_cache.write() = fresh.clone();
        fresh
    }

    fn spawn_settings_metrics_refresh_if_idle(&self) {
        if self
            .settings_metrics_refreshing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let flag = Arc::clone(&self.settings_metrics_refreshing);
        self.runtime.spawn_blocking(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if let Some(app) = ENGINE.get() {
                    let _ = app.refresh_settings_metrics_sync();
                }
            }));
            flag.store(false, Ordering::Release);
        });
    }
}

pub(crate) static ENGINE: OnceLock<AppEngine> = OnceLock::new();

pub use crate::jni_bridge::{
    bump_state_version, cancel_ytdlp_download_from_native, current_state_version,
    fetch_ytdlp_info_json_from_native, run_ytdlp_track_download_from_native,
    set_ytdlp_video_pinned_from_native, DOWNLOADS_VERSION,
};
use crate::jni_bridge::{
    attach_worker_thread_permanently, ensure_jvm_cached, read_jstring, str_to_jstring,
    vec_to_jbyte_array,
};

fn resolve_enqueue_original_ext(
    explicit_ext: Option<&str>,
    mime_type: Option<&str>,
    url: &str,
    default_ext: &str,
) -> String {
    if let Some(ext) = explicit_ext.map(normalize_extension).filter(|e| !e.is_empty()) {
        return ext;
    }
    let resolved = resolve_display_extension(None, url, mime_type);
    if !resolved.is_empty() {
        return resolved;
    }
    normalize_extension(default_ext)
}

fn encode_enqueue_response(env: &JNIEnv, resp: EnqueueResponse) -> jbyteArray {
    match serde_json::to_vec(&resp) {
        Ok(bytes) => vec_to_jbyte_array(env, &bytes),
        Err(_) => vec_to_jbyte_array(
            env,
            br#"{"ok":false,"error":"Failed to serialize enqueue response"}"#,
        ),
    }
}

#[derive(Debug, Deserialize)]
struct EnqueueDownloadPayload {
    pub id: Option<String>,
    pub url: String,
    pub audio_url: Option<String>,
    #[serde(default)]
    pub paired_audio_url: Option<String>,
    pub file_name: Option<String>,
    pub dest_dir: Option<String>,
    #[serde(default, deserialize_with = "deserialize_protocol_or_default")]
    pub protocol: DownloadProtocol,
    #[serde(default, alias = "mimeType")]
    pub mime_type: Option<String>,
    #[serde(default, alias = "originalExtension", alias = "extension")]
    pub original_ext: Option<String>,
    pub max_connections: Option<u8>,
    #[serde(default)]
    pub custom_headers: HashMap<String, String>,
    #[serde(default)]
    pub required_headers: HashMap<String, String>,
    pub expected_checksum: Option<String>,
    #[serde(default = "default_algo_none")]
    pub expected_checksum_algo: ChecksumAlgorithm,
    pub piece_manifest: Option<PieceHashManifest>,
    pub torrent_base64: Option<String>,
    pub blake3_root_hex: Option<String>,
    pub bao_outboard_base64: Option<String>,
    pub bt_v2_pieces_root_hex: Option<String>,
    #[serde(default)]
    pub bt_v2_leaf_hashes_hex: Vec<String>,
    pub aich_root_hash: Option<String>,
    #[serde(default)]
    pub mirrors: Vec<String>,
    #[serde(default)]
    pub video_id: Option<String>,
    #[serde(default, alias = "knownTotalBytes", alias = "total_bytes", alias = "totalBytes")]
    pub known_total_bytes: Option<u64>,
    #[serde(default, alias = "knownSupportsRange", alias = "supports_range", alias = "supportsRange")]
    pub known_supports_range: Option<bool>,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default, alias = "lastModified")]
    pub last_modified: Option<String>,
    #[serde(default, alias = "ytVideoFormatId", alias = "video_format_id")]
    pub yt_video_format_id: Option<String>,
    #[serde(default, alias = "ytAudioFormatId", alias = "audio_format_id")]
    pub yt_audio_format_id: Option<String>,
    #[serde(default, alias = "ytWebpageUrl", alias = "webpage_url")]
    pub yt_webpage_url: Option<String>,
    #[serde(default, alias = "httpHeadersJson")]
    pub http_headers_json: Option<String>,
    #[serde(default, alias = "tabId")]
    pub tab_id: Option<String>,
}

fn deserialize_protocol_or_default<'de, D>(
    deserializer: D,
) -> Result<DownloadProtocol, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    let Some(raw) = opt else {
        return Ok(DownloadProtocol::Http);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DownloadProtocol::Http);
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "http" | "https" => Ok(DownloadProtocol::Http),
        "hls" | "m3u8" | "m3u8_native" => Ok(DownloadProtocol::Hls),
        "youtube" | "you_tube" | "yt" => Ok(DownloadProtocol::YouTube),
        "torrent" | "bittorrent" | "magnet" => Ok(DownloadProtocol::Torrent),
        "aria2" | "aria2c" => Ok(DownloadProtocol::Aria2),
        "ed2k" => Ok(DownloadProtocol::Ed2k),
        _ if lower.contains("m3u8") => Ok(DownloadProtocol::Hls),
        _ => {
            let value = serde_json::Value::String(trimmed.to_string());
            serde_json::from_value::<DownloadProtocol>(value).map_err(serde::de::Error::custom)
        }
    }
}

fn default_algo_none() -> ChecksumAlgorithm {
    ChecksumAlgorithm::None
}

// ============================================================================
// Unified Panic-Safe JNI Bridge for com.oneforall.oneforall.nativebridge.NativeRustBridge
// ============================================================================

pub(crate) extern "system" fn native_init_jni(
    mut env: JNIEnv,
    class: JClass,
    db_path: JString,
    cache_dir: JString,
    tools_dir: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        android_logger::init_once(
            android_logger::Config::default()
                .with_max_level(LevelFilter::Info)
                .with_tag("OneForAllRust"),
        );

        ensure_jvm_cached(&env, &class);

        if ENGINE.get().is_some() {
            return 0;
        }

        let Some(db_str) = read_jstring(&mut env, &db_path) else {
            return -1;
        };
        let Some(cache_str) = read_jstring(&mut env, &cache_dir) else {
            return -2;
        };
        let tools_str = read_jstring(&mut env, &tools_dir).unwrap_or_else(|| cache_str.clone());

        let db_pb = PathBuf::from(&db_str);
        let cache_pb = PathBuf::from(&cache_str);
        let tools_pb = PathBuf::from(&tools_str);
        let _ = std::fs::create_dir_all(&cache_pb);

        // Mobile-tuned Tokio runtime: cap worker threads to 2..=4 and blocking threads to 6
        // to cut thread footprint well below 60 while keeping full 150 Mbps throughput.
        let worker_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 4);
        let runtime = match RuntimeBuilder::new_multi_thread()
            .worker_threads(worker_threads)
            .max_blocking_threads(6)
            .on_thread_start(attach_worker_thread_permanently)
            .enable_all()
            .thread_name("oneforall-rust")
            .build()
        {
            Ok(rt) => rt,
            Err(err) => {
                error!("Tokio runtime init failed: {err}");
                return -3;
            }
        };

        let storage = match StorageDb::open(&db_pb) {
            Ok(db) => Arc::new(db),
            Err(err) => {
                error!("SQLite open failed: {err}");
                return -4;
            }
        };

        let mut loaded_settings = storage.load_settings().unwrap_or_default();
        if !loaded_settings.continue_downloads_screen_off {
            loaded_settings.continue_downloads_screen_off = true;
            let _ = storage.save_settings(&loaded_settings);
        }
        let network = match runtime.block_on(async { NetworkManager::new(&loaded_settings) }) {
            Ok(net) => net,
            Err(err) => {
                error!("NetworkManager init failed: {err}");
                return -5;
            }
        };
        let app_base_dir = db_pb
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(&cache_pb);
        let fallback_download_dir = app_base_dir.join("downloads");
        let mux_staging_dir = app_base_dir.join("mux_staging");
        let _ = std::fs::create_dir_all(&fallback_download_dir);
        let _ = std::fs::create_dir_all(&mux_staging_dir);

        let settings_lock = Arc::new(RwLock::new(loaded_settings.clone()));
        let media_fetcher = MediaFetcher::new(Arc::clone(&network), &tools_pb);
        media_fetcher.attach_storage(Arc::clone(&storage));
        let segment_engine = match SegmentEngine::new(
            Arc::clone(&storage),
            Arc::clone(&network),
            Arc::clone(&media_fetcher),
            Arc::clone(&settings_lock),
            fallback_download_dir,
        ) {
            Ok(eng) => eng,
            Err(err) => {
                error!("SegmentEngine init failed: {err}");
                return -6;
            }
        };

        let adblock = AdblockManager::new(
            Arc::clone(&storage),
            &cache_pb,
            &loaded_settings.adblock_disabled_domains,
        );
        adblock.set_global_enabled(loaded_settings.adblock_global_enabled);
        adblock.spawn_background_bootstrap(
            runtime.handle(),
            Arc::clone(&network),
            Arc::clone(&settings_lock),
        );

        let trackers = TrackerManager::new(
            Arc::clone(&storage),
            Arc::clone(&settings_lock),
            &cache_pb,
        );
        let aria2 = Arc::new(Aria2RpcClient::new(DEFAULT_ARIA2_RPC_PORT, None));

        let initial_metrics = CachedSettingsMetrics {
            settings: loaded_settings.clone(),
            quic_enabled: network.is_quic_available(),
            tor_socks5h_enabled: network.is_orbot_enabled(),
            orbot_reachable: false,
            adblock_rules_loaded: adblock.rules_count(),
            ..CachedSettingsMetrics::default()
        };
        let settings_metrics_cache = Arc::new(RwLock::new(initial_metrics));
        let settings_metrics_refreshing = Arc::new(AtomicBool::new(false));

        let app_engine = AppEngine {
            runtime,
            storage,
            network,
            segment_engine,
            adblock,
            trackers,
            media_fetcher,
            aria2,
            settings: settings_lock,
            settings_metrics_cache,
            settings_metrics_refreshing,
            cache_dir: cache_pb,
            tools_dir: tools_pb,
            mux_staging_dir,
        };

        let _ = ENGINE.set(app_engine);
        bump_state_version();
        info!(
            "One for all unified Rust AppEngine initialized (tokio_workers={worker_threads}, max_blocking=6)"
        );
        0
    }));

    result.unwrap_or(-99)
}

/// Zero-allocation version probe enabling Kotlin UI polling to skip JSON serialization
/// and JNI byte-array copies completely whenever native engine state has not changed.
pub(crate) extern "system" fn native_get_state_version_jni(
    _env: JNIEnv,
    _class: JClass,
) -> jlong {
    let result = catch_unwind(AssertUnwindSafe(|| -> jlong {
        current_state_version() as jlong
    }));
    result.unwrap_or(0)
}

pub(crate) extern "system" fn native_get_snapshot_json_jni(
    env: JNIEnv,
    _class: JClass,
) -> jbyteArray {
    let result = catch_unwind(AssertUnwindSafe(|| -> jbyteArray {
        let snapshot = if let Some(app) = ENGINE.get() {
            let (active_downloads, total_speed_bps) = app.segment_engine.active_summary();
            let mut settings = app.settings.read().clone();
            settings.continue_downloads_screen_off = true;
            let mut tasks = app.segment_engine.snapshot_tasks();
            for task in &mut tasks {
                crate::segment_engine::sanitize_task_for_json(task);
            }
            EngineSnapshot {
                engine_version: env!("CARGO_PKG_VERSION").to_string(),
                initialized: true,
                active_downloads,
                total_speed_bps: total_speed_bps.min((i64::MAX as u64).saturating_sub(1)),
                quic_enabled: app.network.is_quic_available(),
                tor_socks5h_enabled: app.network.is_orbot_enabled(),
                adblock_rules_loaded: app.adblock.rules_count(),
                network_generation: app.network.network_generation(),
                network_type: app.network.network_type(),
                tasks,
                settings,
            }
        } else {
            EngineSnapshot {
                engine_version: env!("CARGO_PKG_VERSION").to_string(),
                initialized: false,
                active_downloads: 0,
                total_speed_bps: 0,
                quic_enabled: true,
                tor_socks5h_enabled: false,
                adblock_rules_loaded: 0,
                network_generation: 0,
                network_type: NetworkType::Unknown,
                tasks: Vec::new(),
                settings: AppSettings::default(),
            }
        };

        match serde_json::to_vec(&snapshot) {
            Ok(bytes) => vec_to_jbyte_array(&env, &bytes),
            Err(_) => std::ptr::null_mut(),
        }
    }));

    result.unwrap_or(std::ptr::null_mut())
}

pub(crate) extern "system" fn native_enqueue_download_jni(
    mut env: JNIEnv,
    _class: JClass,
    request_json: JString,
) -> jbyteArray {
    let result = catch_unwind(AssertUnwindSafe(|| -> jbyteArray {
        let Some(app) = ENGINE.get() else {
            error!("nativeEnqueueDownload rejected: Rust engine not initialized");
            return encode_enqueue_response(
                &env,
                EnqueueResponse::failure("Rust engine is not initialized"),
            );
        };
        let Some(raw) = read_jstring(&mut env, &request_json) else {
            error!("nativeEnqueueDownload rejected: null or invalid UTF-8 request_json");
            return encode_enqueue_response(
                &env,
                EnqueueResponse::failure("Invalid or null download request JSON"),
            );
        };
        let payload = match serde_json::from_str::<EnqueueDownloadPayload>(&raw) {
            Ok(p) => p,
            Err(err) => {
                error!("nativeEnqueueDownload JSON parse error: {err}");
                return encode_enqueue_response(
                    &env,
                    EnqueueResponse::failure(format!("Malformed download request JSON: {err}")),
                );
            }
        };

        let has_yt_context_early = payload
            .video_id
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
            || payload
                .yt_webpage_url
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        let synthesized_yt_url;
        let raw_url_trimmed = payload.url.trim();
        let url_trimmed = if raw_url_trimmed.is_empty() && has_yt_context_early {
            let vid_hint = payload
                .video_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    payload
                        .yt_webpage_url
                        .as_deref()
                        .and_then(extract_youtube_video_id)
                })
                .unwrap_or_else(|| "video".to_string());
            let fid_hint = payload
                .yt_video_format_id
                .as_deref()
                .or(payload.yt_audio_format_id.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("best");
            synthesized_yt_url = format!("ytdlp://resolve/{vid_hint}/{fid_hint}");
            synthesized_yt_url.as_str()
        } else {
            raw_url_trimmed
        };
        if url_trimmed.is_empty() && payload.torrent_base64.is_none() {
            error!("nativeEnqueueDownload rejected: empty URL");
            return encode_enqueue_response(
                &env,
                EnqueueResponse::failure("Download URL cannot be empty"),
            );
        }

        let early_cached_probe = if !is_ytdlp_resolve_uri(url_trimmed) {
            app.media_fetcher.lookup_probed_metadata(url_trimmed)
        } else {
            None
        };
        let effective_incoming_mime = payload
            .mime_type
            .clone()
            .filter(|m| !m.trim().is_empty())
            .or_else(|| {
                early_cached_probe
                    .as_ref()
                    .map(|p| p.mime_type.clone())
                    .filter(|m| !m.trim().is_empty())
            });
        let normalized_protocol = normalize_download_protocol(
            payload.protocol,
            url_trimmed,
            effective_incoming_mime.as_deref(),
        );

        let mut merged_headers = payload.required_headers;
        if let Some(ref raw_hdrs) = payload.http_headers_json {
            let trimmed_h = raw_hdrs.trim();
            if !trimmed_h.is_empty() {
                if let Ok(parsed_h) = serde_json::from_str::<HashMap<String, String>>(trimmed_h) {
                    for (k, v) in parsed_h {
                        if !merged_headers.keys().any(|ek| ek.eq_ignore_ascii_case(&k)) {
                            merged_headers.insert(k, v);
                        }
                    }
                }
            }
        }
        let req_is_gvs = is_googlevideo_url(url_trimmed);
        for (k, v) in payload.custom_headers {
            if req_is_gvs
                && k.eq_ignore_ascii_case("user-agent")
                && merged_headers
                    .keys()
                    .any(|ek| ek.eq_ignore_ascii_case("user-agent"))
            {
                continue;
            }
            merged_headers.retain(|ek, _| !ek.eq_ignore_ascii_case(&k));
            merged_headers.insert(k, v);
        }
        let mut stored_fallback_page: Option<String> = None;
        let mut stored_size_hint: Option<u64> = None;
        let mut stored_mime_hint: Option<String> = None;
        if !req_is_gvs && !universal_fetcher::is_youtube_host(url_trimmed) {
            if let Some((uf_headers, uf_page, uf_size, uf_mime)) =
                universal_fetcher::lookup_asset_headers(payload.tab_id.as_deref(), url_trimmed)
            {
                let has_explicit_referer = merged_headers
                    .iter()
                    .any(|(ek, ev)| ek.eq_ignore_ascii_case("referer") && !ev.trim().is_empty());
                universal_fetcher::merge_browser_headers(
                    &mut merged_headers,
                    &uf_headers,
                    !has_explicit_referer,
                );
                stored_fallback_page = uf_page;
                stored_size_hint = uf_size;
                stored_mime_hint = uf_mime;
            }
        }
        let mut primary_headers = if req_is_gvs {
            sanitize_youtube_stream_headers(url_trimmed, &merged_headers)
        } else {
            strip_poisoned_browser_headers(&merged_headers)
        };
        let effective_incoming_mime = effective_incoming_mime.or(stored_mime_hint);

        let source_video_id = payload
            .video_id
            .clone()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| parse_ytdlp_resolve_uri(url_trimmed).map(|(v, _)| v))
            .or_else(|| extract_youtube_video_id(url_trimmed))
            .or_else(|| {
                payload
                    .yt_webpage_url
                    .as_deref()
                    .and_then(extract_youtube_video_id)
            })
            .or_else(|| app.media_fetcher.lookup_video_id_for_url(url_trimmed))
            .or_else(|| {
                payload
                    .audio_url
                    .as_deref()
                    .or(payload.paired_audio_url.as_deref())
                    .and_then(|a| {
                        let at = a.trim();
                        parse_ytdlp_resolve_uri(at)
                            .map(|(v, _)| v)
                            .or_else(|| app.media_fetcher.lookup_video_id_for_url(at))
                    })
            });

        let has_yt_context = source_video_id.is_some()
            || payload
                .yt_webpage_url
                .as_deref()
                .is_some_and(crate::segment_engine::is_youtube_or_googlevideo_host);
        let normalized_protocol = if normalized_protocol == DownloadProtocol::Http && has_yt_context
        {
            DownloadProtocol::YouTube
        } else {
            normalized_protocol
        };

        let settings_snap = app.settings.read().clone();
        let preferred_dest_dir = payload
            .dest_dir
            .clone()
            .filter(|d| !d.trim().is_empty())
            .unwrap_or_else(|| settings_snap.default_download_dir.clone());

        info!(
            "nativeEnqueueDownload received (requested_protocol={:?}, resolved_protocol={:?}, headers={}, has_audio={}, mime={:?}, known_bytes={:?}, supports_range={:?}, url='{}')",
            payload.protocol,
            normalized_protocol,
            primary_headers.len(),
            payload.audio_url.is_some() || payload.paired_audio_url.is_some(),
            effective_incoming_mime.as_deref(),
            payload
                .known_total_bytes
                .filter(|&b| b > 0)
                .or_else(|| early_cached_probe.as_ref().map(|p| p.total_bytes).filter(|&b| b > 0)),
            payload
                .known_supports_range
                .or_else(|| early_cached_probe.as_ref().map(|p| p.supports_range)),
            truncate_url_for_log(url_trimmed)
        );

        // Hard ingestion guard: reject HTML webpages falsely tagged as `video/mp4` (e.g. JSON-LD
        // self-links or bare trailing-`/` article URLs) without blocking HLS/DASH, torrent, ed2k, or
        // real direct/CDN/.onion file downloads.
        if !matches!(
            normalized_protocol,
            DownloadProtocol::Ed2k | DownloadProtocol::Torrent | DownloadProtocol::Hls
        ) && !url_trimmed.to_ascii_lowercase().starts_with("ed2k://")
            && !url_trimmed.to_ascii_lowercase().starts_with("magnet:")
            && !crate::hls_downloader::is_hls_url(url_trimmed)
            && !url_trimmed
                .split('?')
                .next()
                .unwrap_or(url_trimmed)
                .to_ascii_lowercase()
                .ends_with(".mpd")
            && !url_trimmed.to_ascii_lowercase().contains(".onion/")
            && !url_trimmed.to_ascii_lowercase().ends_with(".onion")
        {
            let incoming_mime_lower = effective_incoming_mime
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let path_no_query = url_trimmed
                .split('#')
                .next()
                .unwrap_or(url_trimmed)
                .split('?')
                .next()
                .unwrap_or(url_trimmed)
                .trim();
            let path_lower = path_no_query.to_ascii_lowercase();
            let is_html_mime = incoming_mime_lower.starts_with("text/html")
                || incoming_mime_lower.starts_with("application/xhtml");
            let is_html_ext = path_lower.ends_with(".html")
                || path_lower.ends_with(".htm")
                || path_lower.ends_with(".xhtml")
                || path_lower.ends_with(".php")
                || path_lower.ends_with(".asp")
                || path_lower.ends_with(".aspx")
                || path_lower.ends_with(".jsp");
            let has_explicit_filename = payload
                .file_name
                .as_deref()
                .is_some_and(|f| !f.trim().is_empty());
            let is_bare_dir_url = path_no_query.ends_with('/');
            let fake_video_webpage = (incoming_mime_lower.starts_with("video/")
                || incoming_mime_lower.is_empty())
                && normalized_protocol == DownloadProtocol::Http
                && (is_html_ext || (is_bare_dir_url && !has_explicit_filename));
            if is_html_mime
                || (normalized_protocol == DownloadProtocol::Http
                    && is_html_ext
                    && incoming_mime_lower.starts_with("video/"))
                || fake_video_webpage
            {
                warn!(
                    "nativeEnqueueDownload rejected HTML webpage URL (mime={:?}, url='{}')",
                    effective_incoming_mime.as_deref(),
                    truncate_url_for_log(url_trimmed)
                );
                return encode_enqueue_response(
                    &env,
                    EnqueueResponse::failure("Rejected HTML webpage URL instead of a media stream"),
                );
            }
        }

        // 1. eD2k protocol URI handling
        if url_trimmed.to_ascii_lowercase().starts_with("ed2k://")
            || normalized_protocol == DownloadProtocol::Ed2k
        {
            if !settings_snap.ed2k_enabled {
                error!("nativeEnqueueDownload rejected: eD2k protocol disabled in settings");
                return encode_enqueue_response(
                    &env,
                    EnqueueResponse::failure("eD2k protocol support is disabled in Settings"),
                );
            }
            let parsed_ed2k = match parse_ed2k_uri(url_trimmed) {
                Ok(p) => p,
                Err(err) => {
                    error!("nativeEnqueueDownload invalid eD2k URI: {err}");
                    return encode_enqueue_response(
                        &env,
                        EnqueueResponse::failure(format!("Invalid eD2k URI: {err}")),
                    );
                }
            };
            let resolved_dir = match app.segment_engine.resolve_writable_dir(&preferred_dest_dir) {
                Ok((d, _)) => d,
                Err(err) => {
                    error!("nativeEnqueueDownload storage error for eD2k: {err}");
                    return encode_enqueue_response(
                        &env,
                        EnqueueResponse::failure(format!("Download directory error: {err}")),
                    );
                }
            };
            let task = build_ed2k_task(
                &parsed_ed2k,
                &resolved_dir,
                payload
                    .max_connections
                    .unwrap_or(settings_snap.default_connections),
            );
            let task_id = task.id.clone();
            let ed2k_final_path = task.final_path.clone();
            let _ = app.storage.upsert_task(&task);
            bump_state_version();
            if let Some(first_mirror) = parsed_ed2k.http_mirrors.first() {
                let ed2k_hints = IntegrityHints {
                    aich_root_hash: parsed_ed2k.aich_root_hash.clone(),
                    mirrors: parsed_ed2k.http_mirrors.clone(),
                    piece_manifest: task.piece_manifest.clone(),
                    expected_checksum: task.expected_checksum.clone(),
                    expected_checksum_algo: Some(task.expected_checksum_algo),
                    ..IntegrityHints::default()
                };
                let req = CreateTaskRequest {
                    id: Some(task_id.clone()),
                    url: first_mirror.clone(),
                    file_name: Some(parsed_ed2k.file_name),
                    dest_dir: Some(resolved_dir),
                    protocol: DownloadProtocol::Ed2k,
                    mime_type: payload.mime_type.clone(),
                    max_connections: payload.max_connections,
                    custom_headers: primary_headers,
                    expected_checksum: task.expected_checksum,
                    expected_checksum_algo: task.expected_checksum_algo,
                    piece_manifest: task.piece_manifest,
                    integrity_hints: ed2k_hints,
                    source_video_id: None,
                    internal_hidden: false,
                    parent_task_id: None,
                    child_task_id: None,
                    storage_path: None,
                    known_total_bytes: Some(parsed_ed2k.file_size).filter(|&b| b > 0),
                    known_supports_range: Some(true),
                    known_etag: None,
                    known_last_modified: None,
                    yt_webpage_url: None,
                    yt_format_id: None,
                    is_audio_track: false,
                    needs_ytdlp_resolve: false,
                };
                return match app
                    .segment_engine
                    .create_and_start_task(app.runtime.handle(), req)
                {
                    Ok(created) => {
                        info!(
                            "nativeEnqueueDownload started eD2k mirror task_id={} protocol={:?} final_path='{}' url='{}'",
                            created.id,
                            created.protocol,
                            created.final_path,
                            truncate_url_for_log(&created.url)
                        );
                        encode_enqueue_response(&env, EnqueueResponse::success(created.id))
                    }
                    Err(err) => {
                        error!("nativeEnqueueDownload eD2k mirror start failed: {err}");
                        encode_enqueue_response(&env, EnqueueResponse::failure(err.to_string()))
                    }
                };
            }
            info!(
                "nativeEnqueueDownload stored eD2k task_id={} protocol={:?} final_path='{}' url='{}'",
                task_id,
                DownloadProtocol::Ed2k,
                ed2k_final_path,
                truncate_url_for_log(url_trimmed)
            );
            return encode_enqueue_response(&env, EnqueueResponse::success(task_id));
        }

        // 2. BitTorrent / Magnet / Aria2 protocol dispatch with automatic tracker injection
        if url_trimmed.to_ascii_lowercase().starts_with("magnet:?")
            || normalized_protocol == DownloadProtocol::Torrent
            || normalized_protocol == DownloadProtocol::Aria2
            || payload.torrent_base64.is_some()
        {
            let resolved_dir = match app.segment_engine.resolve_writable_dir(&preferred_dest_dir) {
                Ok((d, _)) => d,
                Err(err) => {
                    error!("nativeEnqueueDownload storage error for BitTorrent/aria2: {err}");
                    return encode_enqueue_response(
                        &env,
                        EnqueueResponse::failure(format!("Download directory error: {err}")),
                    );
                }
            };
            let trackers_csv = app.trackers.merged_bt_tracker_csv();
            let _ = app.aria2.ensure_daemon_running(
                &app.tools_dir,
                &resolved_dir,
                &settings_snap,
                &trackers_csv,
            );
            let aria2 = Arc::clone(&app.aria2);
            let task_id = payload
                .id
                .clone()
                .unwrap_or_else(|| format!("bt_{}", now_epoch_secs()));
            let task_id_ret = task_id.clone();
            let uris = vec![url_trimmed.to_string()];
            let max_conns = payload
                .max_connections
                .unwrap_or(settings_snap.default_connections);
            let torrent_b64 = payload.torrent_base64.clone();
            let bt_protocol = if normalized_protocol == DownloadProtocol::Aria2 {
                DownloadProtocol::Aria2
            } else {
                DownloadProtocol::Torrent
            };
            info!(
                "nativeEnqueueDownload dispatched task_id={} protocol={:?} final_path='{}' url='{}'",
                task_id_ret,
                bt_protocol,
                resolved_dir,
                truncate_url_for_log(url_trimmed)
            );

            app.runtime.spawn(async move {
                let res = if let Some(b64) = torrent_b64 {
                    aria2
                        .add_torrent_base64(&task_id, &b64, &resolved_dir, &trackers_csv)
                        .await
                } else {
                    aria2
                        .add_uri(&task_id, &uris, &resolved_dir, &trackers_csv, max_conns)
                        .await
                };
                if let Err(err) = res {
                    warn!("aria2 dispatch warning for {task_id}: {err}");
                }
            });
            bump_state_version();
            return encode_enqueue_response(&env, EnqueueResponse::success(task_id_ret));
        }

        // 3. Adaptive YouTube/Video + Audio pair -> download both streams & mux natively
        //    via C++20 FFmpeg 8.1.4 (`liboneforall_ffmpeg.so` loaded by `ffmpeg_bridge.rs`).
        //    Non-YouTube `.m3u8` playlists go directly to `hls_downloader.rs`; YouTube `m3u8_native`
        //    adaptive pairs delegate their HLS track to embedded `yt-dlp` staging and mux natively.
        let resolved_audio_url = if (normalized_protocol == DownloadProtocol::Hls
            || is_onion_url(url_trimmed))
            && !has_yt_context
        {
            None
        } else {
            payload
                .audio_url
                .filter(|s| !s.trim().is_empty())
                .or_else(|| payload.paired_audio_url.filter(|s| !s.trim().is_empty()))
                .filter(|a| {
                    has_yt_context
                        || normalize_download_protocol(DownloadProtocol::Http, a.trim(), None)
                            != DownloadProtocol::Hls
                })
        };

        if let Some(audio_url) = resolved_audio_url {
            let (resolved_dir, used_fallback) =
                match app.segment_engine.resolve_writable_dir(&preferred_dest_dir) {
                    Ok(pair) => pair,
                    Err(err) => {
                        error!("nativeEnqueueDownload storage error for adaptive pair: {err}");
                        return encode_enqueue_response(
                            &env,
                            EnqueueResponse::failure(format!("Download directory error: {err}")),
                        );
                    }
                };

            let raw_base = payload
                .file_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("media_{}.mp4", now_epoch_secs()));
            let adaptive_ext = resolve_enqueue_original_ext(
                payload.original_ext.as_deref(),
                payload.mime_type.as_deref(),
                url_trimmed,
                ".mp4",
            );
            let sanitized_base =
                sanitize_download_filename(&raw_base, DEFAULT_MAX_FILENAME_STEM_CHARS);
            let base_name = if sanitized_base.is_empty() {
                format!("media_{}{}", now_epoch_secs(), adaptive_ext)
            } else {
                enforce_preserved_extension(&sanitized_base, &adaptive_ext)
            };
            let raw_final_out = format!("{}/{}", resolved_dir.trim_end_matches('/'), base_name);
            let final_out = resolve_non_colliding_public_path(&raw_final_out);
            let clean_base_name = std::path::Path::new(&final_out)
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| base_name.clone());

            let v_id = payload
                .id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| app.segment_engine.next_generated_task_id());
            let a_id = app.segment_engine.next_generated_task_id();

            // Write intermediate `.video.part` and `.audio.part` temp files into private app
            // `mux_staging/` storage so Android Scoped Storage never hits EACCES and public
            // `Download/One for all/` only ever receives the clean final muxed `.mp4`!
            let _ = std::fs::create_dir_all(&app.mux_staging_dir);
            let staging_dir_str = app
                .mux_staging_dir
                .to_string_lossy()
                .trim_end_matches('/')
                .to_string();
            let video_part_path = format!("{staging_dir_str}/{v_id}.video.part");
            let audio_part_path = format!("{staging_dir_str}/{a_id}.audio.part");
            let audio_tmp = format!("{a_id}.audio.part");

            let mut effective_video_url = url_trimmed.to_string();
            let mut effective_video_fid = payload.yt_video_format_id.clone();
            let mut video_resolved_bytes: Option<u64> = None;
            let mut video_needs_resolve = is_ytdlp_resolve_uri(url_trimmed);
            if video_needs_resolve {
                if let Some(res_v) = app.media_fetcher.lookup_resolved_youtube_format(
                    source_video_id.as_deref(),
                    payload.yt_webpage_url.as_deref(),
                    effective_video_fid.as_deref(),
                    false,
                    url_trimmed,
                ) {
                    effective_video_url = res_v.url.clone();
                    if let Some(fid) = res_v.video_format_id.clone() {
                        effective_video_fid = Some(fid);
                    }
                    if res_v.content_length_bytes > 0 {
                        video_resolved_bytes = Some(res_v.content_length_bytes);
                    }
                    let res_has_ua = res_v
                        .required_headers
                        .keys()
                        .any(|k| k.eq_ignore_ascii_case("user-agent"));
                    if is_googlevideo_url(&effective_video_url) && res_has_ua {
                        primary_headers = sanitize_youtube_stream_headers(
                            &effective_video_url,
                            &res_v.required_headers,
                        );
                    } else {
                        for (k, v) in res_v.required_headers {
                            primary_headers.retain(|ek, _| !ek.eq_ignore_ascii_case(&k));
                            primary_headers.insert(k, v);
                        }
                        if is_googlevideo_url(&effective_video_url) {
                            primary_headers = sanitize_youtube_stream_headers(
                                &effective_video_url,
                                &primary_headers,
                            );
                        }
                    }
                    video_needs_resolve = false;
                }
            }

            let mut audio_trimmed_str = audio_url.trim().to_string();
            let mut effective_audio_fid = payload.yt_audio_format_id.clone();
            let mut audio_resolved_bytes: Option<u64> = None;
            let mut audio_needs_resolve = is_ytdlp_resolve_uri(&audio_trimmed_str);
            let mut audio_extra_headers = merged_headers.clone();
            if audio_needs_resolve {
                if let Some(res_a) = app.media_fetcher.lookup_resolved_youtube_format(
                    source_video_id.as_deref(),
                    payload.yt_webpage_url.as_deref(),
                    effective_audio_fid.as_deref(),
                    true,
                    &audio_trimmed_str,
                ) {
                    audio_trimmed_str = res_a
                        .audio_url
                        .clone()
                        .or_else(|| res_a.paired_audio_url.clone())
                        .unwrap_or_else(|| res_a.url.clone());
                    if let Some(fid) = res_a.audio_format_id.clone() {
                        effective_audio_fid = Some(fid);
                    }
                    let ab = res_a.content_length_bytes.max(res_a.total_bytes);
                    if ab > 0 {
                        audio_resolved_bytes = Some(ab);
                    }
                    let res_has_ua = res_a
                        .required_headers
                        .keys()
                        .any(|k| k.eq_ignore_ascii_case("user-agent"));
                    if is_googlevideo_url(&audio_trimmed_str) && res_has_ua {
                        audio_extra_headers = res_a.required_headers;
                    } else {
                        for (k, v) in res_a.required_headers {
                            audio_extra_headers.retain(|ek, _| !ek.eq_ignore_ascii_case(&k));
                            audio_extra_headers.insert(k, v);
                        }
                    }
                    audio_needs_resolve = false;
                }
            }
            let audio_trimmed = audio_trimmed_str.as_str();
            let audio_headers = if is_googlevideo_url(audio_trimmed) {
                sanitize_youtube_stream_headers(audio_trimmed, &audio_extra_headers)
            } else {
                audio_extra_headers
            };

            let is_gvs_pair = is_googlevideo_url(&effective_video_url)
                || is_googlevideo_url(audio_trimmed)
                || has_yt_context;
            let video_protocol = normalize_download_protocol(
                normalized_protocol,
                &effective_video_url,
                payload.mime_type.as_deref(),
            );
            let audio_protocol = normalize_download_protocol(
                if has_yt_context {
                    DownloadProtocol::YouTube
                } else {
                    DownloadProtocol::Http
                },
                audio_trimmed,
                None,
            );
            let v_ctx = app
                .media_fetcher
                .lookup_ytdlp_stream_context(&effective_video_url);
            let a_ctx = app.media_fetcher.lookup_ytdlp_stream_context(audio_trimmed);
            let audio_known_bytes = audio_resolved_bytes
                .or_else(|| a_ctx.as_ref().map(|c| c.total_bytes).filter(|&b| b > 0))
                .or_else(|| media_fetcher::extract_gvs_clen(audio_trimmed));
            let video_known_bytes = video_resolved_bytes
                .or_else(|| v_ctx.as_ref().map(|c| c.total_bytes).filter(|&b| b > 0))
                .or_else(|| media_fetcher::extract_gvs_clen(&effective_video_url))
                .or_else(|| {
                    payload.known_total_bytes.filter(|&b| b > 0).map(|total| {
                        let a_b = audio_known_bytes.unwrap_or(0);
                        if a_b > 0 && total > a_b {
                            total.saturating_sub(a_b)
                        } else {
                            total
                        }
                    })
                });

            let user_conns = payload
                .max_connections
                .unwrap_or_else(|| app.settings.read().default_connections)
                .clamp(1, 32);
            let serialize_gvs_pair = is_gvs_pair && app.segment_engine.should_serialize_gvs_pair();
            let audio_max_conns = if is_googlevideo_url(audio_trimmed) {
                Some(gvs_audio_connection_cap(
                    audio_trimmed,
                    audio_known_bytes.unwrap_or(0),
                    user_conns,
                ))
            } else if audio_needs_resolve || is_ytdlp_resolve_uri(audio_trimmed) {
                Some(compute_yt_audio_conns_for_size(audio_known_bytes.unwrap_or(0)))
            } else {
                Some((user_conns / 4).clamp(2, 4).min(user_conns))
            };
            // Always grant the YouTube video parent the exact user-selected connection budget
            // (never subtract audio_max_conns or clamp down below user_conns).
            let video_max_conns = Some(user_conns);

            // Parent visible task: shows clean non-colliding public `final_path` in UI,
            // writes raw video stream into private `mux_staging/<v_id>.video.part`
            let v_req = CreateTaskRequest {
                id: Some(v_id.clone()),
                url: effective_video_url,
                file_name: Some(clean_base_name),
                dest_dir: Some(resolved_dir.clone()),
                protocol: video_protocol,
                mime_type: payload.mime_type.clone(),
                max_connections: video_max_conns,
                custom_headers: primary_headers,
                expected_checksum: None,
                expected_checksum_algo: ChecksumAlgorithm::None,
                piece_manifest: None,
                integrity_hints: IntegrityHints::default(),
                source_video_id: source_video_id.clone(),
                internal_hidden: false,
                parent_task_id: None,
                child_task_id: Some(a_id.clone()),
                storage_path: Some(video_part_path.clone()),
                known_total_bytes: video_known_bytes,
                known_supports_range: payload.known_supports_range,
                known_etag: payload.etag.clone(),
                known_last_modified: payload.last_modified.clone(),
                yt_webpage_url: payload.yt_webpage_url.clone(),
                yt_format_id: effective_video_fid,
                is_audio_track: false,
                needs_ytdlp_resolve: video_needs_resolve,
            };
            // Hidden audio child task: writes into private `mux_staging/<a_id>.audio.part`
            let a_req = CreateTaskRequest {
                id: Some(a_id.clone()),
                url: audio_trimmed.to_string(),
                file_name: Some(audio_tmp),
                dest_dir: Some(staging_dir_str),
                protocol: audio_protocol,
                mime_type: None,
                max_connections: audio_max_conns,
                custom_headers: audio_headers,
                expected_checksum: None,
                expected_checksum_algo: ChecksumAlgorithm::None,
                piece_manifest: None,
                integrity_hints: IntegrityHints::default(),
                source_video_id,
                internal_hidden: true,
                parent_task_id: Some(v_id.clone()),
                child_task_id: None,
                storage_path: Some(audio_part_path.clone()),
                known_total_bytes: audio_known_bytes,
                known_supports_range: None,
                known_etag: None,
                known_last_modified: None,
                yt_webpage_url: payload.yt_webpage_url.clone(),
                yt_format_id: effective_audio_fid,
                is_audio_track: true,
                needs_ytdlp_resolve: audio_needs_resolve,
            };

            // Run adaptive video parent and hidden audio child concurrently so byte-1 progress
            // starts immediately (<500ms). Step back to serialized mode automatically if GVS
            // recently responded with HTTP 429 rate-limiting.
            let v_task = if serialize_gvs_pair {
                match app.segment_engine.create_task_deferred(v_req) {
                    Ok(t) => t,
                    Err(err) => {
                        error!("nativeEnqueueDownload failed creating deferred adaptive video parent task: {err}");
                        return encode_enqueue_response(&env, EnqueueResponse::failure(err.to_string()));
                    }
                }
            } else {
                match app
                    .segment_engine
                    .create_and_start_task(app.runtime.handle(), v_req)
                {
                    Ok(t) => t,
                    Err(err) => {
                        error!("nativeEnqueueDownload failed creating adaptive video parent task: {err}");
                        return encode_enqueue_response(&env, EnqueueResponse::failure(err.to_string()));
                    }
                }
            };

            let a_task = match app
                .segment_engine
                .create_and_start_task(app.runtime.handle(), a_req)
            {
                Ok(t) => t,
                Err(err) => {
                    error!("nativeEnqueueDownload failed creating hidden adaptive audio child: {err}");
                    let _ = app.segment_engine.delete_task(&v_task.id, true);
                    let _ = std::fs::remove_file(&video_part_path);
                    let _ = std::fs::remove_file(&audio_part_path);
                    return encode_enqueue_response(&env, EnqueueResponse::failure(err.to_string()));
                }
            };

            info!(
                "nativeEnqueueDownload enqueued single logical adaptive task: parent_id={} (conns={}, serialized_gvs={}) hidden_audio_child={} (conns={}) protocol={:?} final_path='{}' staging_v='{}' staging_a='{}' (fallback_dir={})",
                v_task.id,
                v_task.max_connections,
                serialize_gvs_pair,
                a_task.id,
                a_task.max_connections,
                v_task.protocol,
                final_out,
                video_part_path,
                audio_part_path,
                used_fallback
            );

            let engine_ref = Arc::clone(&app.segment_engine);
            let rt_handle = app.runtime.handle().clone();
            let v_id = v_task.id.clone();
            let a_id = a_task.id.clone();
            let v_part_cleanup = video_part_path;
            let a_part_cleanup = audio_part_path;
            let audio_done_rx = app.segment_engine.subscribe_task_completion(&a_id);
            let video_done_rx = app.segment_engine.subscribe_task_completion(&v_id);

            app.runtime.spawn(async move {
                // Phase 1: Deterministic handoff for serialized GVS adaptive pairs (only when
                // recently rate-limited with HTTP 429); otherwise video & audio run concurrently!
                let video_outcome: Result<Result<(), String>, tokio::sync::oneshot::error::RecvError> =
                    if serialize_gvs_pair {
                        tokio::pin!(audio_done_rx);
                        tokio::pin!(video_done_rx);
                        let audio_res = tokio::select! {
                            res = &mut audio_done_rx => Some(res),
                            v_res = &mut video_done_rx => {
                                // Parent was deleted, failed, or promoted to HLS while audio was running
                                let v_is_hls = engine_ref
                                    .snapshot_task_raw(&v_id)
                                    .map(|t| {
                                        t.protocol == DownloadProtocol::Hls
                                            && t.storage_path.is_none()
                                    })
                                    .unwrap_or(false);
                                if v_is_hls {
                                    let _ = engine_ref.delete_task(&a_id, true);
                                    let _ = std::fs::remove_file(&v_part_cleanup);
                                    let _ = std::fs::remove_file(&a_part_cleanup);
                                    engine_ref.clear_child_linkage(&v_id);
                                    info!(
                                        "Adaptive parent task {} self-healed to combined HLS; removed hidden audio child {}",
                                        v_id, a_id
                                    );
                                    return;
                                }
                                let reason = match v_res {
                                    Ok(Err(e)) if !e.trim().is_empty() => e,
                                    _ => "Adaptive parent task was cancelled".to_string(),
                                };
                                warn!(
                                    "Adaptive parent {} terminated while audio child {} was active ({}); aborting audio child",
                                    v_id, a_id, reason
                                );
                                let _ = engine_ref.delete_task(&a_id, true);
                                let _ = std::fs::remove_file(&v_part_cleanup);
                                let _ = std::fs::remove_file(&a_part_cleanup);
                                return;
                            }
                        };

                        match audio_res {
                            Some(Ok(Ok(()))) => {
                                // Verify hidden audio child is genuinely Completed AND staging file exists (> 0 bytes)
                                let a_snap = engine_ref.snapshot_task_raw(&a_id);
                                let audio_disk_ok = a_snap.as_ref().is_some_and(|a| {
                                    a.status == DownloadStatus::Completed
                                        && std::fs::metadata(a.active_disk_path())
                                            .map(|m| m.len() > 0)
                                            .unwrap_or(false)
                                });
                                if !audio_disk_ok {
                                    let err = "Hidden audio track completed without valid staging file"
                                        .to_string();
                                    warn!(
                                        "Adaptive audio child {} failed disk verification for parent {}: {}",
                                        a_id, v_id, err
                                    );
                                    engine_ref.fail_adaptive_parent_and_cleanup_child(&v_id, &a_id, &err);
                                    let _ = std::fs::remove_file(&v_part_cleanup);
                                    let _ = std::fs::remove_file(&a_part_cleanup);
                                    return;
                                }

                                let audio_bytes = a_snap.as_ref().map(|a| a.downloaded_bytes).unwrap_or(0);
                                let started = engine_ref.start_deferred_task(&rt_handle, &v_id);
                                if started {
                                    info!(
                                        "Deterministic adaptive handoff: audio child {} completed ({} bytes); started video parent {}",
                                        a_id, audio_bytes, v_id
                                    );
                                } else {
                                    let v_status = engine_ref
                                        .snapshot_task_raw(&v_id)
                                        .map(|t| t.status);
                                    if v_status != Some(DownloadStatus::Paused) {
                                        warn!(
                                            "Adaptive parent {} could not start after audio child {} completed (status={:?}); cleaning up",
                                            v_id, a_id, v_status
                                        );
                                        let _ = engine_ref.delete_task(&a_id, true);
                                        let _ = std::fs::remove_file(&v_part_cleanup);
                                        let _ = std::fs::remove_file(&a_part_cleanup);
                                        return;
                                    }
                                    info!(
                                        "Audio child {} completed ({} bytes) while parent {} is paused; waiting for user resume",
                                        a_id, audio_bytes, v_id
                                    );
                                }

                                // Phase 2: Await video parent's terminal oneshot directly
                                video_done_rx.await
                            }
                            Some(Ok(Err(err))) => {
                                let reason = if err.trim().is_empty() {
                                    "Adaptive audio stream failed".to_string()
                                } else {
                                    err
                                };
                                warn!(
                                    "Adaptive audio child {} failed before video parent {} started: {}; aborting pair",
                                    a_id, v_id, reason
                                );
                                engine_ref.fail_adaptive_parent_and_cleanup_child(&v_id, &a_id, &reason);
                                let _ = std::fs::remove_file(&v_part_cleanup);
                                let _ = std::fs::remove_file(&a_part_cleanup);
                                return;
                            }
                            _ => {
                                let reason = "Adaptive audio stream was cancelled".to_string();
                                warn!(
                                    "Adaptive audio child {} channel closed before video parent {} started; aborting pair",
                                    a_id, v_id
                                );
                                engine_ref.fail_adaptive_parent_and_cleanup_child(&v_id, &a_id, &reason);
                                let _ = std::fs::remove_file(&v_part_cleanup);
                                let _ = std::fs::remove_file(&a_part_cleanup);
                                return;
                            }
                        }
                    } else {
                        // Non-GVS adaptive pair: both video and audio run concurrently; abort both on first error
                        tokio::pin!(audio_done_rx);
                        tokio::pin!(video_done_rx);
                        let mut audio_finished = false;
                        let mut video_finished: Option<Result<Result<(), String>, _>> = None;
                        while !audio_finished || video_finished.is_none() {
                            tokio::select! {
                                res = &mut audio_done_rx, if !audio_finished => {
                                    match res {
                                        Ok(Ok(())) => {
                                            audio_finished = true;
                                        }
                                        Ok(Err(err)) => {
                                            let v_is_hls = engine_ref
                                                .snapshot_task_raw(&v_id)
                                                .map(|t| {
                                                    t.protocol == DownloadProtocol::Hls
                                                        && t.storage_path.is_none()
                                                })
                                                .unwrap_or(false);
                                            if !v_is_hls {
                                                let reason = if err.trim().is_empty() {
                                                    "Adaptive audio stream failed".to_string()
                                                } else {
                                                    err
                                                };
                                                engine_ref.fail_adaptive_parent_and_cleanup_child(&v_id, &a_id, &reason);
                                                let _ = std::fs::remove_file(&v_part_cleanup);
                                                let _ = std::fs::remove_file(&a_part_cleanup);
                                                return;
                                            }
                                            audio_finished = true;
                                        }
                                        Err(_) => {
                                            engine_ref.fail_adaptive_parent_and_cleanup_child(
                                                &v_id,
                                                &a_id,
                                                "Adaptive audio track was cancelled",
                                            );
                                            let _ = std::fs::remove_file(&v_part_cleanup);
                                            let _ = std::fs::remove_file(&a_part_cleanup);
                                            return;
                                        }
                                    }
                                }
                                res = &mut video_done_rx, if video_finished.is_none() => {
                                    let v_is_hls = engine_ref
                                        .snapshot_task_raw(&v_id)
                                        .map(|t| {
                                            t.protocol == DownloadProtocol::Hls
                                                && t.storage_path.is_none()
                                        })
                                        .unwrap_or(false);
                                    if v_is_hls {
                                        let _ = engine_ref.delete_task(&a_id, true);
                                        let _ = std::fs::remove_file(&v_part_cleanup);
                                        let _ = std::fs::remove_file(&a_part_cleanup);
                                        engine_ref.clear_child_linkage(&v_id);
                                        info!(
                                            "Adaptive parent task {} self-healed to combined HLS; removed hidden audio child {}",
                                            v_id, a_id
                                        );
                                        return;
                                    }
                                    if !matches!(res, Ok(Ok(()))) {
                                        let reason = match res {
                                            Ok(Err(e)) if !e.trim().is_empty() => e,
                                            _ => "Adaptive video stream failed".to_string(),
                                        };
                                        engine_ref.fail_adaptive_parent_and_cleanup_child(&v_id, &a_id, &reason);
                                        let _ = std::fs::remove_file(&v_part_cleanup);
                                        let _ = std::fs::remove_file(&a_part_cleanup);
                                        return;
                                    }
                                    video_finished = Some(res);
                                }
                            }
                        }
                        video_finished.unwrap_or(Ok(Ok(())))
                    };

                // Phase 3: Finalize video parent + hidden audio child -> ffmpeg or PendingMux
                let v_snap_opt = engine_ref.snapshot_task_raw(&v_id);
                if v_snap_opt
                    .as_ref()
                    .map(|t| t.protocol == DownloadProtocol::Hls && t.storage_path.is_none())
                    .unwrap_or(false)
                {
                    let _ = engine_ref.delete_task(&a_id, true);
                    let _ = std::fs::remove_file(&v_part_cleanup);
                    let _ = std::fs::remove_file(&a_part_cleanup);
                    engine_ref.clear_child_linkage(&v_id);
                    info!(
                        "Adaptive parent task {} self-healed to combined HLS; removed hidden audio child {}",
                        v_id, a_id
                    );
                    return;
                }

                match video_outcome {
                    Ok(Ok(())) => {
                        let a_snap_opt = engine_ref.snapshot_task_raw(&a_id);
                        match (v_snap_opt, a_snap_opt) {
                            (Some(v), Some(a))
                                if v.status == DownloadStatus::Completed
                                    && a.status == DownloadStatus::Completed =>
                            {
                                let actual_v_path = v.active_disk_path().to_string();
                                let actual_a_path = a.active_disk_path().to_string();
                                let v_len = std::fs::metadata(&actual_v_path)
                                    .map(|m| m.len())
                                    .unwrap_or(0);
                                let a_len = std::fs::metadata(&actual_a_path)
                                    .map(|m| m.len())
                                    .unwrap_or(0);
                                if v_len == 0 || a_len == 0 {
                                    let reason = format!(
                                        "Adaptive staging file missing before mux (video={v_len}B, audio={a_len}B)"
                                    );
                                    warn!("Parent {} failed pre-mux verification: {}", v_id, reason);
                                    engine_ref.fail_adaptive_parent_and_cleanup_child(
                                        &v_id, &a_id, &reason,
                                    );
                                    let _ = std::fs::remove_file(&v_part_cleanup);
                                    let _ = std::fs::remove_file(&a_part_cleanup);
                                    return;
                                }

                                let rt_handle = tokio::runtime::Handle::current();
                                info!(
                                    "Adaptive pair ready -> dispatching native FFmpeg 8.1.4 mux for parent={} + child={} (video={}B, audio={}B)",
                                    v_id, a_id, v_len, a_len
                                );
                                engine_ref.try_finalize_adaptive_pair(&rt_handle, &v_id, false);
                            }
                            (Some(_), _) => {
                                let reason =
                                    "Hidden audio track was not completed when video finished"
                                        .to_string();
                                warn!(
                                    "Adaptive parent {} completed without valid audio child {}; failing cleanly",
                                    v_id, a_id
                                );
                                engine_ref.fail_adaptive_parent_and_cleanup_child(
                                    &v_id, &a_id, &reason,
                                );
                                let _ = std::fs::remove_file(&v_part_cleanup);
                                let _ = std::fs::remove_file(&a_part_cleanup);
                            }
                            (None, _) => {
                                let _ = engine_ref.delete_task(&a_id, true);
                                let _ = std::fs::remove_file(&v_part_cleanup);
                                let _ = std::fs::remove_file(&a_part_cleanup);
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        let reason = if err.trim().is_empty() {
                            "Adaptive video stream failed".to_string()
                        } else {
                            err
                        };
                        warn!(
                            "Adaptive video parent {} failed ({}); cleaning up hidden audio child {} and staging files",
                            v_id, reason, a_id
                        );
                        if v_snap_opt.is_some() {
                            engine_ref.fail_adaptive_parent_and_cleanup_child(&v_id, &a_id, &reason);
                        } else {
                            let _ = engine_ref.delete_task(&a_id, true);
                        }
                        let _ = std::fs::remove_file(&v_part_cleanup);
                        let _ = std::fs::remove_file(&a_part_cleanup);
                    }
                    Err(_) => {
                        let _ = engine_ref.delete_task(&a_id, true);
                        let _ = std::fs::remove_file(&v_part_cleanup);
                        let _ = std::fs::remove_file(&a_part_cleanup);
                    }
                }
            });
            return encode_enqueue_response(&env, EnqueueResponse::success(v_task.id));
        }

        // 4. Standard segmented HTTP/HTTPS/QUIC/Orbot OR Native Rust Parallel HLS download
        // Consult 5-minute TTL probed_metadata_cache so paste-link downloads NEVER probe twice!
        let single_is_audio = is_youtube_audio_stream_url(url_trimmed)
            || effective_incoming_mime
                .as_deref()
                .map(|m| m.trim().to_ascii_lowercase().starts_with("audio/"))
                .unwrap_or(false)
            || parse_ytdlp_resolve_uri(url_trimmed).is_some_and(|(_, f)| {
                matches!(
                    f.as_str(),
                    "139" | "140" | "141" | "249" | "250" | "251" | "256" | "258" | "599" | "600"
                )
            });
        let mut single_needs_resolve = is_ytdlp_resolve_uri(url_trimmed);
        let mut resolved_single_fid = payload.yt_video_format_id.or(payload.yt_audio_format_id);
        let mut cached_probe = early_cached_probe;
        let mut effective_single_url = cached_probe
            .as_ref()
            .map(|p| p.resolved_url.trim())
            .filter(|u| !u.is_empty() && (u.starts_with("http://") || u.starts_with("https://")))
            .unwrap_or(url_trimmed)
            .to_string();
        if cached_probe.is_none()
            && !is_ytdlp_resolve_uri(&effective_single_url)
            && effective_single_url != url_trimmed
        {
            cached_probe = app.media_fetcher.lookup_probed_metadata(&effective_single_url);
        }
        let is_onion_single = is_onion_url(url_trimmed) || is_onion_url(&effective_single_url);
        let tor_enabled_now = app.network.is_orbot_enabled();
        if is_onion_single && !tor_enabled_now {
            return encode_enqueue_response(
                &env,
                EnqueueResponse::failure(
                    "Tor/Orbot switch is OFF — turn ON the top Tor/Orbot switch to access .onion links",
                ),
            );
        }
        if tor_enabled_now && !app.network.is_orbot_reachable() {
            return encode_enqueue_response(
                &env,
                EnqueueResponse::failure(
                    "Tor/Orbot switch is ON, but Orbot is not running/reachable — start Orbot or turn OFF the Tor switch",
                ),
            );
        }
        let effective_mime = effective_incoming_mime.or_else(|| {
            cached_probe
                .as_ref()
                .map(|p| p.mime_type.clone())
                .filter(|m| !m.trim().is_empty())
        });
        let mut known_total_bytes = payload
            .known_total_bytes
            .filter(|&b| b > 0)
            .or_else(|| cached_probe.as_ref().map(|p| p.total_bytes).filter(|&b| b > 0));
        let mut known_supports_range = payload
            .known_supports_range
            .or_else(|| cached_probe.as_ref().map(|p| p.supports_range))
            .or(if is_onion_single { Some(true) } else { None });
        if single_needs_resolve {
            if let Some(res_s) = app.media_fetcher.lookup_resolved_youtube_format(
                source_video_id.as_deref(),
                payload.yt_webpage_url.as_deref(),
                resolved_single_fid.as_deref(),
                single_is_audio,
                url_trimmed,
            ) {
                effective_single_url = res_s.url.clone();
                if let Some(fid) = if single_is_audio {
                    res_s.audio_format_id.clone()
                } else {
                    res_s.video_format_id.clone()
                } {
                    resolved_single_fid = Some(fid);
                }
                let rb = if single_is_audio {
                    res_s.content_length_bytes.max(res_s.total_bytes)
                } else {
                    res_s.content_length_bytes
                };
                if rb > 0 {
                    known_total_bytes = Some(rb);
                }
                known_supports_range = Some(!res_s.is_hls);
                let res_has_ua = res_s
                    .required_headers
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("user-agent"));
                if is_googlevideo_url(&effective_single_url) && res_has_ua {
                    primary_headers = sanitize_youtube_stream_headers(
                        &effective_single_url,
                        &res_s.required_headers,
                    );
                } else {
                    for (k, v) in res_s.required_headers {
                        primary_headers.retain(|ek, _| !ek.eq_ignore_ascii_case(&k));
                        primary_headers.insert(k, v);
                    }
                    if is_googlevideo_url(&effective_single_url) {
                        primary_headers =
                            sanitize_youtube_stream_headers(&effective_single_url, &primary_headers);
                    }
                }
                single_needs_resolve = false;
            }
        }
        let known_etag = payload
            .etag
            .clone()
            .filter(|s| is_strong_etag(s))
            .or_else(|| {
                cached_probe
                    .as_ref()
                    .and_then(|p| p.etag.clone())
                    .filter(|s| is_strong_etag(s))
            });
        let known_last_modified = payload
            .last_modified
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| cached_probe.as_ref().and_then(|p| p.last_modified.clone()));

        let effective_requested_name = payload
            .file_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                cached_probe
                    .as_ref()
                    .map(|p| p.filename.clone())
                    .filter(|s| !s.trim().is_empty())
            });
        let effective_orig_ext = payload
            .original_ext
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                cached_probe
                    .as_ref()
                    .map(|p| p.extension.as_str())
                    .filter(|s| !s.trim().is_empty())
            });
        let single_orig_ext = resolve_enqueue_original_ext(
            effective_orig_ext,
            effective_mime.as_deref(),
            &effective_single_url,
            "",
        );
        let resolved_dest_dir = app
            .segment_engine
            .resolve_writable_dir(&preferred_dest_dir)
            .ok()
            .map(|(d, _)| d);
        let dedup_single_name = if !universal_fetcher::is_youtube_host(&effective_single_url) {
            let needs_smart_name = match effective_requested_name.as_deref() {
                None => true,
                Some(n) => {
                    let trimmed = n.trim();
                    let stem = trimmed.rsplit_once('.').map(|(s, _)| s).unwrap_or(trimmed);
                    trimmed.is_empty() || universal_fetcher::is_generic_filename_stem(stem)
                }
            };
            if needs_smart_name {
                let uf_asset = universal_fetcher::lookup_asset(None, &effective_single_url);
                let asset_title = uf_asset
                    .as_ref()
                    .map(|a| a.filename.as_str())
                    .filter(|s| {
                        let stem = s.rsplit_once('.').map(|(st, _)| st).unwrap_or(s);
                        !stem.trim().is_empty() && !universal_fetcher::is_generic_filename_stem(stem)
                    });
                let tab_page_title = uf_asset
                    .as_ref()
                    .and_then(|a| universal_fetcher::get_tab_page_meta(&a.tab_id))
                    .map(|(_, pt, _)| pt)
                    .filter(|s| !s.trim().is_empty());
                let smart = universal_fetcher::resolve_best_filename(
                    &effective_single_url,
                    None,
                    asset_title,
                    tab_page_title.as_deref(),
                    effective_mime.as_deref().unwrap_or(""),
                    resolved_dest_dir.as_deref(),
                );
                let sanitized =
                    sanitize_download_filename(&smart, DEFAULT_MAX_FILENAME_STEM_CHARS);
                let final_name = if sanitized.is_empty() {
                    enforce_preserved_extension(&smart, &single_orig_ext)
                } else {
                    enforce_preserved_extension(&sanitized, &single_orig_ext)
                };
                if let Some(ref resolved_dir) = resolved_dest_dir {
                    let non_colliding = resolve_unique_output_path(resolved_dir, &final_name);
                    std::path::Path::new(&non_colliding)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                        .or(Some(final_name))
                } else {
                    Some(final_name)
                }
            } else {
                effective_requested_name.map(|raw_name| {
                    let sanitized =
                        sanitize_download_filename(&raw_name, DEFAULT_MAX_FILENAME_STEM_CHARS);
                    let enforced = if sanitized.is_empty() {
                        enforce_preserved_extension(&raw_name, &single_orig_ext)
                    } else {
                        enforce_preserved_extension(&sanitized, &single_orig_ext)
                    };
                    if let Some(ref resolved_dir) = resolved_dest_dir {
                        let non_colliding = resolve_unique_output_path(resolved_dir, &enforced);
                        if let Some(fname) = std::path::Path::new(&non_colliding)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .filter(|s| !s.is_empty())
                        {
                            return fname.to_string();
                        }
                    }
                    enforced
                })
            }
        } else {
            effective_requested_name.map(|raw_name| {
                let sanitized =
                    sanitize_download_filename(&raw_name, DEFAULT_MAX_FILENAME_STEM_CHARS);
                let enforced = if sanitized.is_empty() {
                    enforce_preserved_extension(&raw_name, &single_orig_ext)
                } else {
                    enforce_preserved_extension(&sanitized, &single_orig_ext)
                };
                if let Some(ref resolved_dir) = resolved_dest_dir {
                    let non_colliding = resolve_unique_output_path(resolved_dir, &enforced);
                    if let Some(fname) = std::path::Path::new(&non_colliding)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .filter(|s| !s.is_empty())
                    {
                        return fname.to_string();
                    }
                }
                enforced
            })
        };

        let hints = IntegrityHints {
            blake3_root_hex: payload.blake3_root_hex,
            bao_outboard_base64: payload.bao_outboard_base64,
            bt_v2_pieces_root_hex: payload.bt_v2_pieces_root_hex,
            bt_v2_leaf_hashes_hex: payload.bt_v2_leaf_hashes_hex,
            aich_root_hash: payload.aich_root_hash,
            mirrors: payload.mirrors,
            piece_manifest: payload.piece_manifest.clone(),
            expected_checksum: payload.expected_checksum.clone(),
            expected_checksum_algo: Some(payload.expected_checksum_algo),
        };
        let single_protocol = normalize_download_protocol(
            normalized_protocol,
            &effective_single_url,
            effective_mime.as_deref(),
        );
        let single_user_conns = payload
            .max_connections
            .unwrap_or_else(|| app.settings.read().default_connections)
            .clamp(1, 32);
        let single_max_conns = if single_is_audio && is_googlevideo_url(&effective_single_url) {
            Some(gvs_audio_connection_cap(
                &effective_single_url,
                known_total_bytes.unwrap_or(0),
                single_user_conns,
            ))
        } else if single_is_audio && single_needs_resolve {
            Some(compute_yt_audio_conns_for_size(
                known_total_bytes.unwrap_or(0),
            ))
        } else if single_protocol == DownloadProtocol::Http
            && !is_googlevideo_url(&effective_single_url)
            && !single_needs_resolve
            && !is_onion_single
        {
            let clamped = match known_total_bytes {
                Some(b) if b > 0 && b < 1_048_576 => 1,
                Some(b) if b >= 1_048_576 && b < 4 * 1_048_576 => single_user_conns.min(2).max(1),
                _ => single_user_conns,
            };
            Some(clamped)
        } else {
            Some(single_user_conns)
        };
        // Auto-resume existing Paused/Failed `.onion` tasks when their preserved staging `.ofapart`/`.part`
        // file still exists on disk and `Content-Length` matches (or is unknown) so retries never wipe progress.
        if is_onion_single && !has_yt_context {
            let target_canonical = canonicalize_media_url(&effective_single_url);
            let orig_canonical = canonicalize_media_url(url_trimmed);
            let requested_id = payload.id.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let resumable = app.segment_engine.snapshot_tasks().into_iter().find(|t| {
                if t.internal_hidden
                    || !matches!(t.status, DownloadStatus::Paused | DownloadStatus::Failed)
                {
                    return false;
                }
                let id_match = requested_id.is_some_and(|rid| rid == t.id);
                let url_canon = canonicalize_media_url(&t.url);
                let url_match = is_onion_url(&t.url)
                    && (url_canon == target_canonical || url_canon == orig_canonical);
                if !id_match && !url_match {
                    return false;
                }
                let staging_len = std::fs::metadata(t.active_disk_path())
                    .map(|m| m.len())
                    .unwrap_or(0);
                let size_ok = match known_total_bytes {
                    Some(kb) if kb > 0 && t.total_bytes > 0 => kb == t.total_bytes,
                    _ => true,
                };
                staging_len > 0 && size_ok
            });
            if let Some(existing) = resumable {
                let resumed_ok = if existing.url.trim() != effective_single_url.trim() {
                    app.segment_engine
                        .update_task_url(
                            app.runtime.handle(),
                            &existing.id,
                            &effective_single_url,
                            Some(primary_headers.clone()),
                            true,
                        )
                        .is_ok()
                } else {
                    app.segment_engine
                        .resume_task(app.runtime.handle(), &existing.id)
                        .is_ok()
                };
                if resumed_ok {
                    info!(
                        "nativeEnqueueDownload auto-resumed .onion task_id={} force_tor={} ({}/{} bytes preserved) url='{}'",
                        existing.id,
                        tor_enabled_now,
                        existing.downloaded_bytes,
                        existing.total_bytes,
                        truncate_url_for_log(&effective_single_url)
                    );
                    return encode_enqueue_response(&env, EnqueueResponse::success(existing.id));
                }
            }
        }

        let req = CreateTaskRequest {
            id: payload.id,
            url: effective_single_url,
            file_name: dedup_single_name,
            dest_dir: Some(preferred_dest_dir),
            protocol: single_protocol,
            mime_type: effective_mime,
            max_connections: single_max_conns,
            custom_headers: primary_headers,
            expected_checksum: payload.expected_checksum,
            expected_checksum_algo: payload.expected_checksum_algo,
            piece_manifest: payload.piece_manifest,
            integrity_hints: hints,
            source_video_id,
            internal_hidden: false,
            parent_task_id: None,
            child_task_id: None,
            storage_path: None,
            known_total_bytes: known_total_bytes.or(stored_size_hint),
            known_supports_range,
            known_etag,
            known_last_modified,
            yt_webpage_url: payload.yt_webpage_url.or(stored_fallback_page),
            yt_format_id: resolved_single_fid,
            is_audio_track: single_is_audio,
            needs_ytdlp_resolve: single_needs_resolve,
        };

        match app
            .segment_engine
            .create_and_start_task(app.runtime.handle(), req)
        {
            Ok(task) => {
                let forced_tor = app.network.is_orbot_enabled();
                if !universal_fetcher::is_youtube_host(&task.url) {
                    let route = match task.protocol {
                        DownloadProtocol::Hls => universal_fetcher::FetchRoute::HlsDash,
                        _ => universal_fetcher::FetchRoute::DirectHttp,
                    };
                    universal_fetcher::log_enqueue_telemetry(
                        &task.id,
                        route,
                        &task.custom_headers,
                    );
                }
                info!(
                    "nativeEnqueueDownload started task_id={} protocol={:?} conns={} onion={} force_tor={} known_bytes={} range={} final_path='{}' url='{}'",
                    task.id,
                    task.protocol,
                    task.max_connections,
                    is_onion_url(&task.url),
                    forced_tor,
                    task.total_bytes,
                    task.supports_range,
                    task.final_path,
                    truncate_url_for_log(&task.url)
                );
                encode_enqueue_response(&env, EnqueueResponse::success(task.id))
            }
            Err(err) => {
                error!("nativeEnqueueDownload failed: {err}");
                encode_enqueue_response(&env, EnqueueResponse::failure(err.to_string()))
            }
        }
    }));

    result.unwrap_or_else(|_| {
        error!("nativeEnqueueDownload caught unexpected Rust panic");
        std::ptr::null_mut()
    })
}

pub(crate) extern "system" fn native_pause_resume_jni(
    mut env: JNIEnv,
    _class: JClass,
    task_id: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return -1;
        };
        let Some(id) = read_jstring(&mut env, &task_id) else {
            return -2;
        };
        let Some(task) = app.segment_engine.snapshot_task(&id) else {
            return -3;
        };

        let rc = match task.status {
            DownloadStatus::Downloading | DownloadStatus::Verifying => {
                app.segment_engine.pause_task(&id)
            }
            DownloadStatus::Paused | DownloadStatus::Failed => {
                let is_onion_task = is_onion_url(&task.url);
                let live_tor = app.network.is_orbot_enabled();
                let staging_bytes = std::fs::metadata(task.active_disk_path())
                    .map(|m| m.len())
                    .unwrap_or(0);
                info!(
                    "nativePauseResume resuming task_id={} child_id={:?} onion={} force_tor={} preserved_bytes={}/{} staging_bytes={} url='{}'",
                    id,
                    task.child_task_id,
                    is_onion_task,
                    live_tor,
                    task.downloaded_bytes,
                    task.total_bytes,
                    staging_bytes,
                    truncate_url_for_log(&task.url)
                );
                let res = app.segment_engine.resume_task(app.runtime.handle(), &id);
                if res.is_ok() {
                    // Explicitly signal Kotlin DownloadFgService / snapshot listeners that active
                    // work resumed (re-acquiring WakeLock/WifiLock and foreground notification).
                    bump_state_version();
                }
                res
            }
            DownloadStatus::Completed => {
                // If a Completed adaptive parent lost its mux trigger after a previous audio error,
                // deterministically re-verify partner state and trigger PendingMux or child retry.
                if task.child_task_id.is_some() && task.pending_mux.is_none() {
                    app.segment_engine
                        .try_finalize_adaptive_pair(app.runtime.handle(), &id, true);
                    bump_state_version();
                }
                Ok(())
            }
        };
        if rc.is_ok() {
            bump_state_version();
            0
        } else {
            -4
        }
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_delete_tasks_jni(
    mut env: JNIEnv,
    _class: JClass,
    task_ids_json: JString,
    delete_files: jboolean,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return -1;
        };
        let Some(raw) = read_jstring(&mut env, &task_ids_json) else {
            return -2;
        };
        let Ok(ids) = serde_json::from_str::<Vec<String>>(&raw) else {
            return -3;
        };
        let remove_disk = delete_files == JNI_TRUE;
        for id in ids {
            let _ = app.segment_engine.delete_task(&id, remove_disk);
        }
        0
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_update_task_url_jni(
    mut env: JNIEnv,
    _class: JClass,
    task_id: JString,
    new_url: JString,
    headers_json: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return -1;
        };
        let Some(id) = read_jstring(&mut env, &task_id) else {
            return -2;
        };
        let Some(url) = read_jstring(&mut env, &new_url) else {
            return -3;
        };
        let headers = read_jstring(&mut env, &headers_json)
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| serde_json::from_str::<HashMap<String, String>>(&s).ok());

        match app
            .segment_engine
            .update_task_url(app.runtime.handle(), &id, &url, headers, true)
        {
            Ok(_) => 0,
            Err(err) => {
                error!("nativeUpdateTaskUrl error: {err}");
                -4
            }
        }
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_get_task_details_json_jni(
    mut env: JNIEnv,
    _class: JClass,
    task_id: JString,
) -> jbyteArray {
    let result = catch_unwind(AssertUnwindSafe(|| -> jbyteArray {
        let Some(app) = ENGINE.get() else {
            return std::ptr::null_mut();
        };
        let Some(id) = read_jstring(&mut env, &task_id) else {
            return std::ptr::null_mut();
        };
        let Some(mut task) = app.segment_engine.snapshot_task(&id) else {
            return std::ptr::null_mut();
        };
        crate::segment_engine::sanitize_task_for_json(&mut task);
        match serde_json::to_vec(&task) {
            Ok(bytes) => vec_to_jbyte_array(&env, &bytes),
            Err(_) => std::ptr::null_mut(),
        }
    }));

    result.unwrap_or(std::ptr::null_mut())
}

pub(crate) extern "system" fn native_set_orbot_enabled_jni(
    _env: JNIEnv,
    _class: JClass,
    enabled: jboolean,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return -1;
        };
        let flag = enabled == JNI_TRUE;
        let updated = {
            let mut s = app.settings.write();
            s.orbot_enabled = flag;
            s.clone()
        };
        if app.storage.save_settings(&updated).is_err() {
            return -2;
        }
        let _rt_guard = app.runtime.enter();
        if app.network.apply_settings(&updated).is_err() {
            return -3;
        }
        {
            let mut cache = app.settings_metrics_cache.write();
            cache.settings = updated;
            cache.tor_socks5h_enabled = flag;
        }
        bump_state_version();
        info!("Orbot SOCKS5h routing set to enabled={flag}");
        0
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_is_orbot_reachable_jni(
    _env: JNIEnv,
    _class: JClass,
) -> jboolean {
    let result = catch_unwind(AssertUnwindSafe(|| -> jboolean {
        let reachable = ENGINE
            .get()
            .is_some_and(|app| app.network.is_orbot_reachable());
        if reachable {
            JNI_TRUE
        } else {
            JNI_FALSE
        }
    }));

    result.unwrap_or(JNI_FALSE)
}

pub(crate) extern "system" fn native_on_network_changed_jni(
    _env: JNIEnv,
    _class: JClass,
    network_type: jint,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            info!("OneForAllRust: Network change signal received before engine init; ignoring cleanly");
            return 0;
        };
        let _rt_guard = app.runtime.enter();
        let net_type = NetworkType::from_code(network_type);
        let gen = app.network.notify_network_changed(net_type);
        bump_state_version();
        info!("OneForAllRust: Network change signal processed (type={net_type:?}, gen={gen})");
        0
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_on_network_available_jni(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            info!("OneForAllRust: Network available signal received before engine init; ignoring cleanly");
            return 0;
        };
        let _rt_guard = app.runtime.enter();
        let cur_type = app.network.network_type();
        let gen = app.network.notify_network_available();
        bump_state_version();
        info!("OneForAllRust: Network available signal processed (type={cur_type:?}, gen={gen})");
        0
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_get_downloads_json_jni(
    env: JNIEnv,
    _class: JClass,
) -> jbyteArray {
    let result = catch_unwind(AssertUnwindSafe(|| -> jbyteArray {
        let mut tasks = ENGINE
            .get()
            .map(|app| app.segment_engine.snapshot_tasks())
            .unwrap_or_default();
        for task in &mut tasks {
            crate::segment_engine::sanitize_task_for_json(task);
        }
        match serde_json::to_vec(&tasks) {
            Ok(bytes) => vec_to_jbyte_array(&env, &bytes),
            Err(_) => std::ptr::null_mut(),
        }
    }));

    result.unwrap_or(std::ptr::null_mut())
}

pub(crate) extern "system" fn native_get_settings_json_jni(
    env: JNIEnv,
    _class: JClass,
) -> jbyteArray {
    let result = catch_unwind(AssertUnwindSafe(|| -> jbyteArray {
        let mut settings = ENGINE
            .get()
            .map(|app| app.settings.read().clone())
            .unwrap_or_default();
        settings.continue_downloads_screen_off = true;
        match serde_json::to_vec(&settings) {
            Ok(bytes) => vec_to_jbyte_array(&env, &bytes),
            Err(_) => std::ptr::null_mut(),
        }
    }));

    result.unwrap_or(std::ptr::null_mut())
}

/// Batched Settings + storage/cache/AdBlock/Orbot snapshot for instant Frame-1 Settings rendering.
/// When `refresh_blocking == JNI_FALSE`, returns the in-memory cached metrics immediately with zero
/// disk/socket I/O and triggers a single-flight background refresh if stale (> 10s).
/// When `refresh_blocking == JNI_TRUE`, MUST be invoked on a background IO thread (`Dispatchers.IO`).
pub(crate) extern "system" fn native_get_settings_snapshot_json_jni(
    env: JNIEnv,
    _class: JClass,
    refresh_blocking: jboolean,
) -> jbyteArray {
    let result = catch_unwind(AssertUnwindSafe(|| -> jbyteArray {
        let Some(app) = ENGINE.get() else {
            let empty = CachedSettingsMetrics::default();
            return match serde_json::to_vec(&empty) {
                Ok(bytes) => vec_to_jbyte_array(&env, &bytes),
                Err(_) => std::ptr::null_mut(),
            };
        };

        let snapshot = if refresh_blocking == JNI_TRUE {
            app.refresh_settings_metrics_sync()
        } else {
            let mut cached = app.settings_metrics_cache.read().clone();
            let mut live_settings = app.settings.read().clone();
            live_settings.continue_downloads_screen_off = true;
            cached.settings = live_settings;
            cached.quic_enabled = app.network.is_quic_available();
            cached.tor_socks5h_enabled = app.network.is_orbot_enabled();
            cached.adblock_rules_loaded = app.adblock.rules_count();
            let age = now_epoch_secs().saturating_sub(cached.metrics_updated_at_epoch);
            if cached.metrics_updated_at_epoch == 0 || age >= SETTINGS_METRICS_TTL_SECS {
                app.spawn_settings_metrics_refresh_if_idle();
            }
            cached
        };

        match serde_json::to_vec(&snapshot) {
            Ok(bytes) => vec_to_jbyte_array(&env, &bytes),
            Err(_) => std::ptr::null_mut(),
        }
    }));

    result.unwrap_or(std::ptr::null_mut())
}

fn apply_settings_json_impl(mut env: JNIEnv, settings_json: JString) -> i32 {
    let Some(app) = ENGINE.get() else {
        return -1;
    };
    let Some(raw) = read_jstring(&mut env, &settings_json) else {
        return -2;
    };
    let Ok(mut parsed) = serde_json::from_str::<AppSettings>(&raw) else {
        return -3;
    };
    parsed.sanitize();
    parsed.continue_downloads_screen_off = true;

    if app.storage.save_settings(&parsed).is_err() {
        return -4;
    }
    let _rt_guard = app.runtime.enter();
    if app.network.apply_settings(&parsed).is_err() {
        return -5;
    }
    app.segment_engine
        .update_concurrency_limit(parsed.max_concurrent_downloads);
    app.adblock
        .set_global_enabled(parsed.adblock_global_enabled);
    app.adblock
        .sync_whitelist_from_settings(&parsed.adblock_disabled_domains);
    {
        let mut cache = app.settings_metrics_cache.write();
        cache.settings = parsed.clone();
        cache.quic_enabled = app.network.is_quic_available();
        cache.tor_socks5h_enabled = app.network.is_orbot_enabled();
        cache.adblock_rules_loaded = app.adblock.rules_count();
    }
    *app.settings.write() = parsed;
    bump_state_version();
    0
}

pub(crate) extern "system" fn native_save_settings_json_jni(
    env: JNIEnv,
    _class: JClass,
    settings_json: JString,
) -> jint {
    catch_unwind(AssertUnwindSafe(|| apply_settings_json_impl(env, settings_json))).unwrap_or(-99)
}

pub(crate) extern "system" fn native_update_settings_json_jni(
    env: JNIEnv,
    _class: JClass,
    settings_json: JString,
) -> jint {
    catch_unwind(AssertUnwindSafe(|| apply_settings_json_impl(env, settings_json))).unwrap_or(-99)
}

pub(crate) extern "system" fn native_adblock_should_block_jni(
    mut env: JNIEnv,
    _class: JClass,
    url: JString,
    source_url: JString,
    resource_type: JString,
) -> jboolean {
    let result = catch_unwind(AssertUnwindSafe(|| -> jboolean {
        let Some(app) = ENGINE.get() else {
            return JNI_FALSE;
        };
        let Some(req_url) = read_jstring(&mut env, &url) else {
            return JNI_FALSE;
        };
        let src_url = read_jstring(&mut env, &source_url).unwrap_or_default();
        let res_type = read_jstring(&mut env, &resource_type).unwrap_or_else(|| "other".into());
        let global_enabled = app.settings.read().adblock_global_enabled;

        if app
            .adblock
            .should_block_request(global_enabled, &req_url, &src_url, &res_type)
        {
            JNI_TRUE
        } else {
            JNI_FALSE
        }
    }));

    result.unwrap_or(JNI_FALSE)
}

pub(crate) extern "system" fn native_adblock_cosmetic_jni(
    mut env: JNIEnv,
    _class: JClass,
    url: JString,
) -> jbyteArray {
    let result = catch_unwind(AssertUnwindSafe(|| -> jbyteArray {
        let Some(app) = ENGINE.get() else {
            return std::ptr::null_mut();
        };
        let Some(page_url) = read_jstring(&mut env, &url) else {
            return std::ptr::null_mut();
        };
        let global_enabled = app.settings.read().adblock_global_enabled;
        let payload = app
            .adblock
            .get_cosmetic_resources(global_enabled, &page_url);
        match serde_json::to_vec(&payload) {
            Ok(bytes) => vec_to_jbyte_array(&env, &bytes),
            Err(_) => std::ptr::null_mut(),
        }
    }));

    result.unwrap_or(std::ptr::null_mut())
}

pub(crate) extern "system" fn native_set_site_adblock_jni(
    mut env: JNIEnv,
    _class: JClass,
    domain: JString,
    enabled: jboolean,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return -1;
        };
        let Some(dom) = read_jstring(&mut env, &domain) else {
            return -2;
        };
        match app
            .adblock
            .set_site_adblock_enabled(&dom, enabled == JNI_TRUE)
        {
            Ok(updated_disabled) => {
                app.settings.write().adblock_disabled_domains = updated_disabled;
                bump_state_version();
                0
            }
            Err(_) => -3,
        }
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_refresh_adblock_filters_jni(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return -1;
        };
        let settings_snap = app.settings.read().clone();
        match app
            .runtime
            .block_on(async { app.adblock.refresh_filter_lists(&app.network, &settings_snap).await })
        {
            Ok(count) => {
                bump_state_version();
                count as i32
            }
            Err(_) => -2,
        }
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_fetch_media_formats_jni(
    mut env: JNIEnv,
    _class: JClass,
    page_url: JString,
    sniffed_urls_json: JString,
) -> jbyteArray {
    let result = catch_unwind(AssertUnwindSafe(|| -> jbyteArray {
        let Some(app) = ENGINE.get() else {
            return std::ptr::null_mut();
        };
        let Some(url) = read_jstring(&mut env, &page_url) else {
            return std::ptr::null_mut();
        };
        let sniffed: Vec<SniffedMediaInput> = read_jstring(&mut env, &sniffed_urls_json)
            .map(|s| {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Vec::new();
                }
                if let Ok(entries) = serde_json::from_str::<Vec<SniffedMediaInput>>(trimmed) {
                    entries
                } else if let Ok(urls) = serde_json::from_str::<Vec<String>>(trimmed) {
                    urls.into_iter()
                        .map(|u| SniffedMediaInput {
                            url: u,
                            mime_type: None,
                            referer: None,
                            origin: None,
                            cookie: None,
                            user_agent: None,
                            video_id: None,
                            hls_manifest_url: None,
                            navigation_generation: None,
                            total_bytes: 0,
                            page_title: None,
                        })
                        .collect()
                } else if let Ok(single) = serde_json::from_str::<SniffedMediaInput>(trimmed) {
                    vec![single]
                } else {
                    Vec::new()
                }
            })
            .unwrap_or_default();
        let settings_snap = app.settings.read().clone();

        let media_res = app.runtime.block_on(async {
            app.media_fetcher
                .fetch_media_formats(&url, &sniffed, &settings_snap)
                .await
        });

        match serde_json::to_vec(&media_res) {
            Ok(bytes) => vec_to_jbyte_array(&env, &bytes),
            Err(_) => std::ptr::null_mut(),
        }
    }));

    result.unwrap_or(std::ptr::null_mut())
}

pub(crate) extern "system" fn native_ingest_browser_yt_player_json_jni(
    mut env: JNIEnv,
    _class: JClass,
    video_id: JString,
    webpage_url: JString,
    player_response_json: JString,
) -> jstring {
    let result = catch_unwind(AssertUnwindSafe(|| -> jstring {
        let Some(app) = ENGINE.get() else {
            return str_to_jstring(&env, r#"{"error":"Engine not initialized"}"#);
        };
        let vid = read_jstring(&mut env, &video_id).unwrap_or_default();
        let url = read_jstring(&mut env, &webpage_url).unwrap_or_default();
        let Some(raw_json) = read_jstring(&mut env, &player_response_json) else {
            return str_to_jstring(&env, r#"{"error":"Missing browser playerResponse JSON"}"#);
        };
        match app.media_fetcher.ingest_browser_player_json(
            &vid,
            &url,
            &raw_json,
            app.runtime.handle(),
        ) {
            Ok(parsed) => match serde_json::to_string(&parsed) {
                Ok(json_str) => str_to_jstring(&env, &json_str),
                Err(_) => str_to_jstring(
                    &env,
                    r#"{"error":"Failed to serialize browser player formats"}"#,
                ),
            },
            Err(err_msg) => {
                let err_obj = serde_json::json!({ "error": err_msg });
                str_to_jstring(&env, &err_obj.to_string())
            }
        }
    }));

    result.unwrap_or(std::ptr::null_mut())
}

pub(crate) extern "system" fn native_update_youtube_session_jni(
    mut env: JNIEnv,
    _class: JClass,
    video_id: JString,
    visitor_data: JString,
    po_token: JString,
    cookies: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let vid = read_jstring(&mut env, &video_id).unwrap_or_default();
        let visitor = read_jstring(&mut env, &visitor_data).unwrap_or_default();
        let pot = read_jstring(&mut env, &po_token).unwrap_or_default();
        let cookie = read_jstring(&mut env, &cookies).unwrap_or_default();
        crate::youtube_innertube::update_youtube_session(&vid, &visitor, &pot, &cookie);
        0
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_ingest_live_youtube_stream_jni(
    mut env: JNIEnv,
    _class: JClass,
    video_id: JString,
    stream_url: JString,
    user_agent: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let vid = read_jstring(&mut env, &video_id).unwrap_or_default();
        let stream = read_jstring(&mut env, &stream_url).unwrap_or_default();
        let ua = read_jstring(&mut env, &user_agent).unwrap_or_default();
        if let Some(app) = ENGINE.get() {
            app.media_fetcher.on_live_youtube_stream_ingested(
                &vid,
                &stream,
                &ua,
                Some(app.runtime.handle()),
            )
        } else {
            let outcome =
                crate::youtube_innertube::ingest_live_youtube_stream(&vid, &stream, &ua);
            if outcome.captured_new_pot {
                1
            } else {
                0
            }
        }
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_cancel_active_media_fetch_jni(
    mut env: JNIEnv,
    _class: JClass,
    tab_id: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return 0;
        };
        let tab = read_jstring(&mut env, &tab_id).unwrap_or_default();
        app.media_fetcher.cancel_active_youtube_fetch();
        info!("nativeCancelActiveMediaFetch aborted active YouTube fetch (tab='{tab}')");
        0
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_clear_tab_media_jni(
    mut env: JNIEnv,
    _class: JClass,
    tab_id: JString,
    new_nav_generation: jlong,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return 0;
        };
        let tab = read_jstring(&mut env, &tab_id).unwrap_or_default();
        let nav_gen = if new_nav_generation > 0 {
            new_nav_generation as u64
        } else {
            0
        };
        app.media_fetcher.clear_tab_media(&tab, nav_gen);
        universal_fetcher::clear_tab_assets(&tab);
        0
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_mark_url_rejected_403_jni(
    mut env: JNIEnv,
    _class: JClass,
    url: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return 0;
        };
        let Some(url_str) = read_jstring(&mut env, &url) else {
            return -1;
        };
        let trimmed = url_str.trim();
        if trimmed.is_empty() {
            return 0;
        }
        app.media_fetcher.mark_url_rejected_403(trimmed);
        info!("nativeMarkUrlRejected403 demoted failing mirror url='{}'", trimmed);
        0
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_probe_download_url_jni(
    mut env: JNIEnv,
    _class: JClass,
    url: JString,
    headers_json: JString,
) -> jstring {
    let result = catch_unwind(AssertUnwindSafe(|| -> jstring {
        let Some(app) = ENGINE.get() else {
            let err_json = r#"{"ok":false,"is_media_page":false,"title":"","filename":"","base_name":"","extension":"","mime_type":"","total_bytes":0,"supports_range":false,"resolved_url":"","formats":[],"error":"Engine not initialized"}"#;
            return str_to_jstring(&env, err_json);
        };
        let Some(url_str) = read_jstring(&mut env, &url) else {
            let err_json = r#"{"ok":false,"is_media_page":false,"title":"","filename":"","base_name":"","extension":"","mime_type":"","total_bytes":0,"supports_range":false,"resolved_url":"","formats":[],"error":"Invalid URL string"}"#;
            return str_to_jstring(&env, err_json);
        };
        let headers_opt = read_jstring(&mut env, &headers_json).filter(|s| !s.trim().is_empty());
        let settings_snap = app.settings.read().clone();

        let probe_res: UrlProbeResult = app.runtime.block_on(async {
            app.media_fetcher
                .probe_download_url(&url_str, headers_opt.as_deref(), &settings_snap)
                .await
        });

        match serde_json::to_string(&probe_res) {
            Ok(json_str) => str_to_jstring(&env, &json_str),
            Err(_) => str_to_jstring(
                &env,
                r#"{"ok":false,"is_media_page":false,"title":"","filename":"","base_name":"","extension":"","mime_type":"","total_bytes":0,"supports_range":false,"resolved_url":"","formats":[],"error":"Serialization failed"}"#,
            ),
        }
    }));

    result.unwrap_or(std::ptr::null_mut())
}

pub(crate) extern "system" fn native_ingest_browser_asset_json_jni(
    mut env: JNIEnv,
    _class: JClass,
    tab_id: JString,
    asset_json: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(tab) = read_jstring(&mut env, &tab_id) else {
            return 0;
        };
        let Some(raw) = read_jstring(&mut env, &asset_json) else {
            return 0;
        };
        universal_fetcher::ingest_browser_assets_json(&tab, &raw) as i32
    }));
    result.unwrap_or(0)
}

pub(crate) extern "system" fn native_get_browser_asset_by_url_json_jni(
    mut env: JNIEnv,
    _class: JClass,
    tab_id: JString,
    url: JString,
) -> jbyteArray {
    let result = catch_unwind(AssertUnwindSafe(|| -> jbyteArray {
        let tab = read_jstring(&mut env, &tab_id).unwrap_or_default();
        let target_url = read_jstring(&mut env, &url).unwrap_or_default();
        let json = universal_fetcher::get_browser_asset_by_url_json(&tab, &target_url);
        vec_to_jbyte_array(&env, json.as_bytes())
    }));
    result.unwrap_or(std::ptr::null_mut())
}

pub(crate) extern "system" fn native_ingest_browser_assets_batch_jni(
    mut env: JNIEnv,
    _class: JClass,
    tab_id: JString,
    page_url: JString,
    page_title: JString,
    batch_json: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(tab) = read_jstring(&mut env, &tab_id) else {
            return 0;
        };
        let p_url = read_jstring(&mut env, &page_url).unwrap_or_default();
        let p_title = read_jstring(&mut env, &page_title).unwrap_or_default();
        let Some(raw) = read_jstring(&mut env, &batch_json) else {
            return 0;
        };
        universal_fetcher::ingest_browser_assets_batch(&tab, &p_url, &p_title, &raw) as i32
    }));
    result.unwrap_or(0)
}

pub(crate) extern "system" fn native_get_browser_assets_json_jni(
    mut env: JNIEnv,
    _class: JClass,
    tab_id: JString,
) -> jbyteArray {
    let result = catch_unwind(AssertUnwindSafe(|| -> jbyteArray {
        let tab = read_jstring(&mut env, &tab_id).unwrap_or_default();
        let json = universal_fetcher::get_browser_assets_json(&tab);
        vec_to_jbyte_array(&env, json.as_bytes())
    }));
    result.unwrap_or(std::ptr::null_mut())
}

#[derive(Deserialize)]
struct BatchEnqueueRequest {
    #[serde(default, alias = "assetIds", alias = "ids")]
    asset_ids: Vec<String>,
    #[serde(default, alias = "maxConnections")]
    max_connections: Option<u8>,
}

#[derive(Serialize)]
struct BatchEnqueueResponse {
    ok: bool,
    enqueued: usize,
    #[serde(rename = "taskIds")]
    task_ids: Vec<String>,
    errors: Vec<String>,
}

pub(crate) extern "system" fn native_enqueue_batch_downloads_json_jni(
    mut env: JNIEnv,
    _class: JClass,
    tab_id: JString,
    payload_json: JString,
    force_tor: jboolean,
) -> jbyteArray {
    let result = catch_unwind(AssertUnwindSafe(|| -> jbyteArray {
        let Some(app) = ENGINE.get() else {
            let err = serde_json::to_string(&BatchEnqueueResponse {
                ok: false,
                enqueued: 0,
                task_ids: Vec::new(),
                errors: vec!["Rust engine is not initialized".to_string()],
            })
            .unwrap_or_else(|_| r#"{"ok":false,"enqueued":0,"taskIds":[],"errors":["uninit"]}"#.to_string());
            return vec_to_jbyte_array(&env, err.as_bytes());
        };
        let tab = read_jstring(&mut env, &tab_id).unwrap_or_default();
        let raw_payload = read_jstring(&mut env, &payload_json).unwrap_or_default();
        let trimmed = raw_payload.trim();
        let (asset_ids, max_conns_opt): (Vec<String>, Option<u8>) = if trimmed.starts_with('[') {
            (
                serde_json::from_str::<Vec<String>>(trimmed).unwrap_or_default(),
                None,
            )
        } else {
            match serde_json::from_str::<BatchEnqueueRequest>(trimmed) {
                Ok(req) => (req.asset_ids, req.max_connections),
                Err(_) => (Vec::new(), None),
            }
        };

        let tor_enabled = force_tor == JNI_TRUE || app.network.is_orbot_enabled();
        let assets = universal_fetcher::resolve_batch_assets(&tab, &asset_ids);
        let settings_snap = app.settings.read().clone();
        let dest_dir = settings_snap.default_download_dir.clone();
        let default_conns = max_conns_opt
            .unwrap_or(settings_snap.default_connections)
            .clamp(1, 32);

        let mut task_ids = Vec::with_capacity(assets.len());
        let mut errors = Vec::new();

        for asset in assets {
            if universal_fetcher::is_youtube_host(&asset.url) {
                errors.push("Skipped YouTube asset in batch universal queue".to_string());
                continue;
            }
            if is_onion_url(&asset.url) && !tor_enabled {
                errors.push("Turn ON Tor/Orbot switch to download .onion assets".to_string());
                continue;
            }
            let clean_hdrs = strip_poisoned_browser_headers(&asset.headers);
            let mime_opt = (!asset.mime_type.is_empty()).then_some(asset.mime_type.clone());
            let proto = normalize_download_protocol(
                match asset.kind {
                    universal_fetcher::AssetKind::Hls => DownloadProtocol::Hls,
                    _ => DownloadProtocol::Http,
                },
                &asset.url,
                mime_opt.as_deref(),
            );
            let fallback_page = if !asset.page_url.is_empty() {
                Some(asset.page_url.clone())
            } else if !asset.iframe_url.is_empty() {
                Some(asset.iframe_url.clone())
            } else {
                None
            };
            let tab_page_title = universal_fetcher::get_tab_page_meta(&tab)
                .map(|(_, pt, _)| pt)
                .filter(|s| !s.trim().is_empty());
            let resolved_batch_dir = app
                .segment_engine
                .resolve_writable_dir(&dest_dir)
                .ok()
                .map(|(d, _)| d);
            let batch_file_name = {
                let raw = asset.filename.trim();
                let stem = raw.rsplit_once('.').map(|(s, _)| s).unwrap_or(raw);
                if raw.is_empty() || universal_fetcher::is_generic_filename_stem(stem) {
                    Some(universal_fetcher::resolve_best_filename(
                        &asset.url,
                        None,
                        None,
                        tab_page_title.as_deref(),
                        mime_opt.as_deref().unwrap_or(""),
                        resolved_batch_dir.as_deref(),
                    ))
                } else {
                    Some(raw.to_string())
                }
            };
            let req = CreateTaskRequest {
                id: None,
                url: asset.url.clone(),
                file_name: batch_file_name,
                dest_dir: Some(dest_dir.clone()),
                protocol: proto,
                mime_type: mime_opt,
                max_connections: Some(default_conns),
                custom_headers: clean_hdrs.clone(),
                expected_checksum: None,
                expected_checksum_algo: ChecksumAlgorithm::None,
                piece_manifest: None,
                integrity_hints: IntegrityHints::default(),
                source_video_id: None,
                internal_hidden: false,
                parent_task_id: None,
                child_task_id: None,
                storage_path: None,
                known_total_bytes: (asset.size_bytes > 0).then_some(asset.size_bytes),
                known_supports_range: (asset.size_bytes > 0).then_some(true),
                known_etag: None,
                known_last_modified: None,
                yt_webpage_url: fallback_page,
                yt_format_id: None,
                is_audio_track: asset.kind == universal_fetcher::AssetKind::Audio,
                needs_ytdlp_resolve: false,
            };
            match app
                .segment_engine
                .create_and_start_task(app.runtime.handle(), req)
            {
                Ok(task) => {
                    let route = match task.protocol {
                        DownloadProtocol::Hls => universal_fetcher::FetchRoute::HlsDash,
                        _ => universal_fetcher::FetchRoute::DirectHttp,
                    };
                    universal_fetcher::log_enqueue_telemetry(&task.id, route, &task.custom_headers);
                    task_ids.push(task.id);
                }
                Err(err) => {
                    errors.push(err.to_string());
                }
            }
        }

        let resp = BatchEnqueueResponse {
            ok: !task_ids.is_empty() || errors.is_empty(),
            enqueued: task_ids.len(),
            task_ids,
            errors,
        };
        let out_json = serde_json::to_string(&resp)
            .unwrap_or_else(|_| r#"{"ok":false,"enqueued":0,"taskIds":[],"errors":["ser"]}"#.to_string());
        vec_to_jbyte_array(&env, out_json.as_bytes())
    }));
    result.unwrap_or(std::ptr::null_mut())
}

pub(crate) extern "system" fn native_rename_task_jni(
    mut env: JNIEnv,
    _class: JClass,
    task_id: JString,
    new_name: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return -1;
        };
        let Some(id) = read_jstring(&mut env, &task_id) else {
            return -2;
        };
        let Some(requested_name) = read_jstring(&mut env, &new_name) else {
            return -3;
        };
        match app.segment_engine.rename_task(&id, &requested_name) {
            Ok(final_name) => {
                info!("nativeRenameTask updated task_id={id} -> '{final_name}'");
                0
            }
            Err(err) => {
                warn!("nativeRenameTask failed for {id}: {err}");
                -4
            }
        }
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_parse_and_cache_ytdlp_json_jni(
    mut env: JNIEnv,
    _class: JClass,
    source_url: JString,
    raw_json: JString,
) -> jstring {
    let result = catch_unwind(AssertUnwindSafe(|| -> jstring {
        let Some(app) = ENGINE.get() else {
            return str_to_jstring(&env, r#"{"error":"Engine not initialized"}"#);
        };
        let Some(url_str) = read_jstring(&mut env, &source_url) else {
            return str_to_jstring(&env, r#"{"error":"Invalid source URL"}"#);
        };
        let Some(raw_str) = read_jstring(&mut env, &raw_json) else {
            return str_to_jstring(&env, r#"{"error":"Invalid raw yt-dlp JSON"}"#);
        };

        match app
            .media_fetcher
            .parse_and_cache_ytdlp_json(&url_str, &raw_str)
        {
            Ok(parsed) => match serde_json::to_string(&parsed) {
                Ok(json_str) => str_to_jstring(&env, &json_str),
                Err(_) => str_to_jstring(&env, r#"{"error":"Failed to serialize parsed formats"}"#),
            },
            Err(err_msg) => {
                let err_obj = serde_json::json!({ "error": err_msg });
                str_to_jstring(&env, &err_obj.to_string())
            }
        }
    }));

    result.unwrap_or(std::ptr::null_mut())
}

pub(crate) extern "system" fn native_classify_file_badge_jni(
    mut env: JNIEnv,
    _class: JClass,
    filename: JString,
    url: JString,
    mime_type: JString,
) -> jstring {
    let result = catch_unwind(AssertUnwindSafe(|| -> jstring {
        let fname_str = read_jstring(&mut env, &filename).unwrap_or_default();
        let url_str = read_jstring(&mut env, &url).unwrap_or_default();
        let mime_str = read_jstring(&mut env, &mime_type).unwrap_or_default();

        let fname_opt = if fname_str.trim().is_empty() {
            None
        } else {
            Some(fname_str.as_str())
        };
        let mime_opt = if mime_str.trim().is_empty() {
            None
        } else {
            Some(mime_str.as_str())
        };

        let extension = resolve_display_extension(fname_opt, &url_str, mime_opt);
        let is_downloadable = is_downloadable_file_badge(&extension, mime_opt);
        let payload = serde_json::json!({
            "extension": extension,
            "is_downloadable": is_downloadable
        });
        str_to_jstring(&env, &payload.to_string())
    }));

    result.unwrap_or(std::ptr::null_mut())
}

pub(crate) extern "system" fn native_update_external_task_progress_jni(
    mut env: JNIEnv,
    _class: JClass,
    task_id: JString,
    downloaded_bytes: jlong,
    total_bytes: jlong,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Some(app) = ENGINE.get() else {
            return;
        };
        let Some(id) = read_jstring(&mut env, &task_id) else {
            return;
        };
        let dl = if downloaded_bytes > 0 {
            downloaded_bytes as u64
        } else {
            0
        };
        let tot = if total_bytes > 0 {
            total_bytes as u64
        } else {
            0
        };
        app.segment_engine.update_external_task_progress(&id, dl, tot);
    }));
}

pub(crate) extern "system" fn native_cancel_task_jni(
    mut env: JNIEnv,
    _class: JClass,
    task_id: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return -1;
        };
        let Some(id) = read_jstring(&mut env, &task_id) else {
            return -2;
        };
        match app.segment_engine.cancel_task(&id) {
            Ok(()) => 0,
            Err(err) => {
                warn!("nativeCancelTask failed for {id}: {err}");
                -3
            }
        }
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_refresh_trackers_jni(
    env: JNIEnv,
    _class: JClass,
) -> jbyteArray {
    let result = catch_unwind(AssertUnwindSafe(|| -> jbyteArray {
        let Some(app) = ENGINE.get() else {
            return std::ptr::null_mut();
        };
        let summary_res = app
            .runtime
            .block_on(async { app.trackers.refresh_all_enabled(&app.network).await });

        match summary_res {
            Ok(summary) => {
                bump_state_version();
                // Push updated tracker list into running aria2c daemon if active
                let csv = app.trackers.merged_bt_tracker_csv();
                let aria2 = Arc::clone(&app.aria2);
                app.runtime.spawn(async move {
                    let _ = aria2.update_global_trackers(&csv).await;
                });
                match serde_json::to_vec(&summary) {
                    Ok(bytes) => vec_to_jbyte_array(&env, &bytes),
                    Err(_) => std::ptr::null_mut(),
                }
            }
            Err(_) => std::ptr::null_mut(),
        }
    }));

    result.unwrap_or(std::ptr::null_mut())
}

pub(crate) extern "system" fn native_add_tracker_sub_jni(
    mut env: JNIEnv,
    _class: JClass,
    url: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return -1;
        };
        let Some(sub_url) = read_jstring(&mut env, &url) else {
            return -2;
        };
        if app.trackers.add_subscription(&sub_url).is_ok() {
            bump_state_version();
            0
        } else {
            -3
        }
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_remove_tracker_sub_jni(
    mut env: JNIEnv,
    _class: JClass,
    url: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return -1;
        };
        let Some(sub_url) = read_jstring(&mut env, &url) else {
            return -2;
        };
        if app.trackers.remove_subscription(&sub_url).is_ok() {
            bump_state_version();
            0
        } else {
            -3
        }
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_toggle_tracker_sub_jni(
    mut env: JNIEnv,
    _class: JClass,
    url: JString,
    enabled: jboolean,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return -1;
        };
        let Some(sub_url) = read_jstring(&mut env, &url) else {
            return -2;
        };
        if app
            .trackers
            .toggle_subscription(&sub_url, enabled == JNI_TRUE)
            .is_ok()
        {
            bump_state_version();
            0
        } else {
            -3
        }
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_save_custom_trackers_jni(
    mut env: JNIEnv,
    _class: JClass,
    trackers_text: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return -1;
        };
        let raw = read_jstring(&mut env, &trackers_text).unwrap_or_default();
        if app.trackers.save_custom_trackers(&raw).is_ok() {
            bump_state_version();
            0
        } else {
            -2
        }
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_add_favorite_jni(
    mut env: JNIEnv,
    _class: JClass,
    title: JString,
    url: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return -1;
        };
        let Some(raw_url) = read_jstring(&mut env, &url) else {
            return -2;
        };
        let trimmed_url = raw_url.trim().to_string();
        if trimmed_url.is_empty() {
            return -3;
        }
        let fav_title = read_jstring(&mut env, &title)
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| trimmed_url.clone());

        let fav_id = format!("fav_{}", now_epoch_secs());
        let settings_snap = {
            let mut s = app.settings.write();
            s.favorites
                .retain(|f| !f.url.eq_ignore_ascii_case(&trimmed_url));
            s.favorites.insert(
                0,
                BrowserFavorite {
                    id: fav_id.clone(),
                    title: fav_title,
                    url: trimmed_url.clone(),
                    favicon_path: None,
                    created_at_epoch: now_epoch_secs(),
                },
            );
            let _ = app.storage.save_settings(&s);
            s.clone()
        };
        bump_state_version();

        // Asynchronously fetch and cache site favicon via NetworkManager (honors Orbot)
        let cache_dir = app.cache_dir.clone();
        let network = Arc::clone(&app.network);
        let storage = Arc::clone(&app.storage);
        let settings_lock = Arc::clone(&app.settings);
        app.runtime.spawn(async move {
            if let Some(icon_path) =
                fetch_and_cache_favicon(&trimmed_url, &cache_dir, &network, &settings_snap).await
            {
                let mut s = settings_lock.write();
                if let Some(fav) = s.favorites.iter_mut().find(|f| f.id == fav_id) {
                    fav.favicon_path = Some(icon_path);
                    let _ = storage.save_settings(&s);
                    bump_state_version();
                }
            }
        });
        0
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_remove_favorite_jni(
    mut env: JNIEnv,
    _class: JClass,
    url: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return -1;
        };
        let Some(raw_url) = read_jstring(&mut env, &url) else {
            return -2;
        };
        let trimmed = raw_url.trim();
        let mut s = app.settings.write();
        s.favorites
            .retain(|f| !f.url.eq_ignore_ascii_case(trimmed) && f.id != trimmed);
        if app.storage.save_settings(&s).is_ok() {
            bump_state_version();
            0
        } else {
            -3
        }
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_set_expected_checksum_jni(
    mut env: JNIEnv,
    _class: JClass,
    task_id: JString,
    algo: JString,
    expected_hex: JString,
) -> jboolean {
    let result = catch_unwind(AssertUnwindSafe(|| -> jboolean {
        let Some(app) = ENGINE.get() else {
            return JNI_FALSE;
        };
        let Some(id) = read_jstring(&mut env, &task_id) else {
            return JNI_FALSE;
        };
        let algo_str = read_jstring(&mut env, &algo).unwrap_or_else(|| "auto".to_string());
        let Some(hex_str) = read_jstring(&mut env, &expected_hex) else {
            return JNI_FALSE;
        };

        match app.segment_engine.set_expected_checksum(
            app.runtime.handle(),
            &id,
            &algo_str,
            &hex_str,
        ) {
            Ok(true) => JNI_TRUE,
            _ => JNI_FALSE,
        }
    }));

    result.unwrap_or(JNI_FALSE)
}

pub(crate) extern "system" fn native_trigger_checksum_verify_and_repair_jni(
    mut env: JNIEnv,
    _class: JClass,
    task_id: JString,
) -> jboolean {
    let result = catch_unwind(AssertUnwindSafe(|| -> jboolean {
        let Some(app) = ENGINE.get() else {
            return JNI_FALSE;
        };
        let Some(id) = read_jstring(&mut env, &task_id) else {
            return JNI_FALSE;
        };

        match app
            .segment_engine
            .trigger_checksum_verify_and_repair(app.runtime.handle(), &id)
        {
            Ok(true) => JNI_TRUE,
            _ => JNI_FALSE,
        }
    }));

    result.unwrap_or(JNI_FALSE)
}

pub(crate) extern "system" fn native_shutdown_jni(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        if let Some(app) = ENGINE.get() {
            for task in app.segment_engine.snapshot_tasks() {
                if task.status == DownloadStatus::Downloading
                    || task.status == DownloadStatus::Verifying
                {
                    let _ = app.segment_engine.pause_task(&task.id);
                }
            }
            app.aria2.shutdown_daemon();
        }
        cancel_all_native_tools();
        info!("One for all Rust AppEngine shutdown complete");
        0
    }));

    result.unwrap_or(-99)
}

pub(crate) extern "system" fn native_get_browser_assets_version_jni(
    _env: JNIEnv,
    _class: JClass,
) -> jlong {
    let result = catch_unwind(AssertUnwindSafe(|| -> jlong {
        ui_snapshot::browser_assets_state_version() as jlong
    }));
    result.unwrap_or(0)
}

/// Conditional O(1) pre-formatted downloads snapshot poll.
/// Returns `null` with zero allocation when `DOWNLOADS_STATE_VERSION == last_version`.
pub(crate) extern "system" fn native_get_downloads_snapshot_if_changed_jni(
    env: JNIEnv,
    _class: JClass,
    last_version: jlong,
) -> jstring {
    let result = catch_unwind(AssertUnwindSafe(|| -> jstring {
        match ui_snapshot::get_downloads_snapshot_if_changed(last_version) {
            Some(json) => str_to_jstring(&env, json.as_str()),
            None => std::ptr::null_mut(),
        }
    }));
    result.unwrap_or(std::ptr::null_mut())
}

/// Conditional O(1) pre-filtered, pre-formatted browser tab assets snapshot poll.
/// Returns `null` with zero allocation when `BROWSER_ASSETS_STATE_VERSION == last_version`.
pub(crate) extern "system" fn native_get_tab_assets_snapshot_if_changed_jni(
    mut env: JNIEnv,
    _class: JClass,
    tab_id: JString,
    category: JString,
    include_blocked: jboolean,
    last_version: jlong,
) -> jstring {
    let result = catch_unwind(AssertUnwindSafe(|| -> jstring {
        if last_version > 0
            && ui_snapshot::browser_assets_state_version() == (last_version as u64)
        {
            return std::ptr::null_mut();
        }
        let tab = read_jstring(&mut env, &tab_id).unwrap_or_default();
        let cat = read_jstring(&mut env, &category).unwrap_or_else(|| "all".to_string());
        let inc_blocked = include_blocked == JNI_TRUE;
        match ui_snapshot::get_tab_assets_snapshot_if_changed(
            &tab,
            &cat,
            inc_blocked,
            last_version,
        ) {
            Some(json) => str_to_jstring(&env, json.as_str()),
            None => std::ptr::null_mut(),
        }
    }));
    result.unwrap_or(std::ptr::null_mut())
}

/// Lightweight per-tab Maglev FAB summary JSON (`{"tab_id":...,"asset_count":...,"fab_thumbnail_url":...}`).
pub(crate) extern "system" fn native_get_tab_fab_summary_jni(
    mut env: JNIEnv,
    _class: JClass,
    tab_id: JString,
) -> jstring {
    let result = catch_unwind(AssertUnwindSafe(|| -> jstring {
        let tab = read_jstring(&mut env, &tab_id).unwrap_or_default();
        let json = ui_snapshot::get_tab_fab_summary(&tab);
        str_to_jstring(&env, json.as_str())
    }));
    result.unwrap_or(std::ptr::null_mut())
}

/// Forwarded from Android `Application.onTrimMemory(level)` to bound Rust in-memory caches.
pub(crate) extern "system" fn native_trim_memory_jni(
    _env: JNIEnv,
    _class: JClass,
    level: jint,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> jint {
        let mut evicted = 0usize;
        evicted += universal_fetcher::trim_memory(level, None);
        evicted += ui_snapshot::trim_snapshot_caches(level);
        evicted += youtube_innertube::trim_memory_caches(level);
        if let Some(app) = ENGINE.get() {
            evicted += app.media_fetcher.trim_memory_caches(level);
        }
        if evicted > 0 {
            info!("onTrimMemory(level={level}): evicted {evicted} cached Rust entries");
        }
        evicted.min(i32::MAX as usize) as jint
    }));
    result.unwrap_or(0)
}
