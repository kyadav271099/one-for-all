pub mod adblock_engine;
pub mod hls_downloader;
pub mod integrity_engine;
pub mod media_fetcher;
pub mod models;
pub mod network;
pub mod post_checksum_repair;
pub mod protocols;
pub mod segment_engine;
pub mod storage;
pub mod torrent_trackers;

use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use jni::objects::{GlobalRef, JClass, JString, JValue};
use jni::sys::{jboolean, jbyteArray, jint, jlong, jstring, JNI_FALSE, JNI_TRUE};
use jni::{JNIEnv, JavaVM};
use log::{error, info, warn, LevelFilter};
use parking_lot::RwLock;
use serde::Deserialize;
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};

use crate::adblock_engine::AdblockManager;
use crate::integrity_engine::IntegrityHints;
use crate::media_fetcher::{
    extract_youtube_video_id, is_googlevideo_url, is_youtube_audio_stream_url,
    is_ytdlp_resolve_uri, parse_ytdlp_resolve_uri, sanitize_youtube_stream_headers, MediaFetcher,
    SniffedMediaInput, UrlProbeResult,
};
use crate::models::{
    now_epoch_secs, sanitize_download_filename, AppSettings, BrowserFavorite, ChecksumAlgorithm,
    DownloadProtocol, DownloadStatus, EngineSnapshot, EnqueueResponse, NetworkType, PendingMux,
    PendingMuxStatus, PieceHashManifest, DEFAULT_MAX_FILENAME_STEM_CHARS,
};
use crate::network::NetworkManager;
use crate::protocols::{
    build_ed2k_task, cancel_all_native_tools, fetch_and_cache_favicon, parse_ed2k_uri,
    Aria2RpcClient, DEFAULT_ARIA2_RPC_PORT,
};
use crate::segment_engine::{
    gvs_connection_cap, normalize_download_protocol, CreateTaskRequest, SegmentEngine,
};
use crate::storage::{
    enforce_preserved_extension, is_downloadable_file_badge, normalize_extension,
    resolve_display_extension, resolve_non_colliding_public_path, resolve_unique_output_path,
    StorageDb,
};
use crate::torrent_trackers::TrackerManager;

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
    cache_dir: PathBuf,
    tools_dir: PathBuf,
    mux_staging_dir: PathBuf,
}

static ENGINE: OnceLock<AppEngine> = OnceLock::new();
static JAVA_VM: OnceLock<JavaVM> = OnceLock::new();
static BRIDGE_CLASS: OnceLock<GlobalRef> = OnceLock::new();
static STATE_VERSION: AtomicU64 = AtomicU64::new(1);

/// Calls `NativeRustBridge.fetchYtDlpInfoJsonFromNative(url, processId, strategy)` using RAII
/// thread attach, `with_local_frame(16, ...)`, and pending-exception clearing to execute a single
/// Rust-selected `yt-dlp --dump-single-json` strategy (`0` = fast `android_vr,web_safari`,
/// `1` = `yt-dlp` default clients, `2` = clean cache + WebView cookies + default clients).
pub fn fetch_ytdlp_info_json_from_native(
    url: &str,
    process_id: &str,
    strategy: i32,
) -> Result<String, String> {
    let Some(vm) = JAVA_VM.get() else {
        return Err("JavaVM unavailable".to_string());
    };
    let Some(bridge_ref) = BRIDGE_CLASS.get() else {
        return Err("NativeRustBridge GlobalRef unavailable".to_string());
    };
    let mut env = vm
        .attach_current_thread()
        .map_err(|e| format!("JNI attach failed: {e}"))?;

    let outcome = env.with_local_frame(16, |env| -> jni::errors::Result<Result<String, String>> {
        let local_obj = env.new_local_ref(bridge_ref.as_obj())?;
        let bridge_class = JClass::from(local_obj);
        let j_url = env.new_string(url)?;
        let j_proc_id = env.new_string(process_id)?;
        let call_res = env.call_static_method(
            &bridge_class,
            "fetchYtDlpInfoJsonFromNative",
            "(Ljava/lang/String;Ljava/lang/String;I)Ljava/lang/String;",
            &[
                JValue::Object(&j_url),
                JValue::Object(&j_proc_id),
                JValue::Int(strategy as jint),
            ],
        );
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
            return Ok(Err(
                "Java exception in fetchYtDlpInfoJsonFromNative".to_string(),
            ));
        }
        let val = match call_res {
            Ok(v) => v,
            Err(err) => return Ok(Err(format!("JNI static call failed: {err}"))),
        };
        let obj = match val.l() {
            Ok(o) => o,
            Err(err) => return Ok(Err(format!("JNI result cast failed: {err}"))),
        };
        if obj.is_null() {
            return Ok(Err("yt-dlp returned null JSON".to_string()));
        }
        let jstr = JString::from(obj);
        let out: String = env
            .get_string(&jstr)
            .map(|s| s.into())
            .unwrap_or_default();
        let trimmed_out = out.trim();
        if trimmed_out == "__YTDLP_CANCELLED__" {
            return Ok(Err("__YTDLP_CANCELLED__".to_string()));
        }
        if let Some(err_detail) = trimmed_out.strip_prefix("__ERR__:") {
            let detail = err_detail.trim();
            if detail == "__YTDLP_CANCELLED__" {
                return Ok(Err("__YTDLP_CANCELLED__".to_string()));
            }
            return Ok(Err(detail.to_string()));
        }
        if trimmed_out.is_empty() {
            return Ok(Err("yt-dlp returned empty JSON output".to_string()));
        }
        Ok(Ok(out))
    });

    match outcome {
        Ok(inner) => inner,
        Err(err) => {
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
            Err(format!("JNI local frame failed: {err}"))
        }
    }
}

/// Calls `NativeRustBridge.runYtDlpTrackDownloadFromNative(taskId, webpageUrl, formatId, outputPartPath, isAudio)`
/// as automatic fallback when direct Rust HTTP encounters HTTP 403/410 or HLS/SABR on YouTube.
pub fn run_ytdlp_track_download_from_native(
    task_id: &str,
    webpage_url: &str,
    format_id: &str,
    output_part_path: &str,
    is_audio: bool,
) -> Result<(), String> {
    let Some(vm) = JAVA_VM.get() else {
        return Err("JavaVM unavailable".to_string());
    };
    let Some(bridge_ref) = BRIDGE_CLASS.get() else {
        return Err("NativeRustBridge GlobalRef unavailable".to_string());
    };
    let mut env = vm
        .attach_current_thread()
        .map_err(|e| format!("JNI attach failed: {e}"))?;

    let outcome = env.with_local_frame(24, |env| -> jni::errors::Result<Result<(), String>> {
        let local_obj = env.new_local_ref(bridge_ref.as_obj())?;
        let bridge_class = JClass::from(local_obj);
        let j_task_id = env.new_string(task_id)?;
        let j_webpage = env.new_string(webpage_url)?;
        let j_format_id = env.new_string(format_id)?;
        let j_out_path = env.new_string(output_part_path)?;
        let j_is_audio: jboolean = if is_audio { JNI_TRUE } else { JNI_FALSE };
        let call_res = env.call_static_method(
            &bridge_class,
            "runYtDlpTrackDownloadFromNative",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Z)Z",
            &[
                JValue::Object(&j_task_id),
                JValue::Object(&j_webpage),
                JValue::Object(&j_format_id),
                JValue::Object(&j_out_path),
                JValue::Bool(j_is_audio),
            ],
        );
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
            return Ok(Err(
                "Java exception in runYtDlpTrackDownloadFromNative".to_string(),
            ));
        }
        let val = match call_res {
            Ok(v) => v,
            Err(err) => return Ok(Err(format!("JNI static call failed: {err}"))),
        };
        match val.z() {
            Ok(true) => Ok(Ok(())),
            Ok(false) => Ok(Err("yt-dlp track fallback returned false".to_string())),
            Err(err) => Ok(Err(format!("JNI boolean cast failed: {err}"))),
        }
    });

    match outcome {
        Ok(inner) => inner,
        Err(err) => {
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
            Err(format!("JNI local frame failed: {err}"))
        }
    }
}

/// Calls `NativeRustBridge.cancelYtDlpProcessFromNative(processId)` to immediately terminate
/// any running embedded `yt-dlp` fallback process for `task_id`.
pub fn cancel_ytdlp_download_from_native(task_id: &str) -> bool {
    let Some(vm) = JAVA_VM.get() else {
        return false;
    };
    let Some(bridge_ref) = BRIDGE_CLASS.get() else {
        return false;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return false;
    };

    let process_id = if task_id.starts_with("dl_") {
        task_id.to_string()
    } else {
        format!("dl_{task_id}")
    };

    let outcome = env.with_local_frame(16, |env| -> jni::errors::Result<bool> {
        let local_obj = env.new_local_ref(bridge_ref.as_obj())?;
        let bridge_class = JClass::from(local_obj);
        let j_proc_id = env.new_string(&process_id)?;
        let call_res = env.call_static_method(
            &bridge_class,
            "cancelYtDlpProcessFromNative",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&j_proc_id)],
        );
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
            return Ok(false);
        }
        Ok(call_res.is_ok())
    });

    match outcome {
        Ok(ok) => ok,
        Err(_) => {
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
            false
        }
    }
}

/// Calls `NativeRustBridge.setYtDlpVideoPinnedFromNative(videoId, pinned)` to synchronize Rust's
/// ref-counted download-pinned YouTube video IDs into `YtDlpEngineBridge` so speculative browser
/// probes never kill an active download's `yt-dlp` resolution process.
///
/// Exact JNI signature: `(Ljava/lang/String;Z)V`.
pub fn set_ytdlp_video_pinned_from_native(video_id: &str, pinned: bool) {
    let clean_vid = video_id.trim();
    if clean_vid.is_empty() {
        return;
    }
    let Some(vm) = JAVA_VM.get() else {
        return;
    };
    let Some(bridge_ref) = BRIDGE_CLASS.get() else {
        return;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return;
    };

    let outcome = env.with_local_frame(16, |env| -> jni::errors::Result<()> {
        let local_obj = env.new_local_ref(bridge_ref.as_obj())?;
        let bridge_class = JClass::from(local_obj);
        let j_vid = env.new_string(clean_vid)?;
        let j_pinned: jboolean = if pinned { JNI_TRUE } else { JNI_FALSE };
        let _ = env.call_static_method(
            &bridge_class,
            "setYtDlpVideoPinnedFromNative",
            "(Ljava/lang/String;Z)V",
            &[JValue::Object(&j_vid), JValue::Bool(j_pinned)],
        );
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        Ok(())
    });

    if outcome.is_err() && env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
}

/// Monotonically increments the lock-free snapshot version counter whenever downloads,
/// progress, settings, trackers, favorites, or AdBlock rules change.
#[inline]
pub fn bump_state_version() -> u64 {
    STATE_VERSION.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

#[inline]
pub fn current_state_version() -> u64 {
    STATE_VERSION.load(Ordering::Relaxed)
}

fn read_jstring(env: &mut JNIEnv, input: &JString) -> Option<String> {
    if input.is_null() {
        return None;
    }
    env.get_string(input).ok().map(|s| s.into())
}

fn vec_to_jbyte_array(env: &JNIEnv, bytes: &[u8]) -> jbyteArray {
    match env.byte_array_from_slice(bytes) {
        Ok(arr) => arr.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

fn str_to_jstring(env: &JNIEnv, text: &str) -> jstring {
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeInit(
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

        if JAVA_VM.get().is_none() {
            if let Ok(vm) = env.get_java_vm() {
                let _ = JAVA_VM.set(vm);
            }
        }
        if BRIDGE_CLASS.get().is_none() && !class.is_null() {
            if let Ok(gref) = env.new_global_ref(&class) {
                let _ = BRIDGE_CLASS.set(gref);
            }
        }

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

        // Mobile-tuned Tokio runtime: cap worker threads to 2..=6 and blocking threads to 8
        // to eliminate context-switching thrashing on Android big.LITTLE CPUs.
        let worker_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 6);
        let runtime = match RuntimeBuilder::new_multi_thread()
            .worker_threads(worker_threads)
            .max_blocking_threads(8)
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
            cache_dir: cache_pb,
            tools_dir: tools_pb,
            mux_staging_dir,
        };

        let _ = ENGINE.set(app_engine);
        bump_state_version();
        info!(
            "One for all unified Rust AppEngine initialized (tokio_workers={worker_threads}, max_blocking=8)"
        );
        0
    }));

    result.unwrap_or(-99)
}

/// Zero-allocation version probe enabling Kotlin UI polling to skip JSON serialization
/// and JNI byte-array copies completely whenever native engine state has not changed.
#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeGetStateVersion(
    _env: JNIEnv,
    _class: JClass,
) -> jlong {
    let result = catch_unwind(AssertUnwindSafe(|| -> jlong {
        current_state_version() as jlong
    }));
    result.unwrap_or(0)
}

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeGetSnapshotJson(
    env: JNIEnv,
    _class: JClass,
) -> jbyteArray {
    let result = catch_unwind(AssertUnwindSafe(|| -> jbyteArray {
        let snapshot = if let Some(app) = ENGINE.get() {
            let (active_downloads, total_speed_bps) = app.segment_engine.active_summary();
            let settings = app.settings.read().clone();
            EngineSnapshot {
                engine_version: env!("CARGO_PKG_VERSION").to_string(),
                initialized: true,
                active_downloads,
                total_speed_bps,
                quic_enabled: app.network.is_quic_available(),
                tor_socks5h_enabled: app.network.is_orbot_enabled(),
                adblock_rules_loaded: app.adblock.rules_count(),
                network_generation: app.network.network_generation(),
                network_type: app.network.network_type(),
                tasks: app.segment_engine.snapshot_tasks(),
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeEnqueueDownload(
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

        let normalized_protocol = normalize_download_protocol(
            payload.protocol,
            url_trimmed,
            payload.mime_type.as_deref(),
        );

        let mut merged_headers = payload.required_headers;
        if let Some(ref raw_hdrs) = payload.http_headers_json {
            let trimmed_h = raw_hdrs.trim();
            if !trimmed_h.is_empty() {
                if let Ok(parsed_h) = serde_json::from_str::<HashMap<String, String>>(trimmed_h) {
                    for (k, v) in parsed_h {
                        merged_headers.entry(k).or_insert(v);
                    }
                }
            }
        }
        for (k, v) in payload.custom_headers {
            merged_headers.insert(k, v);
        }
        let mut primary_headers = if is_googlevideo_url(url_trimmed) {
            sanitize_youtube_stream_headers(url_trimmed, &merged_headers)
        } else {
            merged_headers.clone()
        };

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
                .is_some_and(|s| !s.trim().is_empty());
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
            "nativeEnqueueDownload received (requested_protocol={:?}, resolved_protocol={:?}, headers={}, has_audio={}, mime={:?}, url='{}')",
            payload.protocol,
            normalized_protocol,
            primary_headers.len(),
            payload.audio_url.is_some() || payload.paired_audio_url.is_some(),
            payload.mime_type.as_deref(),
            url_trimmed
        );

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
                            created.id, created.protocol, created.final_path, created.url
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
                url_trimmed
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
                task_id_ret, bt_protocol, resolved_dir, url_trimmed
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

        // 3. Adaptive YouTube/Video + Audio pair -> download both streams & mux
        //    (uses C++20 ffmpeg if installed, otherwise persists PendingMux for Android MediaMuxer).
        //    Non-YouTube `.m3u8` playlists go directly to `hls_downloader.rs`; YouTube `m3u8_native`
        //    adaptive pairs delegate their HLS track to embedded `yt-dlp` staging and still mux with
        //    their paired audio track into `MuxingReady`.
        let resolved_audio_url = if normalized_protocol == DownloadProtocol::Hls && !has_yt_context {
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
                    for (k, v) in res_v.required_headers {
                        primary_headers.insert(k, v);
                    }
                    if is_googlevideo_url(&effective_video_url) {
                        primary_headers =
                            sanitize_youtube_stream_headers(&effective_video_url, &primary_headers);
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
                    for (k, v) in res_a.required_headers {
                        audio_extra_headers.insert(k, v);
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
            let video_max_conns = if is_googlevideo_url(&effective_video_url) {
                Some(gvs_connection_cap(&effective_video_url))
            } else if video_needs_resolve || is_ytdlp_resolve_uri(&effective_video_url) {
                Some(16)
            } else {
                payload.max_connections
            };
            let audio_max_conns = if is_googlevideo_url(audio_trimmed) {
                Some(gvs_connection_cap(audio_trimmed))
            } else if audio_needs_resolve || is_ytdlp_resolve_uri(audio_trimmed) {
                Some(1)
            } else {
                Some(4)
            };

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

            // For YouTube `googlevideo.com` adaptive pairs: serialize audio (~3 MB, conns=1)
            // BEFORE starting video (conns=1) so we never burst parallel GVS sockets!
            let v_task = if is_gvs_pair {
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
                is_gvs_pair,
                a_task.id,
                a_task.max_connections,
                v_task.protocol,
                final_out,
                video_part_path,
                audio_part_path,
                used_fallback
            );

            let engine_ref = Arc::clone(&app.segment_engine);
            let fetcher_ref = Arc::clone(&app.media_fetcher);
            let settings_ref = Arc::clone(&app.settings);
            let rt_handle = app.runtime.handle().clone();
            let v_id = v_task.id.clone();
            let a_id = a_task.id.clone();
            let v_part_cleanup = video_part_path;
            let a_part_cleanup = audio_part_path;
            let audio_done_rx = app.segment_engine.subscribe_task_completion(&a_id);
            let video_done_rx = app.segment_engine.subscribe_task_completion(&v_id);

            app.runtime.spawn(async move {
                // Phase 1: Deterministic handoff for serialized YouTube GVS adaptive pairs
                // (await hidden audio child's oneshot directly — ZERO polling, ZERO blind sleep).
                let video_outcome: Result<Result<(), String>, tokio::sync::oneshot::error::RecvError> =
                    if is_gvs_pair {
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

                                let actual_final_out =
                                    resolve_non_colliding_public_path(&v.final_path);

                                if fetcher_ref.has_ffmpeg_binary() {
                                    let snap = settings_ref.read().clone();
                                    match fetcher_ref
                                        .mux_video_audio_with_ffmpeg(
                                            &actual_v_path,
                                            &actual_a_path,
                                            &actual_final_out,
                                            &snap,
                                        )
                                        .await
                                    {
                                        Ok(()) => {
                                            let _ = std::fs::remove_file(&actual_v_path);
                                            let _ = std::fs::remove_file(&actual_a_path);
                                            let _ = engine_ref.mark_mux_finished(
                                                &v_id,
                                                Some(&actual_final_out),
                                                true,
                                                None,
                                            );
                                            return;
                                        }
                                        Err(err) => {
                                            warn!(
                                                "Auto ffmpeg mux failed ({err}); falling back to Android MediaMuxer handoff"
                                            );
                                        }
                                    }
                                }

                                let pending = PendingMux {
                                    video_path: actual_v_path.clone(),
                                    audio_path: actual_a_path.clone(),
                                    output_path: actual_final_out.clone(),
                                    video_task_id: v_id.clone(),
                                    audio_task_id: a_id.clone(),
                                    status: PendingMuxStatus::Pending,
                                    error_message: None,
                                };
                                if let Err(err) = engine_ref.set_pending_mux(&v_id, pending) {
                                    error!("Failed persisting pending_mux for {v_id}: {err}");
                                } else {
                                    info!(
                                        "Marked adaptive parent {} ready for Android MediaMuxer handoff: video='{}' ({}B) + audio='{}' ({}B) -> '{}'",
                                        v_id, actual_v_path, v_len, actual_a_path, a_len, actual_final_out
                                    );
                                }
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
            || payload
                .mime_type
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
        let cached_probe = app.media_fetcher.lookup_probed_metadata(url_trimmed);
        let mut effective_single_url = cached_probe
            .as_ref()
            .map(|p| p.resolved_url.trim())
            .filter(|u| !u.is_empty() && (u.starts_with("http://") || u.starts_with("https://")))
            .unwrap_or(url_trimmed)
            .to_string();
        let effective_mime = payload
            .mime_type
            .clone()
            .filter(|m| !m.trim().is_empty())
            .or_else(|| {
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
            .or_else(|| cached_probe.as_ref().map(|p| p.supports_range));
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
                for (k, v) in res_s.required_headers {
                    primary_headers.insert(k, v);
                }
                if is_googlevideo_url(&effective_single_url) {
                    primary_headers =
                        sanitize_youtube_stream_headers(&effective_single_url, &primary_headers);
                }
                single_needs_resolve = false;
            }
        }
        let known_etag = payload
            .etag
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| cached_probe.as_ref().and_then(|p| p.etag.clone()));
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
        let single_orig_ext = resolve_enqueue_original_ext(
            payload.original_ext.as_deref(),
            effective_mime.as_deref(),
            &effective_single_url,
            "",
        );
        let dedup_single_name = effective_requested_name.map(|raw_name| {
            let sanitized = sanitize_download_filename(&raw_name, DEFAULT_MAX_FILENAME_STEM_CHARS);
            let enforced = if sanitized.is_empty() {
                enforce_preserved_extension(&raw_name, &single_orig_ext)
            } else {
                enforce_preserved_extension(&sanitized, &single_orig_ext)
            };
            if let Ok((resolved_dir, _)) = app.segment_engine.resolve_writable_dir(&preferred_dest_dir)
            {
                let non_colliding = resolve_unique_output_path(&resolved_dir, &enforced);
                if let Some(fname) = std::path::Path::new(&non_colliding)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                {
                    return fname.to_string();
                }
            }
            enforced
        });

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
        let single_max_conns = if is_googlevideo_url(&effective_single_url) {
            Some(gvs_connection_cap(&effective_single_url))
        } else if single_needs_resolve {
            Some(if single_is_audio { 1 } else { 16 })
        } else {
            payload.max_connections
        };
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
            known_total_bytes,
            known_supports_range,
            known_etag,
            known_last_modified,
            yt_webpage_url: payload.yt_webpage_url,
            yt_format_id: resolved_single_fid,
            is_audio_track: single_is_audio,
            needs_ytdlp_resolve: single_needs_resolve,
        };

        match app
            .segment_engine
            .create_and_start_task(app.runtime.handle(), req)
        {
            Ok(task) => {
                info!(
                    "nativeEnqueueDownload started task_id={} protocol={:?} conns={} final_path='{}' url='{}'",
                    task.id, task.protocol, task.max_connections, task.final_path, task.url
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativePauseResume(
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
                app.segment_engine.resume_task(app.runtime.handle(), &id)
            }
            DownloadStatus::Completed => Ok(()),
        };
        if rc.is_ok() {
            0
        } else {
            -4
        }
    }));

    result.unwrap_or(-99)
}

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeDeleteTasks(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeUpdateTaskUrl(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeGetTaskDetailsJson(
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
        let Some(task) = app.segment_engine.snapshot_task(&id) else {
            return std::ptr::null_mut();
        };
        match serde_json::to_vec(&task) {
            Ok(bytes) => vec_to_jbyte_array(&env, &bytes),
            Err(_) => std::ptr::null_mut(),
        }
    }));

    result.unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeSetOrbotEnabled(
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
        bump_state_version();
        info!("Orbot SOCKS5h routing set to enabled={flag}");
        0
    }));

    result.unwrap_or(-99)
}

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeIsOrbotReachable(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeOnNetworkChanged(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeOnNetworkAvailable(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeGetDownloadsJson(
    env: JNIEnv,
    _class: JClass,
) -> jbyteArray {
    let result = catch_unwind(AssertUnwindSafe(|| -> jbyteArray {
        let tasks = ENGINE
            .get()
            .map(|app| app.segment_engine.snapshot_tasks())
            .unwrap_or_default();
        match serde_json::to_vec(&tasks) {
            Ok(bytes) => vec_to_jbyte_array(&env, &bytes),
            Err(_) => std::ptr::null_mut(),
        }
    }));

    result.unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeGetSettingsJson(
    env: JNIEnv,
    _class: JClass,
) -> jbyteArray {
    let result = catch_unwind(AssertUnwindSafe(|| -> jbyteArray {
        let settings = ENGINE
            .get()
            .map(|app| app.settings.read().clone())
            .unwrap_or_default();
        match serde_json::to_vec(&settings) {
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
        .sync_whitelist_from_settings(&parsed.adblock_disabled_domains);
    *app.settings.write() = parsed;
    bump_state_version();
    0
}

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeSaveSettingsJson(
    env: JNIEnv,
    _class: JClass,
    settings_json: JString,
) -> jint {
    catch_unwind(AssertUnwindSafe(|| apply_settings_json_impl(env, settings_json))).unwrap_or(-99)
}

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeUpdateSettingsJson(
    env: JNIEnv,
    _class: JClass,
    settings_json: JString,
) -> jint {
    catch_unwind(AssertUnwindSafe(|| apply_settings_json_impl(env, settings_json))).unwrap_or(-99)
}

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeAdblockShouldBlock(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeAdblockCosmetic(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeSetSiteAdblock(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeRefreshAdblockFilters(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeFetchMediaFormats(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeIngestBrowserYouTubePlayerJson(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeCancelActiveMediaFetch(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeProbeDownloadUrl(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeRenameTask(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeParseAndCacheYtDlpJson(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeClassifyFileBadge(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeUpdateExternalTaskProgress(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeCancelTask(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeRefreshTrackers(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeAddTrackerSub(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeRemoveTrackerSub(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeToggleTrackerSub(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeSaveCustomTrackers(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeAddFavorite(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeRemoveFavorite(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeSetExpectedChecksum(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeTriggerChecksumVerifyAndRepair(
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

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeCompleteMux(
    mut env: JNIEnv,
    _class: JClass,
    task_id: JString,
    output_path: JString,
    success: jboolean,
    error_msg: JString,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(app) = ENGINE.get() else {
            return -1;
        };
        let Some(id) = read_jstring(&mut env, &task_id) else {
            return -2;
        };
        let out_opt = read_jstring(&mut env, &output_path).filter(|s| !s.trim().is_empty());
        let err_opt = read_jstring(&mut env, &error_msg).filter(|s| !s.trim().is_empty());
        let ok = success == JNI_TRUE;

        match app
            .segment_engine
            .mark_mux_finished(&id, out_opt.as_deref(), ok, err_opt)
        {
            Ok(()) => 0,
            Err(err) => {
                error!("nativeCompleteMux failed for {id}: {err}");
                -3
            }
        }
    }));

    result.unwrap_or(-99)
}

#[no_mangle]
pub extern "system" fn Java_com_oneforall_oneforall_nativebridge_NativeRustBridge_nativeShutdown(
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
