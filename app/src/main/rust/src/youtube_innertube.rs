use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

use log::{info, warn};
use parking_lot::{Mutex, RwLock};
use regex::Regex;
use reqwest::header::{
    ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, CONTENT_TYPE, COOKIE, ORIGIN, REFERER, USER_AGENT,
};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use sha2::Sha256;
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinSet;
use url::Url;

use crate::media_fetcher::{
    build_youtube_media_result, is_googlevideo_url, is_sabr_or_youtube_hls_url,
    is_valid_youtube_id, merge_missing_av1_formats, parse_fps_from_note, parse_height_from_text,
    parse_json_f64, parse_json_u64, resolve_youtube_standard_tier, result_has_av1,
    split_mime_and_codecs, strip_gvs_transient_params, MediaFetchResult, ParsedYouTubeMeta,
    RawYtDlpFormat,
};
use crate::models::{now_epoch_secs, DownloadProtocol};

const INNERTUBE_PLAYER_ENDPOINT: &str =
    "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const YOUTUBE_SW_JS_DATA_URL: &str = "https://www.youtube.com/sw.js_data";
const YOUTUBE_IFRAME_API_URL: &str = "https://www.youtube.com/iframe_api";
const INNERTUBE_REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const VISITOR_ID_FETCH_TIMEOUT: Duration = Duration::from_secs(4);
const PLAYER_JS_FETCH_TIMEOUT: Duration = Duration::from_secs(6);
const PLAYER_JS_MAX_BYTES: usize = 8 * 1024 * 1024;
const PLAYER_JS_CACHE_TTL_SECS: u64 = 24 * 60 * 60;
const VISITOR_DATA_CACHE_TTL_SECS: u64 = 30 * 60;
const INNERTUBE_EXPIRE_SAFETY_MARGIN_SECS: u64 = 120;
const INNERTUBE_DEFAULT_TTL_SECS: u64 = 30 * 60;
const LIVE_STREAM_EXPIRE_SAFETY_MARGIN_SECS: u64 = 60;
const DEFAULT_LIVE_STREAM_UA: &str =
    "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Mobile Safari/537.36";

/// Small initial-range preflight gate thresholds (avoids GVS 403 on deep offsets).
const PREFLIGHT_INITIAL_RANGE_END: u64 = 1023;
const PREFLIGHT_TIMEOUT: Duration = Duration::from_millis(5_000);
const CLIENT_COOLDOWN_FAILURE_THRESHOLD: u32 = 2;
const CLIENT_COOLDOWN_SECS: u64 = 15 * 60;
const QJS_EXEC_TIMEOUT: Duration = Duration::from_millis(3_500);
const MAX_QJS_CACHE_ENTRIES: usize = 512;
const MAX_SESSION_VIDEOS: usize = 64;
const MAX_WEBVIEW_PLAYER_SLOTS: usize = 32;
const WEBVIEW_PLAYER_TTL_SECS: u64 = 30 * 60;
const FRESH_GLOBAL_POT_MAX_AGE_SECS: u64 = 5 * 60;
const POT_TOKEN_SIGNAL_PREFIX: &str = "pot://token/";

/// Extractor tag stored on `MediaFetchResult::extractor` for pure-Rust InnerTube direct results.
pub const INNERTUBE_EXTRACTOR_NAME: &str = "youtube-innertube";
/// Extractor tag for live signed+PO-token GVS streams captured directly from Chromium playback.
pub const LIVE_WEBVIEW_EXTRACTOR_NAME: &str = "youtube-webview-live";
/// Extractor tag for WebView `streamingData` deciphered directly in Rust via batched `libqjs.so`.
pub const WEBVIEW_DIRECT_EXTRACTOR_NAME: &str = "youtube-webview-direct";

// ============================================================================
// Native Runtime Directory Registration & QuickJS Discovery
// ============================================================================

fn registered_tools_dir() -> &'static RwLock<Option<PathBuf>> {
    static DIR: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();
    DIR.get_or_init(|| RwLock::new(None))
}

/// Registers the Android app's native library directory (holding `libqjs.so`) without
/// requiring any JNI signature changes.
pub fn register_tools_dir(dir: &Path) {
    if dir.as_os_str().is_empty() {
        return;
    }
    *registered_tools_dir().write() = Some(dir.to_path_buf());
}

fn find_qjs_in_dir(dir: &Path) -> Option<PathBuf> {
    for name in ["libqjs.so", "qjs"] {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Discovers the bundled QuickJS executable (`libqjs.so`) from the registered native library
/// directory, `/proc/self/maps` (sibling of `liboneforall_rust.so`), or `current_exe()`.
fn discover_qjs_binary() -> Option<PathBuf> {
    if let Some(ref dir) = *registered_tools_dir().read() {
        if let Some(found) = find_qjs_in_dir(dir) {
            return Some(found);
        }
    }

    if let Ok(maps) = std::fs::read_to_string("/proc/self/maps") {
        for line in maps.lines() {
            if !line.contains("liboneforall_rust.so") {
                continue;
            }
            if let Some(idx) = line.find('/') {
                let so_path = line[idx..].trim();
                let clean = so_path
                    .split_whitespace()
                    .next()
                    .unwrap_or(so_path);
                if let Some(parent) = Path::new(clean).parent() {
                    if let Some(found) = find_qjs_in_dir(parent) {
                        return Some(found);
                    }
                }
            }
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            if let Some(found) = find_qjs_in_dir(parent) {
                return Some(found);
            }
        }
    }

    None
}

/// Discovers a writable cache directory for YouTube's active player JS (`24h` disk cache)
/// and short-lived QuickJS solver scripts without changing JNI signatures.
fn discover_player_js_cache_dir() -> PathBuf {
    if let Ok(bytes) = std::fs::read("/proc/self/cmdline") {
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        if let Ok(raw_pkg) = std::str::from_utf8(&bytes[..end]) {
            let pkg = raw_pkg.trim();
            let valid_pkg = !pkg.is_empty()
                && pkg.len() <= 128
                && pkg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_');
            if valid_pkg {
                for base in ["/data/user/0", "/data/data"] {
                    let candidate = Path::new(base)
                        .join(pkg)
                        .join("cache")
                        .join("yt_player_js");
                    if std::fs::create_dir_all(&candidate).is_ok() {
                        return candidate;
                    }
                }
            }
        }
    }
    let fallback = std::env::temp_dir().join("oneforall_yt_player_js");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

/// RAII cleanup guard that deletes a temporary QuickJS script file on drop (even on timeout/abort).
struct TempScriptGuard {
    path: PathBuf,
}

impl Drop for TempScriptGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

// ============================================================================
// WebView YouTube Session Token & Live Verified GVS Stream Store
// ============================================================================

#[derive(Debug, Clone)]
pub struct LiveYoutubeStreamEntry {
    pub video_id: String,
    pub itag: u32,
    pub clean_url: String,
    pub user_agent: String,
    pub mime_type: String,
    pub content_length_bytes: u64,
    pub expire_epoch_secs: u64,
    pub captured_at_epoch: u64,
}

#[derive(Debug, Clone, Default)]
pub struct LiveStreamIngestOutcome {
    pub itag: Option<u32>,
    pub captured_new_pot: bool,
    pub po_token_len: usize,
    pub cached_stream: bool,
}

#[derive(Debug, Clone, Default)]
pub struct YoutubeSessionTokens {
    pub visitor_data: Option<String>,
    pub po_token: Option<String>,
    pub cookies: Option<String>,
    /// Verified live `itag -> LiveYoutubeStreamEntry` captured directly from playing Chromium.
    pub direct_playback_urls: HashMap<u32, LiveYoutubeStreamEntry>,
    pub po_token_updated_at_epoch: u64,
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

/// Shared `(video_id -> last_po_token)` deduplication map across `update_youtube_session`
/// and `ingest_live_youtube_stream` to eliminate duplicate token processing and log spam.
fn last_pot_by_video() -> &'static Mutex<HashMap<String, String>> {
    static MAP: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Returns `true` if `po_token` is new for `video_id`, recording it in the shared dedup map.
fn record_unique_pot_for_video(video_id: &str, po_token: &str) -> bool {
    let mut map = last_pot_by_video().lock();
    if map.get(video_id).map(String::as_str) == Some(po_token) {
        return false;
    }
    if map.len() >= MAX_SESSION_VIDEOS && !map.contains_key(video_id) {
        if let Some(evict_key) = map.keys().next().cloned() {
            map.remove(&evict_key);
        }
    }
    map.insert(video_id.to_string(), po_token.to_string());
    true
}

fn session_token_notify() -> &'static Notify {
    static NOTIFY: OnceLock<Notify> = OnceLock::new();
    NOTIFY.get_or_init(Notify::new)
}

/// 30-minute in-memory cache for auto-fetched `X-Goog-Visitor-Id` tokens used when no
/// browser-captured `visitorData` is available (e.g. cold-pasted YouTube links).
fn visitor_data_cache() -> &'static RwLock<Option<(String, u64)>> {
    static CACHE: OnceLock<RwLock<Option<(String, u64)>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(None))
}

/// Dedicated 30-minute cookieless `visitorData` cache for `TVHTML5` (avoids mobile-web mismatch).
fn tv_visitor_data_cache() -> &'static RwLock<Option<(String, u64)>> {
    static CACHE: OnceLock<RwLock<Option<(String, u64)>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(None))
}

/// Per-session InnerTube client circuit breaker: `client_name -> (consecutive_failures, cooldown_until_epoch)`.
/// After 2 consecutive `UNPLAYABLE`/`ERROR`/`LOGIN_REQUIRED` responses, cools the client down for 15 minutes.
fn client_cooldown_map() -> &'static Mutex<HashMap<&'static str, (u32, u64)>> {
    static MAP: OnceLock<Mutex<HashMap<&'static str, (u32, u64)>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn is_client_in_cooldown(client_name: &'static str) -> bool {
    let now = now_epoch_secs();
    let map = client_cooldown_map().lock();
    map.get(client_name)
        .is_some_and(|&(_, until)| until > now)
}

fn record_client_success(client_name: &'static str) {
    let mut map = client_cooldown_map().lock();
    map.remove(client_name);
}

fn record_client_hard_failure(client_name: &'static str, status: &str) {
    let upper = status.to_ascii_uppercase();
    let is_hard = upper == "UNPLAYABLE" || upper == "ERROR" || upper == "LOGIN_REQUIRED";
    if !is_hard {
        return;
    }
    let now = now_epoch_secs();
    let mut map = client_cooldown_map().lock();
    let entry = map.entry(client_name).or_insert((0, 0));
    entry.0 = entry.0.saturating_add(1);
    if entry.0 >= CLIENT_COOLDOWN_FAILURE_THRESHOLD {
        entry.1 = now.saturating_add(CLIENT_COOLDOWN_SECS);
        warn!(
            "InnerTube client {} entered {}s cooldown after {} consecutive {} responses",
            client_name, CLIENT_COOLDOWN_SECS, entry.0, upper
        );
    }
}

const MAX_PLAYER_JS_CACHE_ENTRIES: usize = 2;
const MAX_SOLVER_BUNDLE_CACHE_ENTRIES: usize = 4;

/// Per-hash player JS bundle cache capped at 2 entries to bound heap growth.
fn player_js_by_hash_cache() -> &'static RwLock<HashMap<String, CachedPlayerJs>> {
    static CACHE: OnceLock<RwLock<HashMap<String, CachedPlayerJs>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Extracted QuickJS solver JS cached per `player_hash` (in-memory + disk `<hash>.*.v2.solver.js`).
#[derive(Debug, Clone)]
struct CachedSolverBundle {
    sig_js: Option<String>,
    n_js: Option<String>,
    string_table_js: Option<String>,
}

fn solver_bundle_cache() -> &'static RwLock<HashMap<String, CachedSolverBundle>> {
    static CACHE: OnceLock<RwLock<HashMap<String, CachedSolverBundle>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Trims in-memory InnerTube player JS, solver bundle, and raw player JSON caches on memory pressure.
pub fn trim_memory_caches(level: i32) -> usize {
    let aggressive = level >= 40 || level == 15;
    let moderate = level >= 10;
    if !moderate && !aggressive {
        return 0;
    }
    let mut evicted = 0usize;
    {
        let mut by_hash = player_js_by_hash_cache().write();
        if aggressive {
            evicted += by_hash.len();
            by_hash.clear();
            by_hash.shrink_to_fit();
        } else {
            while by_hash.len() > 1 {
                let oldest = by_hash
                    .iter()
                    .min_by_key(|(_, v)| v.fetched_at_epoch)
                    .map(|(k, _)| k.clone());
                if let Some(k) = oldest {
                    by_hash.remove(&k);
                    evicted += 1;
                } else {
                    break;
                }
            }
        }
    }
    if aggressive {
        let mut def = player_js_cache().write();
        if def.take().is_some() {
            evicted += 1;
        }
    }
    {
        let mut solvers = solver_bundle_cache().write();
        if aggressive {
            evicted += solvers.len();
            solvers.clear();
            solvers.shrink_to_fit();
        } else {
            while solvers.len() > 2 {
                if let Some(k) = solvers.keys().next().cloned() {
                    solvers.remove(&k);
                    evicted += 1;
                } else {
                    break;
                }
            }
        }
    }
    {
        let mut raw_store = webview_player_store().write();
        if aggressive {
            evicted += raw_store.len();
            raw_store.clear();
            raw_store.shrink_to_fit();
        } else {
            while raw_store.len() > 2 {
                let oldest = raw_store
                    .iter()
                    .min_by_key(|(_, v)| v.slot_seq)
                    .map(|(k, _)| k.clone());
                if let Some(k) = oldest {
                    raw_store.remove(&k);
                    evicted += 1;
                } else {
                    break;
                }
            }
        }
    }
    if aggressive {
        let mut prewarm = ejs_prewarm_requested_hashes().write();
        evicted += prewarm.len();
        prewarm.clear();
    }
    evicted
}

#[derive(Debug, Clone)]
struct WebViewRawPlayerSlot {
    video_id: String,
    webpage_url: String,
    raw_json: String,
    player_js_url: Option<String>,
    sts: Option<u32>,
    visitor_data: Option<String>,
    po_token: Option<String>,
    stored_at_epoch: u64,
    slot_seq: u64,
}

fn next_webview_player_seq() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

fn webview_player_notify() -> &'static Notify {
    static NOTIFY: OnceLock<Notify> = OnceLock::new();
    NOTIFY.get_or_init(Notify::new)
}

fn webview_player_store() -> &'static RwLock<HashMap<String, WebViewRawPlayerSlot>> {
    static STORE: OnceLock<RwLock<HashMap<String, WebViewRawPlayerSlot>>> = OnceLock::new();
    STORE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn normalize_player_js_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.starts_with("/s/player/") {
        format!("https://www.youtube.com{trimmed}")
    } else if trimmed.starts_with("https://www.youtube.com/s/player/")
        || trimmed.starts_with("https://m.youtube.com/s/player/")
    {
        trimmed.to_string()
    } else {
        return None;
    };
    if candidate.contains(' ') || candidate.contains('\n') || candidate.contains('\r') {
        return None;
    }
    Some(candidate)
}

fn extract_player_js_hash_from_url(raw_url: &str) -> Option<String> {
    let after = raw_url.split("/s/player/").nth(1)?;
    let hash = after.split('/').next()?.trim();
    if hash.len() >= 6
        && hash.len() <= 24
        && hash
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Some(hash.to_string())
    } else {
        None
    }
}

/// Stores WebView's raw `streamingData` payload (plus optional `playerJsUrl`, `sts`, `visitorData`,
/// and `poToken`) in a 30-minute per-`video_id` slot for direct `libqjs.so` deciphering.
/// Returns `true` when the payload included usable `playerJsUrl` or `poToken`.
pub fn store_webview_player_payload(video_id: &str, webpage_url: &str, raw_json: &str) -> bool {
    let clean_vid = video_id.trim();
    if !is_valid_youtube_id(clean_vid) {
        return false;
    }
    let Ok(root) = serde_json::from_str::<Value>(raw_json) else {
        return false;
    };
    let pr = root.get("playerResponse").unwrap_or(&root);
    let has_streaming = pr
        .get("streamingData")
        .and_then(|sd| {
            let a = sd
                .get("adaptiveFormats")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len);
            let p = sd
                .get("formats")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len);
            (a + p > 0).then_some(())
        })
        .is_some();
    if !has_streaming {
        return false;
    }

    let player_js_url = root
        .get("playerJsUrl")
        .or_else(|| pr.get("playerJsUrl"))
        .and_then(|v| v.as_str())
        .and_then(normalize_player_js_url);
    let sts = root
        .get("sts")
        .or_else(|| pr.get("sts"))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n > 0);
    let visitor_data = root
        .get("responseContext")
        .or_else(|| pr.get("responseContext"))
        .and_then(|rc| rc.get("visitorData"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let po_token = root
        .get("serviceIntegrityDimensions")
        .or_else(|| pr.get("serviceIntegrityDimensions"))
        .and_then(|sid| sid.get("poToken"))
        .or_else(|| root.get("poToken"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| s.len() >= 16)
        .map(str::to_string);

    if visitor_data.is_some() || po_token.is_some() {
        update_youtube_session(
            clean_vid,
            visitor_data.as_deref().unwrap_or(""),
            po_token.as_deref().unwrap_or(""),
            "",
        );
    }

    let canonical_wp = if webpage_url.trim().is_empty() {
        format!("https://www.youtube.com/watch?v={clean_vid}")
    } else {
        webpage_url.trim().to_string()
    };
    let now = now_epoch_secs();
    let has_rich_hints = player_js_url.is_some() || po_token.is_some();

    let mut store = webview_player_store().write();
    if store.len() >= MAX_WEBVIEW_PLAYER_SLOTS && !store.contains_key(clean_vid) {
        store.retain(|_, s| now.saturating_sub(s.stored_at_epoch) < WEBVIEW_PLAYER_TTL_SECS);
        if store.len() >= MAX_WEBVIEW_PLAYER_SLOTS {
            if let Some(oldest) = store
                .iter()
                .min_by_key(|(_, s)| s.stored_at_epoch)
                .map(|(k, _)| k.clone())
            {
                store.remove(&oldest);
            }
        }
    }
    let existing_player_js = store
        .get(clean_vid)
        .and_then(|s| s.player_js_url.clone());
    let existing_sts = store.get(clean_vid).and_then(|s| s.sts);
    let existing_vd = store.get(clean_vid).and_then(|s| s.visitor_data.clone());
    let existing_pot = store.get(clean_vid).and_then(|s| s.po_token.clone());

    let slot_seq = next_webview_player_seq();
    store.insert(
        clean_vid.to_string(),
        WebViewRawPlayerSlot {
            video_id: clean_vid.to_string(),
            webpage_url: canonical_wp,
            raw_json: raw_json.to_string(),
            player_js_url: player_js_url.or(existing_player_js),
            sts: sts.or(existing_sts),
            visitor_data: visitor_data.or(existing_vd),
            po_token: po_token.or(existing_pot),
            stored_at_epoch: now,
            slot_seq,
        },
    );
    drop(store);
    webview_player_notify().notify_waiters();
    has_rich_hints
}

/// Returns the monotonic sequence number for a fresh WebView player payload slot, if present.
pub fn webview_player_payload_seq(video_id: &str) -> Option<u64> {
    let clean_vid = video_id.trim();
    if !is_valid_youtube_id(clean_vid) {
        return None;
    }
    let now = now_epoch_secs();
    let store = webview_player_store().read();
    store
        .get(clean_vid)
        .filter(|s| now.saturating_sub(s.stored_at_epoch) < WEBVIEW_PLAYER_TTL_SECS)
        .map(|s| s.slot_seq)
}

const MAX_WEBVIEW_SABR_ONLY_CACHE_ENTRIES: usize = 128;

fn webview_sabr_only_cache() -> &'static RwLock<HashSet<(String, u64)>> {
    static CACHE: OnceLock<RwLock<HashSet<(String, u64)>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashSet::new()))
}

/// Records that `(video_id, slot_seq)` was already confirmed to contain zero direct/cipher URLs
/// (100% SABR-only), preventing redundant post-Phase-1 and Phase-2 `libqjs` re-runs even when a
/// late `poToken` arrives for the same WebView payload sequence.
pub fn mark_webview_payload_sabr_only(video_id: &str, seq: u64) {
    let clean_vid = video_id.trim();
    if !is_valid_youtube_id(clean_vid) {
        return;
    }
    let mut cache = webview_sabr_only_cache().write();
    if cache.len() >= MAX_WEBVIEW_SABR_ONLY_CACHE_ENTRIES {
        cache.clear();
    }
    cache.insert((clean_vid.to_string(), seq));
}

/// Returns `true` if `(video_id, slot_seq)` has already been confirmed 100% SABR-only.
pub fn is_webview_payload_sabr_only(video_id: &str, seq: u64) -> bool {
    let clean_vid = video_id.trim();
    if !is_valid_youtube_id(clean_vid) {
        return false;
    }
    webview_sabr_only_cache()
        .read()
        .contains(&(clean_vid.to_string(), seq))
}

/// Returns the WebView-captured `playerJsUrl` hint for `video_id`, if present and non-expired.
pub fn get_webview_player_js_url_hint(video_id: &str) -> Option<String> {
    let clean_vid = video_id.trim();
    if !is_valid_youtube_id(clean_vid) {
        return None;
    }
    let now = now_epoch_secs();
    let store = webview_player_store().read();
    store
        .get(clean_vid)
        .filter(|s| now.saturating_sub(s.stored_at_epoch) < WEBVIEW_PLAYER_TTL_SECS)
        .and_then(|s| s.player_js_url.clone())
}

/// Returns the WebView-captured `signatureTimestamp` (`sts`) hint for `video_id`, if fresh.
fn get_webview_sts_hint(video_id: &str) -> Option<u32> {
    let clean_vid = video_id.trim();
    if !is_valid_youtube_id(clean_vid) {
        return None;
    }
    let now = now_epoch_secs();
    let store = webview_player_store().read();
    store
        .get(clean_vid)
        .filter(|s| now.saturating_sub(s.stored_at_epoch) < WEBVIEW_PLAYER_TTL_SECS)
        .and_then(|s| s.sts)
}

/// Waits up to `max_wait` for either a fresh `poToken` or a newer WebView player payload slot
/// (`slot_seq != seen_seq`), waking immediately on arrival.
pub async fn wait_for_pot_or_webview_player(
    video_id: &str,
    seen_seq: Option<u64>,
    max_wait: Duration,
) -> (bool, Option<u64>) {
    let clean_vid = video_id.trim();
    let check_now = || -> (bool, Option<u64>) {
        let pot = has_fresh_po_token(clean_vid);
        let seq = webview_player_payload_seq(clean_vid);
        (pot, seq)
    };
    if max_wait.is_zero() {
        return check_now();
    }
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        let pot_notified = session_token_notify().notified();
        let wv_notified = webview_player_notify().notified();
        tokio::pin!(pot_notified);
        tokio::pin!(wv_notified);
        pot_notified.as_mut().enable();
        wv_notified.as_mut().enable();

        let (pot, seq) = check_now();
        if pot || (seq.is_some() && seq != seen_seq) {
            return (pot, seq);
        }
        let now_inst = tokio::time::Instant::now();
        if now_inst >= deadline {
            return (pot, seq);
        }
        let remaining = deadline.saturating_duration_since(now_inst);
        tokio::select! {
            _ = &mut pot_notified => continue,
            _ = &mut wv_notified => continue,
            _ = tokio::time::sleep(remaining) => return check_now(),
        }
    }
}

pub fn has_webview_player_payload(video_id: &str) -> bool {
    webview_player_payload_seq(video_id).is_some()
}

#[derive(Debug, Clone)]
struct CachedPlayerJs {
    hash: String,
    sts: Option<u32>,
    js_source: String,
    fetched_at_epoch: u64,
}

fn player_js_cache() -> &'static RwLock<Option<CachedPlayerJs>> {
    static CACHE: OnceLock<RwLock<Option<CachedPlayerJs>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(None))
}

fn player_js_fetch_lock() -> &'static AsyncMutex<()> {
    static LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| AsyncMutex::new(()))
}

#[derive(Default)]
struct QjsSolvedCache {
    sigs: HashMap<(String, String), String>,
    ns: HashMap<(String, String), String>,
}

fn qjs_solved_cache() -> &'static RwLock<QjsSolvedCache> {
    static CACHE: OnceLock<RwLock<QjsSolvedCache>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(QjsSolvedCache::default()))
}

fn next_script_seq() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

#[inline]
fn has_fresh_po_token_locked(store: &SessionTokenStore, clean_vid: &str, now: u64) -> bool {
    if is_valid_youtube_id(clean_vid) {
        if let Some(entry) = store.by_video.get(clean_vid) {
            if entry
                .po_token
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty())
            {
                return true;
            }
        }
    }
    store
        .latest
        .po_token
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty())
        && store.latest.po_token_updated_at_epoch > 0
        && now.saturating_sub(store.latest.po_token_updated_at_epoch) < FRESH_GLOBAL_POT_MAX_AGE_SECS
}

/// Returns `true` immediately when a fresh non-empty `po_token` is cached
/// for `video_id` (or globally within `FRESH_GLOBAL_POT_MAX_AGE_SECS`).
pub fn has_fresh_po_token(video_id: &str) -> bool {
    let now = now_epoch_secs();
    let store = session_store().read();
    has_fresh_po_token_locked(&store, video_id.trim(), now)
}

/// Waits up to `max_wait` for a fresh non-empty `po_token` for `video_id`
/// (or a fresh `< 5 min` global WebView `po_token`).
/// Returns `true` immediately when already present, or `false` on timeout.
pub async fn wait_for_pot_or_session(video_id: &str, max_wait: Duration) -> bool {
    let clean_vid = video_id.trim();
    if max_wait.is_zero() {
        let now = now_epoch_secs();
        let store = session_store().read();
        return has_fresh_po_token_locked(&store, clean_vid, now);
    }
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        let notified = session_token_notify().notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let now = now_epoch_secs();
            let store = session_store().read();
            if has_fresh_po_token_locked(&store, clean_vid, now) {
                return true;
            }
        }
        let now_inst = tokio::time::Instant::now();
        if now_inst >= deadline {
            return false;
        }
        let remaining = deadline.saturating_duration_since(now_inst);
        match tokio::time::timeout(remaining, &mut notified).await {
            Ok(()) => continue,
            Err(_) => {
                let now = now_epoch_secs();
                let store = session_store().read();
                return has_fresh_po_token_locked(&store, clean_vid, now);
            }
        }
    }
}

/// Decodes a `pot://token/<raw_or_percent_encoded_token>` synthetic signal if present.
fn extract_pot_token_signal(raw_input: &str) -> Option<String> {
    let trimmed = raw_input.trim();
    let prefix_len = POT_TOKEN_SIGNAL_PREFIX.len();
    if trimmed.len() <= prefix_len
        || !trimmed[..prefix_len].eq_ignore_ascii_case(POT_TOKEN_SIGNAL_PREFIX)
    {
        return None;
    }
    let token_part = trimmed[prefix_len..]
        .split('?')
        .next()
        .unwrap_or("")
        .split('#')
        .next()
        .unwrap_or("")
        .trim();
    if token_part.is_empty() {
        return None;
    }
    let bytes = token_part.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                decoded.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(decoded)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| Some(token_part.to_string()))
}

#[inline]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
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

#[inline]
fn is_known_audio_itag(itag: u32) -> bool {
    matches!(
        itag,
        139 | 140 | 141 | 171 | 172 | 249 | 250 | 251 | 256 | 258 | 327 | 328
    )
}

#[inline]
fn evict_oldest_session_if_full(store: &mut SessionTokenStore, incoming_vid: &str) {
    if store.by_video.len() >= MAX_SESSION_VIDEOS && !store.by_video.contains_key(incoming_vid) {
        if let Some(oldest_key) = store
            .by_video
            .iter()
            .min_by_key(|(_, val)| val.updated_at_epoch)
            .map(|(k, _)| k.clone())
        {
            store.by_video.remove(&oldest_key);
        }
    }
}

/// Percent-encodes a query parameter value according to RFC 3986 unreserved characters.
fn percent_encode_query_value(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + input.len() / 4);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
    }
    out
}

/// Checks whether a URL already carries a non-empty `pot=` query parameter.
fn url_has_pot_param(url: &str) -> bool {
    if let Ok(parsed) = Url::parse(url) {
        for (k, v) in parsed.query_pairs() {
            if k.eq_ignore_ascii_case("pot") && !v.trim().is_empty() {
                return true;
            }
        }
        return false;
    }
    url.contains("?pot=") || url.contains("&pot=")
}

/// Appends `&pot=<url_encoded_pot>` to a GVS stream URL when `pot` is non-empty and absent.
fn append_pot_param_if_missing(clean_url: &str, po_token: Option<&str>) -> String {
    let Some(pot) = po_token.map(str::trim).filter(|s| !s.is_empty()) else {
        return clean_url.to_string();
    };
    if url_has_pot_param(clean_url) {
        return clean_url.to_string();
    }
    let sep = if clean_url.contains('?') { '&' } else { '?' };
    format!("{clean_url}{sep}pot={}", percent_encode_query_value(pot))
}

fn extract_query_param(url: &str, target: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    for (k, v) in parsed.query_pairs() {
        if k.eq_ignore_ascii_case(target) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn replace_or_append_query_param(url: &str, key: &str, value: &str) -> String {
    let encoded_key = percent_encode_query_value(key);
    let encoded_val = percent_encode_query_value(value);
    let Some((base, rest)) = url.split_once('?') else {
        return format!("{url}?{encoded_key}={encoded_val}");
    };
    let (query, frag) = match rest.split_once('#') {
        Some((q, f)) => (q, Some(f)),
        None => (rest, None),
    };
    let mut parts: Vec<String> = Vec::with_capacity(16);
    let mut replaced = false;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let pair_key = pair.split('=').next().unwrap_or("");
        if pair_key.eq_ignore_ascii_case(key) || pair_key.eq_ignore_ascii_case(&encoded_key) {
            if !replaced {
                parts.push(format!("{encoded_key}={encoded_val}"));
                replaced = true;
            }
        } else {
            parts.push(pair.to_string());
        }
    }
    if !replaced {
        parts.push(format!("{encoded_key}={encoded_val}"));
    }
    match frag {
        Some(f) => format!("{base}?{}#{f}", parts.join("&")),
        None => format!("{base}?{}", parts.join("&")),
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

    let clean_vid = video_id.trim();
    let mut po_token_changed = false;
    let mut visitor_changed = false;
    let dedup_new_pot = match p_tok.as_deref() {
        Some(p) if is_valid_youtube_id(clean_vid) => Some(record_unique_pot_for_video(clean_vid, p)),
        _ => None,
    };
    let mut store = session_store().write();
    if let Some(ref v) = v_tok {
        if store.latest.visitor_data.as_deref() != Some(v.as_str()) {
            visitor_changed = true;
        }
        store.latest.visitor_data = Some(v.clone());
    }
    if let Some(ref p) = p_tok {
        po_token_changed = match dedup_new_pot {
            Some(is_new) => is_new,
            None => store.latest.po_token.as_deref() != Some(p.as_str()),
        };
        store.latest.po_token = Some(p.clone());
        store.latest.po_token_updated_at_epoch = now;
    }
    if let Some(ref c) = c_tok {
        store.latest.cookies = Some(c.clone());
    }
    store.latest.updated_at_epoch = now;

    if is_valid_youtube_id(clean_vid) {
        evict_oldest_session_if_full(&mut store, clean_vid);
        let entry = store.by_video.entry(clean_vid.to_string()).or_default();
        if let Some(v) = v_tok {
            if entry.visitor_data.as_deref() != Some(v.as_str()) {
                visitor_changed = true;
            }
            entry.visitor_data = Some(v);
        }
        if let Some(p) = p_tok {
            entry.po_token = Some(p);
            entry.po_token_updated_at_epoch = now;
        }
        if let Some(c) = c_tok {
            entry.cookies = Some(c);
        }
        entry.updated_at_epoch = now;
    }
    let has_visitor = store.latest.visitor_data.is_some();
    let has_pot = has_fresh_po_token_locked(&store, clean_vid, now);
    let has_cookies = store.latest.cookies.is_some();
    drop(store);

    if po_token_changed || visitor_changed {
        session_token_notify().notify_waiters();
    }
    info!(
        "Updated YouTube session tokens (vid='{}', visitor={}, pot={}, pot_new={}, cookies={})",
        clean_vid, has_visitor, has_pot, po_token_changed, has_cookies
    );
}

/// Extracts a named cookie value from a semicolon-delimited `Cookie` header.
fn extract_cookie_value<'a>(cookie_header: &'a str, target_name: &str) -> Option<&'a str> {
    for pair in cookie_header.split(';') {
        let trimmed = pair.trim();
        if let Some((name, value)) = trimmed.split_once('=') {
            if name.trim() == target_name {
                let v = value.trim();
                if !v.is_empty() {
                    return Some(v);
                }
            }
        }
    }
    None
}

/// Computes YouTube's `Authorization: SAPISIDHASH <ts>_<sha1>` header from `SAPISID`
/// (falling back to `__Secure-3PAPISID` / `__Secure-1PAPISID`).
/// Returns `None` when no SAPISID cookie is present so `MWEB` runs cleanly cookieless.
fn compute_sapisidhash_header(cookie_header: &str, origin: &str) -> Option<String> {
    let sapisid = extract_cookie_value(cookie_header, "SAPISID")
        .or_else(|| extract_cookie_value(cookie_header, "__Secure-3PAPISID"))
        .or_else(|| extract_cookie_value(cookie_header, "__Secure-1PAPISID"))?;
    let ts = now_epoch_secs();
    let mut hasher = Sha1::new();
    hasher.update(format!("{ts} {sapisid} {origin}").as_bytes());
    let digest = hex::encode(hasher.finalize());
    Some(format!("SAPISIDHASH {ts}_{digest}"))
}

/// Captures EITHER a synthetic `pot://token/<raw_po_token>` signal OR a live verified
/// `googlevideo.com/videoplayback` URL directly from Chromium playback.
pub fn ingest_live_youtube_stream(
    video_id: &str,
    stream_url: &str,
    user_agent: &str,
) -> LiveStreamIngestOutcome {
    let clean_vid = video_id.trim();
    let raw_url = stream_url.trim();
    if !is_valid_youtube_id(clean_vid) {
        return LiveStreamIngestOutcome::default();
    }

    if let Some(raw_pot) = extract_pot_token_signal(raw_url) {
        let now = now_epoch_secs();
        let pot_len = raw_pot.len();
        let captured_new_pot = record_unique_pot_for_video(clean_vid, &raw_pot);
        let mut store = session_store().write();
        evict_oldest_session_if_full(&mut store, clean_vid);
        store.latest.po_token = Some(raw_pot.clone());
        store.latest.po_token_updated_at_epoch = now;
        store.latest.updated_at_epoch = now;

        let entry = store.by_video.entry(clean_vid.to_string()).or_default();
        entry.po_token = Some(raw_pot);
        entry.po_token_updated_at_epoch = now;
        entry.updated_at_epoch = now;
        drop(store);

        if captured_new_pot {
            session_token_notify().notify_waiters();
            info!(
                "Captured live WebView poToken (vid='{}', pot_len={}, source='pot_signal')",
                clean_vid, pot_len
            );
        }
        return LiveStreamIngestOutcome {
            itag: None,
            captured_new_pot,
            po_token_len: pot_len,
            cached_stream: false,
        };
    }

    if !is_googlevideo_url(raw_url) {
        return LiveStreamIngestOutcome::default();
    }
    if is_sabr_or_youtube_hls_url(raw_url, DownloadProtocol::YouTube) {
        return LiveStreamIngestOutcome::default();
    }
    let Ok(parsed) = Url::parse(raw_url) else {
        return LiveStreamIngestOutcome::default();
    };
    if !parsed.path().contains("/videoplayback") {
        return LiveStreamIngestOutcome::default();
    }

    let mut itag: Option<u32> = None;
    let mut pot: Option<String> = None;
    let mut clen: u64 = 0;
    let mut mime = String::new();
    let mut expire_epoch: u64 = 0;

    for (k, v) in parsed.query_pairs() {
        let key = k.as_ref();
        if key.eq_ignore_ascii_case("itag") {
            itag = v.trim().parse::<u32>().ok();
        } else if key.eq_ignore_ascii_case("pot") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                pot = Some(trimmed.to_string());
            }
        } else if key.eq_ignore_ascii_case("clen") {
            if let Ok(n) = v.trim().parse::<u64>() {
                if n > 0 {
                    clen = n;
                }
            }
        } else if key.eq_ignore_ascii_case("mime") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                mime = trimmed.to_string();
            }
        } else if key.eq_ignore_ascii_case("expire") {
            if let Ok(ts) = v.trim().parse::<u64>() {
                if ts > 0 {
                    expire_epoch = ts;
                }
            }
        }
    }

    if itag.is_none() && pot.is_none() {
        return LiveStreamIngestOutcome::default();
    }

    let now = now_epoch_secs();
    let effective_expire = if expire_epoch > now {
        expire_epoch
    } else {
        now.saturating_add(INNERTUBE_DEFAULT_TTL_SECS)
    };
    if effective_expire <= now.saturating_add(LIVE_STREAM_EXPIRE_SAFETY_MARGIN_SECS) {
        return LiveStreamIngestOutcome::default();
    }

    let clean_url = strip_gvs_transient_params(raw_url);
    if clean_url.is_empty() {
        return LiveStreamIngestOutcome::default();
    }
    let effective_ua = {
        let ua = user_agent.trim();
        if ua.is_empty() {
            DEFAULT_LIVE_STREAM_UA.to_string()
        } else {
            ua.to_string()
        }
    };

    let mut outcome = LiveStreamIngestOutcome {
        itag,
        captured_new_pot: false,
        po_token_len: pot.as_ref().map_or(0, String::len),
        cached_stream: false,
    };

    let mut store = session_store().write();
    evict_oldest_session_if_full(&mut store, clean_vid);
    let prev_pot = store
        .by_video
        .get(clean_vid)
        .and_then(|e| e.po_token.clone());

    if let Some(ref p) = pot {
        outcome.captured_new_pot = prev_pot.as_deref() != Some(p.as_str());
        store.latest.po_token = Some(p.clone());
        store.latest.po_token_updated_at_epoch = now;
        store.latest.updated_at_epoch = now;
    }

    let entry = store.by_video.entry(clean_vid.to_string()).or_default();
    if let Some(p) = pot {
        entry.po_token = Some(p);
        entry.po_token_updated_at_epoch = now;
    }
    entry.updated_at_epoch = now;

    if let Some(itag_val) = itag {
        entry.direct_playback_urls.insert(
            itag_val,
            LiveYoutubeStreamEntry {
                video_id: clean_vid.to_string(),
                itag: itag_val,
                clean_url,
                user_agent: effective_ua,
                mime_type: mime,
                content_length_bytes: clen,
                expire_epoch_secs: effective_expire,
                captured_at_epoch: now,
            },
        );
        outcome.cached_stream = true;
    }
    drop(store);

    if outcome.po_token_len > 0 || outcome.cached_stream {
        session_token_notify().notify_waiters();
    }
    if outcome.captured_new_pot {
        info!(
            "Captured live WebView poToken (vid='{}', pot_len={}, source='videoplayback')",
            clean_vid, outcome.po_token_len
        );
    }
    if outcome.cached_stream {
        if let Some(itag_val) = outcome.itag {
            info!(
                "Cached live WebView GVS stream (vid='{}', itag={}, clen={}, pot={})",
                clean_vid,
                itag_val,
                clen,
                outcome.po_token_len > 0
            );
        }
    }
    outcome
}

/// Records a direct playback URL + User-Agent captured from the playing WebView for `itag`.
pub fn record_webview_playback_url(video_id: &str, itag: u32, url: &str, user_agent: &str) {
    let clean_vid = video_id.trim();
    let clean_url = strip_gvs_transient_params(url);
    if !is_valid_youtube_id(clean_vid) || clean_url.is_empty() {
        return;
    }
    let now = now_epoch_secs();
    let expire_epoch = extract_url_expire_epoch(&clean_url)
        .unwrap_or_else(|| now.saturating_add(INNERTUBE_DEFAULT_TTL_SECS));
    let mut store = session_store().write();
    evict_oldest_session_if_full(&mut store, clean_vid);
    let entry = store.by_video.entry(clean_vid.to_string()).or_default();
    let ua = user_agent.trim();
    entry.direct_playback_urls.insert(
        itag,
        LiveYoutubeStreamEntry {
            video_id: clean_vid.to_string(),
            itag,
            clean_url,
            user_agent: if ua.is_empty() {
                DEFAULT_LIVE_STREAM_UA.to_string()
            } else {
                ua.to_string()
            },
            mime_type: String::new(),
            content_length_bytes: 0,
            expire_epoch_secs: expire_epoch,
            captured_at_epoch: now,
        },
    );
    entry.updated_at_epoch = now;
    drop(store);
    session_token_notify().notify_waiters();
}

/// Looks up a fresh verified live WebView GVS stream by `(video_id, itag)`.
pub fn lookup_live_youtube_stream(
    video_id: &str,
    itag: Option<u32>,
    is_audio: bool,
) -> Option<LiveYoutubeStreamEntry> {
    let clean_vid = video_id.trim();
    if !is_valid_youtube_id(clean_vid) {
        return None;
    }
    let now = now_epoch_secs();
    let store = session_store().read();
    let entry = store.by_video.get(clean_vid)?;
    let is_fresh = |item: &LiveYoutubeStreamEntry| -> bool {
        item.expire_epoch_secs > now.saturating_add(LIVE_STREAM_EXPIRE_SAFETY_MARGIN_SECS)
    };

    if let Some(target_itag) = itag {
        if let Some(exact) = entry.direct_playback_urls.get(&target_itag) {
            if is_fresh(exact) {
                if !is_audio {
                    return Some(exact.clone());
                }
                let prov =
                    crate::media_fetcher::parse_audio_provenance_from_url_xtags(&exact.clean_url);
                if !prov.is_dubbed && !prov.is_descriptive {
                    return Some(exact.clone());
                }
            }
        }
    }

    if is_audio {
        return entry
            .direct_playback_urls
            .values()
            .filter(|item| {
                is_fresh(item)
                    && (item.mime_type.to_ascii_lowercase().starts_with("audio/")
                        || is_known_audio_itag(item.itag))
            })
            .filter(|item| {
                let prov =
                    crate::media_fetcher::parse_audio_provenance_from_url_xtags(&item.clean_url);
                !prov.is_dubbed && !prov.is_descriptive
            })
            .max_by_key(|item| {
                let prov =
                    crate::media_fetcher::parse_audio_provenance_from_url_xtags(&item.clean_url);
                (
                    u8::from(prov.is_original),
                    u8::from(!prov.is_drc),
                    item.content_length_bytes,
                )
            })
            .cloned();
    }

    None
}

/// Evicts a live WebView cached GVS stream after HTTP 403/410 so recovery never loops on it.
pub fn clear_expired_live_stream(video_id: &str, itag: Option<u32>, bad_url: &str) {
    let clean_vid = video_id.trim();
    if !is_valid_youtube_id(clean_vid) {
        return;
    }
    let bad_clean = strip_gvs_transient_params(bad_url);
    let mut store = session_store().write();
    if let Some(entry) = store.by_video.get_mut(clean_vid) {
        if let Some(target_itag) = itag {
            let matches = entry
                .direct_playback_urls
                .get(&target_itag)
                .is_some_and(|e| bad_clean.is_empty() || e.clean_url == bad_clean);
            if matches {
                entry.direct_playback_urls.remove(&target_itag);
            }
        }
        if !bad_clean.is_empty() {
            entry
                .direct_playback_urls
                .retain(|_, v| v.clean_url != bad_clean);
        }
    }
}

/// Returns the latest non-empty `po_token` for `video_id`, falling back to global latest.
pub fn get_latest_po_token(video_id: Option<&str>) -> Option<String> {
    let store = session_store().read();
    if let Some(vid) = video_id.map(str::trim).filter(|s| is_valid_youtube_id(s)) {
        if let Some(p) = store.by_video.get(vid).and_then(|e| e.po_token.clone()) {
            return Some(p);
        }
    }
    store.latest.po_token.clone()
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
            po_token_updated_at_epoch: if specific.po_token.is_some() {
                specific.po_token_updated_at_epoch
            } else {
                store.latest.po_token_updated_at_epoch
            },
            updated_at_epoch: specific.updated_at_epoch,
        }
    } else {
        YoutubeSessionTokens {
            visitor_data: store.latest.visitor_data.clone(),
            po_token: store.latest.po_token.clone(),
            cookies: store.latest.cookies.clone(),
            direct_playback_urls: HashMap::new(),
            po_token_updated_at_epoch: store.latest.po_token_updated_at_epoch,
            updated_at_epoch: store.latest.updated_at_epoch,
        }
    }
}

// ============================================================================
// InnerTube Error & Client Profile Definitions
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
                write!(f, "InnerTube ({client}) returned no direct/solved formats")
            }
            InnerTubeError::PreflightRejected { client, status } => {
                write!(
                    f,
                    "InnerTube ({client}) failed dual preflight gate (HTTP {status})"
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
    device_make: &'static str,
    device_model: &'static str,
    os_name: &'static str,
    os_version: &'static str,
    user_agent: &'static str,
    strategy_id: i32,
    append_pot_to_url: bool,
    send_cookies: bool,
    send_pot: bool,
    send_sts: bool,
    origin: &'static str,
    referer: &'static str,
    referer_watch_page: bool,
    use_sapisidhash: bool,
}

/// Primary cookie-capable smart-TV client (`TVHTML5_SIMPLY`, client id `75`) paired with WebView cookies, `sts`, and `visitorData`.
const TVHTML5_SIMPLY_PROFILE: InnerTubeClientProfile = InnerTubeClientProfile {
    client_name: "TVHTML5_SIMPLY",
    client_name_id: "75",
    client_version: "1.0",
    android_sdk_version: None,
    device_make: "",
    device_model: "",
    os_name: "",
    os_version: "",
    user_agent: "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version",
    strategy_id: -16,
    append_pot_to_url: false,
    send_cookies: true,
    send_pot: true,
    send_sts: true,
    origin: "https://www.youtube.com",
    referer: "https://www.youtube.com/tv",
    referer_watch_page: false,
    use_sapisidhash: false,
};

/// Apple `VISIONOS` client (client id `101`, Dec 2026): avoids iOS PO Token 403s while returning
/// direct non-SABR formats without requiring cookies or `sts`.
const VISIONOS_PROFILE: InnerTubeClientProfile = InnerTubeClientProfile {
    client_name: "VISIONOS",
    client_name_id: "101",
    client_version: "1.02",
    android_sdk_version: None,
    device_make: "Apple",
    device_model: "RealityDevice14,1",
    os_name: "visionOS",
    os_version: "2.3",
    user_agent: "com.google.ios.youtube/1.02 (RealityDevice14,1; U; CPU visionOS 2_3 like Mac OS X; en_US)",
    strategy_id: -18,
    append_pot_to_url: false,
    send_cookies: false,
    send_pot: false,
    send_sts: false,
    origin: "",
    referer: "",
    referer_watch_page: false,
    use_sapisidhash: false,
};

/// Samsung Tizen smart-TV `TVHTML5` client (`client_name: "TVHTML5"`, id `7`, `5.20260707`).
const TV_SAMSUNG_PROFILE: InnerTubeClientProfile = InnerTubeClientProfile {
    client_name: "TVHTML5",
    client_name_id: "7",
    client_version: "5.20260707",
    android_sdk_version: None,
    device_make: "Samsung",
    device_model: "UKS9800",
    os_name: "",
    os_version: "",
    user_agent: "Mozilla/5.0 (SMART-TV; Linux; Tizen 2.4.0) AppleWebKit/538.1 (KHTML, like Gecko) Version/2.4.0 TV Safari/538.1",
    strategy_id: -15,
    append_pot_to_url: false,
    send_cookies: false,
    send_pot: false,
    send_sts: true,
    origin: "https://www.youtube.com",
    referer: "https://www.youtube.com/tv",
    referer_watch_page: false,
    use_sapisidhash: false,
};

/// Profile used when deciphering WebView's live `streamingData` directly via `libqjs.so`.
const WEBVIEW_DIRECT_PROFILE: InnerTubeClientProfile = InnerTubeClientProfile {
    client_name: "WEBVIEW_DIRECT",
    client_name_id: "2",
    client_version: "2.20260301.00.00",
    android_sdk_version: None,
    device_make: "",
    device_model: "",
    os_name: "Android",
    os_version: "17",
    user_agent: DEFAULT_LIVE_STREAM_UA,
    strategy_id: -12,
    append_pot_to_url: true,
    send_cookies: true,
    send_pot: true,
    send_sts: true,
    origin: "https://m.youtube.com",
    referer: "https://m.youtube.com/",
    referer_watch_page: false,
    use_sapisidhash: false,
};

/// Working Dec 2026 Phase-1 InnerTube clients raced concurrently when `poToken` or `SAPISID` auth is present.
const CLIENT_ORDER_WITH_POT_OR_AUTH: [&InnerTubeClientProfile; 3] = [
    &VISIONOS_PROFILE,
    &TV_SAMSUNG_PROFILE,
    &TVHTML5_SIMPLY_PROFILE,
];

/// Working Dec 2026 Phase-1 InnerTube clients raced concurrently when both `poToken` and `SAPISID` auth are absent.
const CLIENT_ORDER_NO_POT: [&InnerTubeClientProfile; 3] = [
    &VISIONOS_PROFILE,
    &TV_SAMSUNG_PROFILE,
    &TVHTML5_SIMPLY_PROFILE,
];

fn has_sapisid_cookie(session: &YoutubeSessionTokens) -> bool {
    session.cookies.as_deref().is_some_and(|cookie| {
        extract_cookie_value(cookie, "SAPISID").is_some()
            || extract_cookie_value(cookie, "__Secure-3PAPISID").is_some()
            || extract_cookie_value(cookie, "__Secure-1PAPISID").is_some()
    })
}

// ============================================================================
// YouTube Player JS Cache (`24h` TTL) & Batched `libqjs.so` Solver
// ============================================================================

fn re_player_hash_iframe() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"player\\/([0-9a-fA-F]{6,16})\\/|/s/player/([0-9a-fA-F]{6,16})/"#).ok())
        .as_ref()
}

fn re_sts() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    // Strictly match exact 5-digit signatureTimestamp/sts (prevents grabbing unrelated 6-digit numbers like 208100).
    RE.get_or_init(|| Regex::new(r#"(?:"sts"|signatureTimestamp)\s*[:=]\s*(\d{5})\b"#).ok())
        .as_ref()
}

fn is_valid_sts(sts: u32) -> bool {
    (10_000..=99_999).contains(&sts)
}

fn re_sig_func_name() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"\b[a-zA-Z0-9$]+\s*&&\s*[a-zA-Z0-9$]+\.set\(\s*[a-zA-Z0-9$]+\s*,\s*(?:encodeURIComponent\s*\(\s*)?([a-zA-Z0-9$]+)\(\s*(?:decodeURIComponent\s*\(\s*)?[a-zA-Z0-9$]+"#,
        )
        .ok()
    })
    .as_ref()
}

fn re_sig_alr_set() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"\.set\([^,]{1,40},\s*(?:encodeURIComponent\s*\(\s*)?([a-zA-Z0-9$]+)\(\s*(?:decodeURIComponent\s*\(\s*)?[a-zA-Z0-9$]+\s*\)?"#,
        )
        .ok()
    })
    .as_ref()
}

fn re_sig_global_array_call() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"\b[a-zA-Z0-9$]+\[[a-zA-Z0-9$]+\[\d+\]\]\([^,]{1,40},\s*(?:encodeURIComponent\s*\(\s*)?([a-zA-Z0-9$]+)\(\s*(?:decodeURIComponent\s*\(\s*)?[a-zA-Z0-9$]+"#,
        )
        .ok()
    })
    .as_ref()
}

fn re_sig_inline_def() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"([a-zA-Z0-9$]+)=function\(a\)\{a=a\.(?:split\(""\)|\[[a-zA-Z0-9$]+\[\d+\]\]\([^)]{0,20}\));([a-zA-Z0-9$]+)(?:\.|\[)"#,
        )
        .ok()
    })
    .as_ref()
}

fn re_n_func_ref() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"\.get\("n"\)\)\s*&&\s*\([a-zA-Z0-9$]+=([a-zA-Z0-9$]+)(?:\[(\d+)\])?\("#).ok()
    })
    .as_ref()
}

fn re_n_func_ref_2026() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?:fromCharCode\(110\)|\.get\("n"\)|\.get\([a-zA-Z0-9$]+\[\d+\]\)|\[[a-zA-Z0-9$]+\[\d+\]\])[^;]{0,120}&&\s*(?:\(?\s*[a-zA-Z0-9$]+\s*=\s*)?([a-zA-Z0-9$]+)(?:\[(\d+)\])?\(\s*[a-zA-Z0-9$]+\s*\)"#,
        )
        .ok()
    })
    .as_ref()
}

fn re_n_array_dispatch() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"typeof\s+[a-zA-Z0-9$]+\s*!==?\s*["']undefined["'][^;]{0,120}?([a-zA-Z0-9$]+)\[(\d+)\]\(\s*[a-zA-Z0-9$]+\s*\)"#,
        )
        .ok()
    })
    .as_ref()
}

fn re_n_enhanced_except() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"([a-zA-Z0-9$]+)=function\([a-zA-Z0-9$]+\)\{[^}]{0,300}String\.prototype\.split\.call"#)
            .ok()
    })
    .as_ref()
}

fn re_helper_ref() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"([a-zA-Z0-9$]+)(?:\.[a-zA-Z0-9$]+|\[[a-zA-Z0-9$]+\[\d+\]\])\(a,"#).ok()
    })
    .as_ref()
}

fn re_global_table_ref() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"\b([a-zA-Z_$][a-zA-Z0-9_$]{0,3})\[\d{1,5}\]"#).ok())
        .as_ref()
}

fn extract_sts_from_js(js: &str) -> Option<u32> {
    let re = re_sts()?;
    re.captures(js)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<u32>().ok())
        .filter(|&s| is_valid_sts(s))
}

fn get_cached_player_js_mem(preferred_hash: Option<&str>) -> Option<CachedPlayerJs> {
    let now = now_epoch_secs();
    if let Some(hash) = preferred_hash {
        let map = player_js_by_hash_cache().read();
        if let Some(entry) = map.get(hash) {
            if now.saturating_sub(entry.fetched_at_epoch) < PLAYER_JS_CACHE_TTL_SECS {
                return Some(entry.clone());
            }
        }
    }
    let guard = player_js_cache().read();
    let entry = guard.as_ref()?;
    if preferred_hash.map_or(true, |hh| hh == entry.hash)
        && now.saturating_sub(entry.fetched_at_epoch) < PLAYER_JS_CACHE_TTL_SECS
    {
        Some(entry.clone())
    } else {
        None
    }
}

fn get_cached_sts_fast() -> Option<u32> {
    if let Some(mem) = get_cached_player_js_mem(None) {
        return mem.sts.filter(|&s| is_valid_sts(s));
    }
    let meta_path = discover_player_js_cache_dir().join("latest.meta");
    let raw = std::fs::read_to_string(meta_path).ok()?;
    let mut lines = raw.lines();
    let _hash = lines.next()?.trim();
    let sts_str = lines.next()?.trim();
    let fetched_epoch = lines.next()?.trim().parse::<u64>().ok()?;
    if now_epoch_secs().saturating_sub(fetched_epoch) >= PLAYER_JS_CACHE_TTL_SECS {
        return None;
    }
    sts_str.parse::<u32>().ok().filter(|&s| is_valid_sts(s))
}

fn load_player_js_from_disk(preferred_hash: Option<&str>) -> Option<CachedPlayerJs> {
    let dir = discover_player_js_cache_dir();
    if let Some(hash) = preferred_hash {
        if !hash.is_empty()
            && hash
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            let js_path = dir.join(format!("{hash}.js"));
            if let Ok(js_source) = std::fs::read_to_string(&js_path) {
                if (10_000..=PLAYER_JS_MAX_BYTES).contains(&js_source.len()) {
                    let meta_epoch = std::fs::metadata(&js_path)
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or_else(now_epoch_secs);
                    if now_epoch_secs().saturating_sub(meta_epoch) < PLAYER_JS_CACHE_TTL_SECS {
                        return Some(CachedPlayerJs {
                            hash: hash.to_string(),
                            sts: extract_sts_from_js(&js_source),
                            js_source,
                            fetched_at_epoch: meta_epoch,
                        });
                    }
                }
            }
        }
    }
    let meta_raw = std::fs::read_to_string(dir.join("latest.meta")).ok()?;
    let mut lines = meta_raw.lines();
    let hash = lines.next()?.trim().to_string();
    if hash.is_empty() || !hash.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return None;
    }
    if preferred_hash.is_some_and(|hh| hh != hash) {
        return None;
    }
    let sts = lines
        .next()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&s| is_valid_sts(s));
    let fetched_at_epoch = lines.next()?.trim().parse::<u64>().ok()?;
    if now_epoch_secs().saturating_sub(fetched_at_epoch) >= PLAYER_JS_CACHE_TTL_SECS {
        return None;
    }
    let js_path = dir.join(format!("{hash}.js"));
    let js_source = std::fs::read_to_string(js_path).ok()?;
    if js_source.len() < 10_000 || js_source.len() > PLAYER_JS_MAX_BYTES {
        return None;
    }
    Some(CachedPlayerJs {
        hash,
        sts: sts.or_else(|| extract_sts_from_js(&js_source)),
        js_source,
        fetched_at_epoch,
    })
}

fn save_player_js_to_disk(entry: &CachedPlayerJs, is_default_bundle: bool) {
    let dir = discover_player_js_cache_dir();
    let _ = std::fs::create_dir_all(&dir);
    let preserve_existing_sts = entry.sts.is_none() && {
        let map = player_js_by_hash_cache().read();
        map.get(&entry.hash).is_some_and(|e| e.sts.is_some())
    };
    if preserve_existing_sts {
        return;
    }
    let js_tmp = dir.join(format!("{}.js.tmp", entry.hash));
    let js_final = dir.join(format!("{}.js", entry.hash));
    if std::fs::write(&js_tmp, entry.js_source.as_bytes()).is_ok() {
        let _ = std::fs::rename(&js_tmp, &js_final);
    }
    {
        let mut by_hash = player_js_by_hash_cache().write();
        if entry.sts.is_none() && by_hash.get(&entry.hash).is_some_and(|e| e.sts.is_some()) {
            return;
        }
        while by_hash.len() >= MAX_PLAYER_JS_CACHE_ENTRIES && !by_hash.contains_key(&entry.hash) {
            let evict = by_hash
                .iter()
                .min_by_key(|(_, v)| v.fetched_at_epoch)
                .map(|(k, _)| k.clone());
            if let Some(k) = evict {
                by_hash.remove(&k);
            } else {
                break;
            }
        }
        by_hash.insert(entry.hash.clone(), entry.clone());
    }
    if is_default_bundle || entry.sts.is_some() {
        let existing_default_has_sts = player_js_cache()
            .read()
            .as_ref()
            .is_some_and(|e| e.hash == entry.hash && e.sts.is_some());
        if entry.sts.is_some() || !existing_default_has_sts {
            let meta_content = format!(
                "{}\n{}\n{}\n",
                entry.hash,
                entry.sts.filter(|&s| is_valid_sts(s)).unwrap_or(0),
                entry.fetched_at_epoch
            );
            let meta_tmp = dir.join("latest.meta.tmp");
            if std::fs::write(&meta_tmp, meta_content.as_bytes()).is_ok() {
                let _ = std::fs::rename(&meta_tmp, dir.join("latest.meta"));
            }
        }
    }
}

async fn fetch_player_hash(client: &Client, video_id: &str) -> Option<String> {
    let re = re_player_hash_iframe()?;
    if let Ok(resp) = client
        .get(YOUTUBE_IFRAME_API_URL)
        .timeout(PLAYER_JS_FETCH_TIMEOUT)
        .header(USER_AGENT, TV_SAMSUNG_PROFILE.user_agent)
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(text) = resp.text().await {
                if let Some(caps) = re.captures(&text) {
                    if let Some(m) = caps.get(1).or_else(|| caps.get(2)) {
                        return Some(m.as_str().to_string());
                    }
                }
            }
        }
    }

    if is_valid_youtube_id(video_id) {
        let watch_url = format!(
            "https://www.youtube.com/watch?v={video_id}&bpctr=9999999999&has_verified=1"
        );
        if let Ok(resp) = client
            .get(&watch_url)
            .timeout(PLAYER_JS_FETCH_TIMEOUT)
            .header(USER_AGENT, VISIONOS_PROFILE.user_agent)
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(text) = resp.text().await {
                    if let Some(caps) = re.captures(&text) {
                        if let Some(m) = caps.get(1).or_else(|| caps.get(2)) {
                            return Some(m.as_str().to_string());
                        }
                    }
                }
            }
        }
    }

    None
}

/// Ensures `base.js` is cached, always fetching canonical desktop `player_ias.vflset/en_US/base.js`
/// first (which includes `sts=Some(...)`) before falling back to any mobile `playerJsUrl` hint,
/// and never overwriting an existing `sts=Some(...)` entry with `sts=None`.
async fn ensure_player_js_with_hint(
    client: &Client,
    video_id: &str,
    player_js_url_hint: Option<&str>,
) -> Option<CachedPlayerJs> {
    let mut hint_url = player_js_url_hint.and_then(normalize_player_js_url);
    if hint_url.is_none() {
        hint_url = get_webview_player_js_url_hint(video_id).and_then(|u| normalize_player_js_url(&u));
    }
    let hint_hash = hint_url
        .as_deref()
        .and_then(extract_player_js_hash_from_url);
    let is_hint_bundle = hint_url.is_some();

    if let Some(mem) = get_cached_player_js_mem(hint_hash.as_deref()) {
        if mem.sts.is_some() || !is_hint_bundle {
            return Some(mem);
        }
    }
    let _guard = player_js_fetch_lock().lock().await;
    if let Some(mem) = get_cached_player_js_mem(hint_hash.as_deref()) {
        if mem.sts.is_some() || !is_hint_bundle {
            return Some(mem);
        }
    }
    if let Some(disk) = load_player_js_from_disk(hint_hash.as_deref()) {
        if disk.sts.is_some() || !is_hint_bundle {
            {
                let mut by_hash = player_js_by_hash_cache().write();
                let keep_existing = disk.sts.is_none()
                    && by_hash.get(&disk.hash).is_some_and(|e| e.sts.is_some());
                if !keep_existing {
                    while by_hash.len() >= MAX_PLAYER_JS_CACHE_ENTRIES
                        && !by_hash.contains_key(&disk.hash)
                    {
                        let evict = by_hash
                            .iter()
                            .min_by_key(|(_, v)| v.fetched_at_epoch)
                            .map(|(k, _)| k.clone());
                        if let Some(k) = evict {
                            by_hash.remove(&k);
                        } else {
                            break;
                        }
                    }
                    by_hash.insert(disk.hash.clone(), disk.clone());
                }
            }
            if !is_hint_bundle || disk.sts.is_some() {
                let mut default_cache = player_js_cache().write();
                let keep_existing = disk.sts.is_none()
                    && default_cache
                        .as_ref()
                        .is_some_and(|e| e.hash == disk.hash && e.sts.is_some());
                if !keep_existing {
                    *default_cache = Some(disk.clone());
                }
            }
            return Some(disk);
        }
    }

    let started = Instant::now();
    let mut player_urls: Vec<(String, bool)> = Vec::with_capacity(3);
    let resolved_hash = if let Some(h) = hint_hash {
        let canonical_desktop =
            format!("https://www.youtube.com/s/player/{h}/player_ias.vflset/en_US/base.js");
        player_urls.push((canonical_desktop.clone(), false));
        player_urls.push((
            format!("https://www.youtube.com/s/player/{h}/tv-player-ias.vflset/tv-player-ias.js"),
            false,
        ));
        if let Some(ref u) = hint_url {
            if u != &canonical_desktop {
                player_urls.push((u.clone(), true));
            }
        }
        h
    } else {
        let h = fetch_player_hash(client, video_id).await?;
        player_urls.push((
            format!("https://www.youtube.com/s/player/{h}/player_ias.vflset/en_US/base.js"),
            false,
        ));
        player_urls.push((
            format!("https://www.youtube.com/s/player/{h}/tv-player-ias.vflset/tv-player-ias.js"),
            false,
        ));
        h
    };

    for (url, from_hint_fallback) in &player_urls {
        let Ok(resp) = client
            .get(url)
            .timeout(PLAYER_JS_FETCH_TIMEOUT)
            .header(USER_AGENT, TV_SAMSUNG_PROFILE.user_agent)
            .send()
            .await
        else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(bytes) = resp.bytes().await else {
            continue;
        };
        if bytes.len() < 10_000 || bytes.len() > PLAYER_JS_MAX_BYTES {
            continue;
        }
        let Ok(js_source) = String::from_utf8(bytes.to_vec()) else {
            continue;
        };
        let sts = extract_sts_from_js(&js_source);
        let entry = CachedPlayerJs {
            hash: resolved_hash.clone(),
            sts,
            js_source,
            fetched_at_epoch: now_epoch_secs(),
        };
        let treat_as_default = !*from_hint_fallback || entry.sts.is_some();
        save_player_js_to_disk(&entry, treat_as_default);
        if treat_as_default {
            let mut default_cache = player_js_cache().write();
            let keep_existing = entry.sts.is_none()
                && default_cache
                    .as_ref()
                    .is_some_and(|e| e.hash == entry.hash && e.sts.is_some());
            if !keep_existing {
                *default_cache = Some(entry.clone());
            }
        }
        info!(
            "Cached YouTube player JS (hash={}, sts={:?}, bytes={}, from_hint={}) in {}ms",
            entry.hash,
            entry.sts,
            entry.js_source.len(),
            *from_hint_fallback,
            started.elapsed().as_millis()
        );
        return Some(entry);
    }

    None
}

/// Scans forward from an opening `{` or `[` to its matching closing delimiter while skipping
/// string literals, escape sequences, and single/multi-line comments safely.
fn find_matching_delimiter(src: &str, open_idx: usize, open_ch: u8, close_ch: u8) -> Option<usize> {
    let bytes = src.as_bytes();
    if open_idx >= bytes.len() || bytes[open_idx] != open_ch {
        return None;
    }
    let mut depth: usize = 0;
    let mut i = open_idx;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut escaped = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                in_block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_single || in_double || in_backtick {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if (in_single && b == b'\'')
                || (in_double && b == b'"')
                || (in_backtick && b == b'`')
            {
                in_single = false;
                in_double = false;
                in_backtick = false;
            }
            i += 1;
            continue;
        }

        if b == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                in_line_comment = true;
                i += 2;
                continue;
            }
            if bytes[i + 1] == b'*' {
                in_block_comment = true;
                i += 2;
                continue;
            }
        }
        if b == b'\'' {
            in_single = true;
        } else if b == b'"' {
            in_double = true;
        } else if b == b'`' {
            in_backtick = true;
        } else if b == open_ch {
            depth += 1;
        } else if b == close_ch {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn extract_js_function_by_name(js: &str, name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let patterns = [
        format!("{name}=function("),
        format!("var {name}=function("),
        format!("function {name}("),
    ];
    for pat in &patterns {
        let mut search_from = 0;
        while let Some(rel) = js[search_from..].find(pat.as_str()) {
            let start = search_from + rel;
            let body_search = start + pat.len();
            let Some(rel_brace) = js[body_search..].find('{') else {
                break;
            };
            let brace_idx = body_search + rel_brace;
            if let Some(end_brace) = find_matching_delimiter(js, brace_idx, b'{', b'}') {
                if end_brace > brace_idx && end_brace - start <= 180_000 {
                    let snippet = &js[start..=end_brace];
                    return Some(if snippet.starts_with("function ") {
                        snippet.to_string()
                    } else if snippet.starts_with("var ") {
                        format!("{snippet};")
                    } else {
                        format!("var {snippet};")
                    });
                }
            }
            search_from = body_search;
        }
    }
    None
}

/// Variant of `extract_js_function_by_name` strictly for read-only helper body scanning
/// (supports `let`, `const`, `var`, `function`, and property assignments like `g.BSa=function(`).
fn extract_js_helper_body_by_name(js: &str, name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let patterns = [
        format!("{name}=function("),
        format!("var {name}=function("),
        format!("let {name}=function("),
        format!("const {name}=function("),
        format!("function {name}("),
        format!(".{name}=function("),
    ];
    let bytes = js.as_bytes();
    for pat in &patterns {
        let mut search_from = 0usize;
        while let Some(rel) = js[search_from..].find(pat.as_str()) {
            let start = search_from + rel;
            // Ensure bare identifier patterns don't match the suffix of a longer identifier.
            let boundary_ok = pat.starts_with('.')
                || pat.starts_with("var ")
                || pat.starts_with("let ")
                || pat.starts_with("const ")
                || pat.starts_with("function ")
                || start == 0
                || !is_js_ident_char(bytes[start - 1]);
            let body_search = start + pat.len();
            if !boundary_ok {
                search_from = body_search;
                continue;
            }
            let Some(rel_brace) = js[body_search..].find('{') else {
                break;
            };
            let brace_idx = body_search + rel_brace;
            if let Some(end_brace) = find_matching_delimiter(js, brace_idx, b'{', b'}') {
                if end_brace > brace_idx && end_brace - start <= 64_000 {
                    return Some(js[start..=end_brace].to_string());
                }
            }
            search_from = body_search;
        }
    }
    None
}

fn extract_js_object_by_name(js: &str, name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    for prefix in ["var ", "let ", "const "] {
        let pat = format!("{prefix}{name}={{");
        if let Some(start) = js.find(&pat) {
            let brace_idx = start + pat.len() - 1;
            if let Some(end_brace) = find_matching_delimiter(js, brace_idx, b'{', b'}') {
                if end_brace - start <= 32_768 {
                    return Some(format!("{};", &js[start..=end_brace]));
                }
            }
        }
    }
    None
}

fn extract_global_string_table_for_snippet(js: &str, snippet: &str) -> Option<String> {
    let re = re_global_table_ref()?;
    let mut counts: HashMap<String, usize> = HashMap::new();
    for caps in re.captures_iter(snippet) {
        if let Some(m) = caps.get(1) {
            let name = m.as_str();
            if name != "a" && name != "b" && name != "c" && name != "d" && name != "e" {
                *counts.entry(name.to_string()).or_insert(0) += 1;
            }
        }
    }
    let best_name = counts
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(name, _)| name)?;
    for prefix in ["var ", "let ", "const "] {
        let pat_eq = format!("{prefix}{best_name}=");
        if let Some(start) = js.find(&pat_eq) {
            let rhs = start + pat_eq.len();
            let rhs_bytes = js.as_bytes();
            if rhs >= rhs_bytes.len() {
                continue;
            }
            // Match `var G = "...".split("...");` / `var G = '...'.split('...');`
            if rhs_bytes[rhs] == b'"' || rhs_bytes[rhs] == b'\'' {
                if let Some(semi_rel) = js[rhs..].find(';') {
                    if semi_rel <= 262_144 && js[rhs..rhs + semi_rel].contains(".split(") {
                        return Some(format!("{};", &js[start..start + pat_eq.len() + semi_rel]));
                    }
                }
            } else if rhs_bytes[rhs] == b'[' {
                // Match `var G = [...];`
                if let Some(end_bracket) = find_matching_delimiter(js, rhs, b'[', b']') {
                    if end_bracket - start <= 262_144 {
                        return Some(format!("{};", &js[start..=end_bracket]));
                    }
                }
            }
        }
    }
    None
}

fn extract_sig_solver_js(js: &str) -> Option<String> {
    let mut func_name = re_sig_func_name()
        .and_then(|re| re.captures(js))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string());

    if func_name.is_none() {
        if let Some(alr_pos) = js.find("\"alr\",\"yes\"").or_else(|| js.find("'alr','yes'")) {
            let window_start = alr_pos.saturating_sub(600);
            let window_end = (alr_pos + 1200).min(js.len());
            let slice = &js[window_start..window_end];
            func_name = re_sig_alr_set()
                .and_then(|re| re.captures(slice))
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string());
        }
    }

    if func_name.is_none() {
        func_name = re_sig_global_array_call()
            .and_then(|re| re.captures(js))
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string());
    }

    let mut helper_name: Option<String> = None;
    if func_name.is_none() {
        if let Some(caps) = re_sig_inline_def().and_then(|re| re.captures(js)) {
            func_name = caps.get(1).map(|m| m.as_str().to_string());
            helper_name = caps.get(2).map(|m| m.as_str().to_string());
        }
    }

    let fn_name = func_name?;
    let fn_def = extract_js_function_by_name(js, &fn_name)?;
    let has_split_join = (fn_def.contains("split(\"\")") && fn_def.contains("join(\"\")"))
        || (fn_def.contains('[') && fn_def.contains(']'));
    if !has_split_join {
        return None;
    }
    let helper = helper_name.or_else(|| {
        re_helper_ref()
            .and_then(|re| re.captures(&fn_def))
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
    });
    let helper_def = helper
        .as_deref()
        .and_then(|h| extract_js_object_by_name(js, h))
        .unwrap_or_default();
    let combined_core = format!("{helper_def}\n{fn_def}\nvar __ofa_sig = {fn_name};\n");
    let table_preamble = extract_global_string_table_for_snippet(js, &combined_core)
        .unwrap_or_default();
    Some(format!("{table_preamble}\n{combined_core}"))
}

fn resolve_array_entry_fn_name(js: &str, arr_name: &str, idx: usize) -> Option<String> {
    for prefix in ["var ", "let ", "const "] {
        let pat = format!("{prefix}{arr_name}=[");
        if let Some(start) = js.find(&pat) {
            let bracket = start + pat.len() - 1;
            if let Some(end_bracket) = find_matching_delimiter(js, bracket, b'[', b']') {
                let inner = &js[bracket + 1..end_bracket];
                if let Some(entry) = inner
                    .split(',')
                    .nth(idx)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(entry.to_string());
                }
            }
        }
    }
    None
}

const STRING_TABLE_MAX_BYTES: usize = 512 * 1024;
const N_FN_MAX_BYTES: usize = 180_000;
const N_FN_ANCHOR_MAX_BACK: usize = 16_000;

#[derive(Debug, Clone)]
struct ResolvedStringTable {
    var_name: String,
    declaration_js: String,
    idx_n: Option<usize>,
    idx_enhanced_except: Option<usize>,
    idx_get: Option<usize>,
    idx_set: Option<usize>,
    idx_split: Option<usize>,
}

impl ResolvedStringTable {
    fn match_score(&self) -> usize {
        let mut score = 0usize;
        if self.idx_enhanced_except.is_some() {
            score += 4;
        }
        if self.idx_n.is_some() {
            score += 1;
        }
        if self.idx_get.is_some() {
            score += 2;
        }
        if self.idx_set.is_some() {
            score += 2;
        }
        if self.idx_split.is_some() {
            score += 2;
        }
        score
    }
}

#[inline]
fn is_js_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'$' || b == b'_'
}

fn is_js_reserved_or_builtin(name: &str) -> bool {
    matches!(
        name,
        "if" | "for"
            | "while"
            | "return"
            | "typeof"
            | "new"
            | "var"
            | "let"
            | "const"
            | "function"
            | "String"
            | "Number"
            | "Array"
            | "Object"
            | "Boolean"
            | "Date"
            | "Math"
            | "JSON"
            | "Error"
            | "parseInt"
            | "parseFloat"
            | "decodeURIComponent"
            | "encodeURIComponent"
            | "isNaN"
    )
}

fn unescape_js_literal(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'n' => {
                    out.push('\n');
                    i += 2;
                }
                b'r' => {
                    out.push('\r');
                    i += 2;
                }
                b't' => {
                    out.push('\t');
                    i += 2;
                }
                b'\\' => {
                    out.push('\\');
                    i += 2;
                }
                b'\'' => {
                    out.push('\'');
                    i += 2;
                }
                b'"' => {
                    out.push('"');
                    i += 2;
                }
                b'x' if i + 3 < bytes.len() => {
                    if let Ok(hex) = std::str::from_utf8(&bytes[i + 2..i + 4]) {
                        if let Ok(val) = u8::from_str_radix(hex, 16) {
                            out.push(val as char);
                            i += 4;
                            continue;
                        }
                    }
                    out.push('\\');
                    out.push('x');
                    i += 2;
                }
                b'u' if i + 5 < bytes.len() => {
                    if let Ok(hex) = std::str::from_utf8(&bytes[i + 2..i + 6]) {
                        if let Ok(val) = u32::from_str_radix(hex, 16) {
                            if let Some(ch) = char::from_u32(val) {
                                out.push(ch);
                                i += 6;
                                continue;
                            }
                        }
                    }
                    out.push('\\');
                    out.push('u');
                    i += 2;
                }
                other => {
                    out.push(other as char);
                    i += 2;
                }
            }
        } else {
            let rest = &raw[i..];
            if let Some(ch) = rest.chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
        }
    }
    out
}

fn read_js_string_literal(js: &str, quote_idx: usize) -> Option<(String, usize)> {
    let bytes = js.as_bytes();
    let quote = *bytes.get(quote_idx)?;
    if quote != b'\'' && quote != b'"' {
        return None;
    }
    let mut i = quote_idx + 1;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == quote {
            let raw = &js[quote_idx + 1..i];
            return Some((unescape_js_literal(raw), i));
        }
        i += 1;
    }
    None
}

fn parse_js_string_table_rhs(js: &str, rhs: usize) -> Option<(usize, Vec<String>)> {
    let bytes = js.as_bytes();
    if rhs >= bytes.len() {
        return None;
    }
    if bytes[rhs] == b'\'' || bytes[rhs] == b'"' {
        // Match `'a}b}c'.split('}')` or `"a;b;c".split(";")`
        let (joined, end_quote) = read_js_string_literal(js, rhs)?;
        let after = js[end_quote + 1..].trim_start();
        if !after.starts_with(".split(") {
            return None;
        }
        let split_rel = js[end_quote + 1..].find(".split(")?;
        let arg_start = end_quote + 1 + split_rel + ".split(".len();
        let arg_trimmed_offset = js[arg_start..]
            .bytes()
            .position(|b| !b.is_ascii_whitespace())?;
        let sep_quote_idx = arg_start + arg_trimmed_offset;
        let (sep, sep_end_quote) = read_js_string_literal(js, sep_quote_idx)?;
        if sep.is_empty() {
            return None;
        }
        let close_paren_rel = js[sep_end_quote + 1..].find(')')?;
        let end_idx = sep_end_quote + 1 + close_paren_rel;
        if end_idx - rhs > STRING_TABLE_MAX_BYTES {
            return None;
        }
        let entries: Vec<String> = joined.split(&sep).map(|s| s.to_string()).collect();
        if entries.len() < 40 {
            return None;
        }
        return Some((end_idx, entries));
    }

    if bytes[rhs] == b'[' {
        let end_bracket = find_matching_delimiter(js, rhs, b'[', b']')?;
        if end_bracket - rhs > STRING_TABLE_MAX_BYTES {
            return None;
        }
        let mut entries: Vec<String> = Vec::new();
        let mut i = rhs + 1;
        while i < end_bracket {
            let b = bytes[i];
            if b.is_ascii_whitespace() || b == b',' {
                i += 1;
                continue;
            }
            if b == b'\'' || b == b'"' {
                let (val, end_q) = read_js_string_literal(js, i)?;
                entries.push(val);
                i = end_q + 1;
            } else {
                // Skip non-string elements safely to keep indices aligned
                let start_tok = i;
                while i < end_bracket && bytes[i] != b',' {
                    if bytes[i] == b'(' {
                        if let Some(c) = find_matching_delimiter(js, i, b'(', b')') {
                            i = c + 1;
                            continue;
                        }
                    } else if bytes[i] == b'[' {
                        if let Some(c) = find_matching_delimiter(js, i, b'[', b']') {
                            i = c + 1;
                            continue;
                        }
                    } else if bytes[i] == b'{' {
                        if let Some(c) = find_matching_delimiter(js, i, b'{', b'}') {
                            i = c + 1;
                            continue;
                        }
                    }
                    i += 1;
                }
                if i > start_tok {
                    entries.push(String::new());
                }
            }
        }
        if entries.len() < 40 {
            return None;
        }
        return Some((end_bracket, entries));
    }
    None
}

fn discover_n_string_table(js: &str) -> Option<ResolvedStringTable> {
    static RE_TABLE_DECL: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE_TABLE_DECL
        .get_or_init(|| Regex::new(r#"\b(?:var|let|const)\s+([a-zA-Z_$][a-zA-Z0-9_$]{0,12})\s*="#).ok())
        .as_ref()?;

    let mut best: Option<ResolvedStringTable> = None;
    let mut scanned = 0usize;
    for caps in re.captures_iter(js) {
        if scanned >= 160 {
            break;
        }
        let Some(full_match) = caps.get(0) else {
            continue;
        };
        let Some(name_match) = caps.get(1) else {
            continue;
        };
        let after_eq = full_match.end();
        let Some(ws_len) = js[after_eq..].bytes().position(|b| !b.is_ascii_whitespace()) else {
            continue;
        };
        let rhs = after_eq + ws_len;
        let first_b = js.as_bytes()[rhs];
        if first_b != b'\'' && first_b != b'"' && first_b != b'[' {
            continue;
        }
        let Some((end_idx, entries)) = parse_js_string_table_rhs(js, rhs) else {
            continue;
        };
        scanned += 1;
        let idx_n = entries.iter().position(|e| e == "n");
        let idx_enhanced_except = entries.iter().position(|e| e == "enhanced_except_");
        let idx_get = entries.iter().position(|e| e == "get");
        let idx_set = entries.iter().position(|e| e == "set");
        let idx_split = entries.iter().position(|e| e == "split");
        let mut decl = js[full_match.start()..=end_idx].to_string();
        if !decl.ends_with(';') {
            decl.push(';');
        }
        let candidate = ResolvedStringTable {
            var_name: name_match.as_str().to_string(),
            declaration_js: decl,
            idx_n,
            idx_enhanced_except,
            idx_get,
            idx_set,
            idx_split,
        };
        let score = candidate.match_score();
        if score == 0 {
            continue;
        }
        let replace = match &best {
            None => true,
            Some(prev) => score > prev.match_score(),
        };
        if replace {
            best = Some(candidate);
            if best
                .as_ref()
                .is_some_and(|t| t.idx_enhanced_except.is_some() && t.idx_n.is_some() && t.idx_get.is_some() && t.idx_set.is_some())
            {
                break;
            }
        }
    }
    best
}

/// Walks backward from `anchor_pos` to find the enclosing top-level named JS function
/// whose closing brace strictly spans past `anchor_pos` (skipping inner closures).
fn extract_enclosing_js_function(js: &str, anchor_pos: usize, max_back: usize) -> Option<(String, String)> {
    let mut win_start = anchor_pos.saturating_sub(max_back);
    while win_start < anchor_pos && !js.is_char_boundary(win_start) {
        win_start += 1;
    }
    let mut cursor = anchor_pos;
    let bytes = js.as_bytes();
    while cursor > win_start {
        let search_slice = &js[win_start..cursor];
        let Some(rel_eq_fn) = search_slice.rfind("=function(") else {
            break;
        };
        let fn_eq_pos = win_start + rel_eq_fn;
        let name_end = fn_eq_pos;
        let mut name_start = name_end;
        while name_start > 0 && is_js_ident_char(bytes[name_start - 1]) {
            name_start -= 1;
        }
        let name = js[name_start..name_end].trim();
        // Skip anonymous/property assignments like `.foo=function(`
        let preceded_by_dot = name_start > 0 && bytes[name_start - 1] == b'.';
        if !name.is_empty() && !preceded_by_dot && !is_js_reserved_or_builtin(name) {
            if let Some(rel_brace) = js[fn_eq_pos..].find('{') {
                let brace_idx = fn_eq_pos + rel_brace;
                if let Some(end_brace) = find_matching_delimiter(js, brace_idx, b'{', b'}') {
                    if end_brace >= anchor_pos && end_brace - name_start <= N_FN_MAX_BYTES {
                        let def_start = if name_start >= 4 && &bytes[name_start - 4..name_start] == b"var " {
                            name_start - 4
                        } else {
                            name_start
                        };
                        let snippet = &js[def_start..=end_brace];
                        let normalized = if snippet.starts_with("var ") {
                            format!("{snippet};")
                        } else {
                            format!("var {snippet};")
                        };
                        return Some((name.to_string(), normalized));
                    }
                }
            }
        }
        cursor = fn_eq_pos;
    }

    // Also handle `function Fn(a){...}` declaration syntax
    let mut fn_cursor = anchor_pos;
    while fn_cursor > win_start {
        let search_slice = &js[win_start..fn_cursor];
        let Some(rel_fn) = search_slice.rfind("function ") else {
            break;
        };
        let kw_pos = win_start + rel_fn;
        let after_kw = kw_pos + "function ".len();
        let mut name_end = after_kw;
        while name_end < bytes.len() && is_js_ident_char(bytes[name_end]) {
            name_end += 1;
        }
        let name = js[after_kw..name_end].trim();
        if !name.is_empty() && !is_js_reserved_or_builtin(name) {
            if let Some(rel_paren) = js[name_end..].find('(') {
                if rel_paren <= 2 {
                    if let Some(rel_brace) = js[name_end + rel_paren..].find('{') {
                        let brace_idx = name_end + rel_paren + rel_brace;
                        if let Some(end_brace) = find_matching_delimiter(js, brace_idx, b'{', b'}') {
                            if end_brace >= anchor_pos && end_brace - kw_pos <= N_FN_MAX_BYTES {
                                return Some((name.to_string(), js[kw_pos..=end_brace].to_string()));
                            }
                        }
                    }
                }
            }
        }
        fn_cursor = kw_pos;
    }

    // Also handle `var X=[function(a){...}]` array-dispatch wrapper definitions
    let mut arr_cursor = anchor_pos;
    while arr_cursor > win_start {
        let search_slice = &js[win_start..arr_cursor];
        let Some(rel_arr) = search_slice.rfind("=[function(") else {
            break;
        };
        let arr_eq_pos = win_start + rel_arr;
        let name_end = arr_eq_pos;
        let mut name_start = name_end;
        while name_start > 0 && is_js_ident_char(bytes[name_start - 1]) {
            name_start -= 1;
        }
        let name = js[name_start..name_end].trim();
        let preceded_by_dot = name_start > 0 && bytes[name_start - 1] == b'.';
        if !name.is_empty() && !preceded_by_dot && !is_js_reserved_or_builtin(name) {
            if let Some(rel_brace) = js[arr_eq_pos..].find('{') {
                let brace_idx = arr_eq_pos + rel_brace;
                if let Some(end_brace) = find_matching_delimiter(js, brace_idx, b'{', b'}') {
                    if end_brace >= anchor_pos && end_brace - name_start <= N_FN_MAX_BYTES {
                        let inner_fn = &js[arr_eq_pos + 2..=end_brace];
                        return Some((
                            name.to_string(),
                            format!("var {name}={inner_fn};"),
                        ));
                    }
                }
            }
        }
        arr_cursor = arr_eq_pos;
    }
    None
}

fn find_table_index_positions(js: &str, var_name: &str, idx: usize) -> Vec<usize> {
    let needle = format!("{var_name}[{idx}]");
    let mut out = Vec::new();
    let mut from = 0usize;
    let bytes = js.as_bytes();
    while let Some(rel) = js[from..].find(&needle) {
        let pos = from + rel;
        let boundary_ok = pos == 0 || !is_js_ident_char(bytes[pos - 1]);
        if boundary_ok {
            out.push(pos);
            if out.len() >= 12 {
                break;
            }
        }
        from = pos + needle.len();
    }
    out
}

fn locate_n_fn_via_anchors(
    js: &str,
    table: Option<&ResolvedStringTable>,
) -> Option<(String, String)> {
    // Stage 0: Fast existing regex patterns
    let direct_name = if let Some(caps) = re_n_func_ref()
        .and_then(|re| re.captures(js))
        .or_else(|| re_n_func_ref_2026().and_then(|re| re.captures(js)))
        .or_else(|| re_n_array_dispatch().and_then(|re| re.captures(js)))
    {
        caps.get(1).and_then(|m| {
            let arr_or_fn = m.as_str();
            let idx_opt = caps.get(2).and_then(|im| im.as_str().parse::<usize>().ok());
            if let Some(idx) = idx_opt {
                resolve_array_entry_fn_name(js, arr_or_fn, idx)
            } else {
                Some(arr_or_fn.to_string())
            }
        })
    } else {
        re_n_enhanced_except()
            .and_then(|re| re.captures(js))
            .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
    };

    if let Some(ref fn_name) = direct_name {
        if let Some(fn_def) = extract_js_function_by_name(js, fn_name) {
            if fn_def.len() >= 400 {
                return Some((fn_name.clone(), fn_def));
            }
        }
    }

    // Anchor A: literal `"enhanced_except_"` OR global string table `G[idx_enhanced_except]`
    if let Some(ee_pos) = js.find("enhanced_except_") {
        if let Some(found) = extract_enclosing_js_function(js, ee_pos, N_FN_ANCHOR_MAX_BACK) {
            if found.1.len() >= 400 {
                return Some(found);
            }
        }
    }
    if let Some(tbl) = table {
        if let Some(ee_idx) = tbl.idx_enhanced_except {
            for pos in find_table_index_positions(js, &tbl.var_name, ee_idx) {
                if let Some(found) = extract_enclosing_js_function(js, pos, N_FN_ANCHOR_MAX_BACK) {
                    if found.1.len() >= 400 {
                        return Some(found);
                    }
                }
            }
        }
    }

    // Anchor B: callsite `a[G[idx_get]](G[idx_n])` -> `FN(b)` / `ARR[idx](b)` -> `a[G[idx_set]](...)`
    static RE_CALLSITE_CALL: OnceLock<Option<Regex>> = OnceLock::new();
    if let Some(re_call) = RE_CALLSITE_CALL
        .get_or_init(|| {
            Regex::new(r#"([a-zA-Z_$][a-zA-Z0-9_$]*)(?:\[(\d+)\])?\(\s*[a-zA-Z_$][a-zA-Z0-9_$]*\s*\)"#).ok()
        })
        .as_ref()
    {
        if let Some(tbl) = table {
            if let (Some(get_idx), Some(n_idx)) = (tbl.idx_get, tbl.idx_n) {
                let get_tok = format!("{}[{}]", tbl.var_name, get_idx);
                let n_tok = format!("{}[{}]", tbl.var_name, n_idx);
                let set_tok = tbl.idx_set.map(|si| format!("{}[{}]", tbl.var_name, si));
                let mut search_from = 0usize;
                while let Some(rel) = js[search_from..].find(&get_tok) {
                    let pos = search_from + rel;
                    let win_end = (pos + 400).min(js.len());
                    let window = &js[pos..win_end];
                    if let Some(n_rel) = window.find(&n_tok) {
                        if n_rel <= 40 {
                            let after_n = &window[n_rel + n_tok.len()..];
                            let has_set_nearby = set_tok
                                .as_deref()
                                .map(|st| after_n.contains(st))
                                .unwrap_or(true)
                                || after_n.contains(".set(");
                            if has_set_nearby {
                                for caps in re_call.captures_iter(after_n) {
                                    let Some(sym) = caps.get(1).map(|m| m.as_str()) else {
                                        continue;
                                    };
                                    if sym == tbl.var_name || is_js_reserved_or_builtin(sym) {
                                        continue;
                                    }
                                    let resolved = if let Some(idx) = caps
                                        .get(2)
                                        .and_then(|im| im.as_str().parse::<usize>().ok())
                                    {
                                        resolve_array_entry_fn_name(js, sym, idx)
                                    } else {
                                        Some(sym.to_string())
                                    };
                                    if let Some(cand_name) = resolved {
                                        if let Some(fn_def) = extract_js_function_by_name(js, &cand_name) {
                                            if fn_def.len() >= 400
                                                && (fn_def.contains("try{") || fn_def.contains("try {"))
                                                && fn_def.contains("catch(")
                                            {
                                                return Some((cand_name, fn_def));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    search_from = pos + get_tok.len();
                }
            }
        }
    }

    // Anchor B2: scan 1,500 chars immediately FOLLOWING `d.set("alr","yes")` (and the bodies of
    // helper functions called right after it, e.g. `BSa(...)` + nested helpers) for `"n"`
    // getter/setter or string-table lookup referencing the `n`-challenge transform function.
    if let Some(found) = locate_n_fn_after_alr_anchor(js, table) {
        return Some(found);
    }

    // Anchor B3: direct full-file scan for `.get("n")` / `.get('n')` -> transform call -> `.set("n",`
    // without requiring either a resolved global string table or the `alr` anchor.
    if let Some(found) = locate_n_fn_via_direct_get_set_n(js) {
        return Some(found);
    }

    // Anchor C: structural n-transform function (1 param, split into array, large closure array `c=[...]`, try/catch, join)
    let split_tok = table
        .and_then(|t| t.idx_split.map(|si| format!("{}[{}]", t.var_name, si)));
    static RE_ONE_ARG_FN: OnceLock<Option<Regex>> = OnceLock::new();
    if let Some(re_fn) = RE_ONE_ARG_FN
        .get_or_init(|| {
            Regex::new(r#"\b([a-zA-Z_$][a-zA-Z0-9_$]{1,8})=function\(([a-zA-Z_$][a-zA-Z0-9_$]{0,2})\)\{"#).ok()
        })
        .as_ref()
    {
        for caps in re_fn.captures_iter(js) {
            let Some(m) = caps.get(0) else {
                continue;
            };
            let Some(fn_name) = caps.get(1).map(|c| c.as_str()) else {
                continue;
            };
            if is_js_reserved_or_builtin(fn_name) {
                continue;
            }
            let brace_idx = m.end() - 1;
            let Some(end_brace) = find_matching_delimiter(js, brace_idx, b'{', b'}') else {
                continue;
            };
            let body_len = end_brace - brace_idx;
            if !(500..=N_FN_MAX_BYTES).contains(&body_len) {
                continue;
            }
            let body = &js[brace_idx..=end_brace];
            let has_split = body.contains(".split(\"\")")
                || body.contains(".split('')")
                || body.contains("String.prototype.split.call")
                || split_tok.as_deref().is_some_and(|st| body.contains(st));
            if !has_split {
                continue;
            }
            let has_try_catch = (body.contains("try{") || body.contains("try {"))
                && body.contains("catch(");
            if !has_try_catch {
                continue;
            }
            let has_join = body.contains(".join(")
                || table.is_some_and(|t| body.contains(&format!("{}[", t.var_name)));
            if !has_join {
                continue;
            }
            // Must contain a substantial closure/mutator array literal `=[...]`
            let has_big_array = body.find("=[").is_some_and(|rel| {
                let b_idx = rel + 1;
                find_matching_delimiter(body, b_idx, b'[', b']')
                    .is_some_and(|end_b| end_b - b_idx >= 400)
            });
            if !has_big_array {
                continue;
            }
            let def_start = if m.start() >= 4 && &js.as_bytes()[m.start() - 4..m.start()] == b"var " {
                m.start() - 4
            } else {
                m.start()
            };
            let raw_def = &js[def_start..=end_brace];
            let normalized = if raw_def.starts_with("var ") {
                format!("{raw_def};")
            } else {
                format!("var {raw_def};")
            };
            return Some((fn_name.to_string(), normalized));
        }
    }

    None
}

fn discover_app_cache_dir() -> Option<PathBuf> {
    discover_player_js_cache_dir().parent().map(Path::to_path_buf)
}

fn oneforall_ejs_n_override_path(player_hash: &str) -> Option<PathBuf> {
    let clean_hash = sanitize_player_hash(player_hash)?;
    Some(discover_app_cache_dir()?.join(format!("oneforall_ejs_n_{clean_hash}.js")))
}

const MAX_EJS_BUNDLE_BYTES: u64 = 16 * 1024 * 1024;

fn player_sha256_prefix16(js_source: &str) -> Option<String> {
    if js_source.len() < 1024 {
        return None;
    }
    let digest = Sha256::digest(js_source.as_bytes());
    let encoded = hex::encode(digest);
    encoded.get(..16).map(|s| s.to_ascii_lowercase())
}

fn push_unique_path(paths: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !paths.iter().any(|p| p == &candidate) {
        paths.push(candidate);
    }
}

fn sanitize_bundle_filename(raw_name: &str) -> Option<String> {
    let trimmed = raw_name.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || !trimmed.ends_with(".json")
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn lookup_ejs_bundle_index_json_name(dir: &Path, clean_key: &str) -> Option<String> {
    let idx_path = dir.join("ejs_bundle_index.json");
    let raw = std::fs::read_to_string(&idx_path).ok()?;
    let parsed = serde_json::from_str::<Value>(&raw).ok()?;
    let name = parsed
        .get("by_key")
        .and_then(|m| m.get(clean_key))
        .and_then(|e| e.get("json"))
        .and_then(|v| v.as_str())?;
    sanitize_bundle_filename(name)
}

fn oneforall_ejs_bundle_candidates(key: &str) -> Vec<PathBuf> {
    let Some(clean_key) = sanitize_player_hash(key) else {
        return Vec::new();
    };
    let mut paths = Vec::with_capacity(6);
    if let Some(app_cache) = discover_app_cache_dir() {
        let shared_ejs_dir = app_cache.join("ytdlp_ejs_bundles");
        let ytdlp_cache = app_cache.join("ytdlp_cache");
        let file_name = format!("oneforall_ejs_bundle_{clean_key}.json");
        for dir in [&shared_ejs_dir, &app_cache, &ytdlp_cache] {
            if let Some(indexed_name) = lookup_ejs_bundle_index_json_name(dir, &clean_key) {
                push_unique_path(&mut paths, dir.join(indexed_name));
            }
            push_unique_path(&mut paths, dir.join(&file_name));
        }
    }
    paths
}

fn has_oneforall_ejs_n_override(player_hash: &str) -> bool {
    oneforall_ejs_n_override_path(player_hash).is_some_and(|p| p.exists())
}

fn has_oneforall_ejs_bundle(player_hash: &str) -> bool {
    if oneforall_ejs_bundle_candidates(player_hash)
        .into_iter()
        .any(|p| p.is_file())
    {
        return true;
    }
    false
}

fn has_oneforall_ejs_bundle_for_player(player_js: &CachedPlayerJs) -> bool {
    if has_oneforall_ejs_bundle(&player_js.hash) {
        return true;
    }
    if let Some(sha_key) = player_sha256_prefix16(&player_js.js_source) {
        if has_oneforall_ejs_bundle(&sha_key) {
            return true;
        }
    }
    false
}

#[derive(Clone)]
struct EjsPreprocessedBundle {
    source_key: String,
    preprocessed_player: String,
    solver_preamble: String,
    solver_call_template: String,
}

type EjsBundleMemCache = HashMap<String, (Option<SystemTime>, u64, EjsPreprocessedBundle)>;

fn ejs_bundle_mem_cache() -> &'static RwLock<EjsBundleMemCache> {
    static CACHE: OnceLock<RwLock<EjsBundleMemCache>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn ejs_bundle_warned_keys() -> &'static RwLock<HashSet<String>> {
    static WARNED: OnceLock<RwLock<HashSet<String>>> = OnceLock::new();
    WARNED.get_or_init(|| RwLock::new(HashSet::new()))
}

fn load_oneforall_ejs_bundle_by_key(raw_key: &str) -> Option<EjsPreprocessedBundle> {
    let key_lower = sanitize_player_hash(raw_key)?;
    for path in oneforall_ejs_bundle_candidates(&key_lower) {
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_EJS_BUNDLE_BYTES {
            continue;
        }
        let mtime = meta.modified().ok();
        let file_len = meta.len();
        {
            let mem = ejs_bundle_mem_cache().read();
            if let Some((cached_mtime, cached_len, bundle)) = mem.get(&key_lower) {
                if *cached_mtime == mtime && *cached_len == file_len && mtime.is_some() {
                    n_unsolved_preflight_fail_cache().write().remove(&key_lower);
                    return Some(bundle.clone());
                }
            }
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            if ejs_bundle_warned_keys().write().insert(format!("parse:{key_lower}")) {
                warn!("Ignoring malformed EJS bundle JSON for key={key_lower} at {:?}", path);
            }
            continue;
        };
        let Some(pre) = parsed
            .get("preprocessed_player")
            .and_then(|v| v.as_str())
            .filter(|s| s.len() >= 64)
        else {
            continue;
        };
        let solver_preamble = parsed
            .get("solver_preamble")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let solver_call_template = parsed
            .get("solver_call_template")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if solver_preamble.trim().is_empty() && solver_call_template.trim().is_empty() {
            if ejs_bundle_warned_keys().write().insert(format!("harness:{key_lower}")) {
                warn!(
                    "Skipping EJS bundle key={key_lower} at {:?}: missing solver_preamble/solver_call_template",
                    path
                );
            }
            continue;
        }
        let bundle = EjsPreprocessedBundle {
            source_key: key_lower.clone(),
            preprocessed_player: pre.to_string(),
            solver_preamble,
            solver_call_template,
        };
        {
            let mut mem = ejs_bundle_mem_cache().write();
            if mem.len() >= 8 && !mem.contains_key(&key_lower) {
                if let Some(evict) = mem.keys().next().cloned() {
                    mem.remove(&evict);
                }
            }
            mem.insert(key_lower.clone(), (mtime, file_len, bundle.clone()));
        }
        // A valid EJS bundle supersedes any prior `n_unsolved+403` fail-fast mark for this hash.
        n_unsolved_preflight_fail_cache().write().remove(&key_lower);
        return Some(bundle);
    }
    None
}

fn load_oneforall_ejs_bundle_for_player(player_js: &CachedPlayerJs) -> Option<EjsPreprocessedBundle> {
    if let Some(bundle) = load_oneforall_ejs_bundle_by_key(&player_js.hash) {
        return Some(bundle);
    }
    if let Some(sha_key) = player_sha256_prefix16(&player_js.js_source) {
        if let Some(bundle) = load_oneforall_ejs_bundle_by_key(&sha_key) {
            if let Some(hash_lower) = sanitize_player_hash(&player_js.hash) {
                n_unsolved_preflight_fail_cache().write().remove(&hash_lower);
            }
            return Some(bundle);
        }
    }
    None
}

fn extract_ejs_result_json(stdout_str: &str) -> Option<Value> {
    let mut fallback: Option<Value> = None;
    for (idx, ch) in stdout_str.char_indices() {
        if ch != '{' {
            continue;
        }
        let mut iter = serde_json::Deserializer::from_str(&stdout_str[idx..]).into_iter::<Value>();
        if let Some(Ok(val)) = iter.next() {
            if val.is_object() {
                if val.get("responses").and_then(|v| v.as_array()).is_some() {
                    return Some(val);
                }
                fallback = Some(val);
            }
        }
    }
    fallback
}

async fn solve_with_ejs_bundle_qjs(
    qjs_path: &Path,
    player_hash: &str,
    bundle: &EjsPreprocessedBundle,
    sig_inputs: &[String],
    n_inputs: &[String],
) -> Result<(HashMap<String, String>, HashMap<String, String>), String> {
    let mut requests: Vec<Value> = Vec::with_capacity(2);
    let mut req_kinds: Vec<&'static str> = Vec::with_capacity(2);
    if !n_inputs.is_empty() {
        requests.push(json!({ "type": "n", "challenges": n_inputs }));
        req_kinds.push("n");
    }
    if !sig_inputs.is_empty() {
        requests.push(json!({ "type": "sig", "challenges": sig_inputs }));
        req_kinds.push("sig");
    }
    if requests.is_empty() {
        return Ok((HashMap::new(), HashMap::new()));
    }

    let req_json = json!({
        "type": "preprocessed",
        "preprocessed_player": bundle.preprocessed_player,
        "requests": requests,
    });
    let req_str =
        serde_json::to_string(&req_json).map_err(|e| format!("ejs_bundle_encode:{e}"))?;
    let script_payload = format!(
        "{}{}{}",
        bundle.solver_preamble, req_str, bundle.solver_call_template
    );

    let cache_dir = discover_player_js_cache_dir();
    let _ = std::fs::create_dir_all(&cache_dir);
    let script_path = cache_dir.join(format!(
        "ejs_solve_{}_{}.js",
        std::process::id(),
        next_script_seq()
    ));
    std::fs::write(&script_path, script_payload.as_bytes())
        .map_err(|e| format!("ejs_write_script:{e}"))?;
    let _tmp_guard = TempScriptGuard {
        path: script_path.clone(),
    };

    let started = Instant::now();
    // Execute via temp script file (matching the proven QuickJS path) to avoid 64 KB stdin pipe
    // deadlocks on large preprocessed bundles, REPL quirks, and SELinux cwd/HOME denials.
    let output = tokio::time::timeout(
        QJS_EXEC_TIMEOUT,
        Command::new(qjs_path)
            .arg(&script_path)
            .current_dir(&cache_dir)
            .env("HOME", &cache_dir)
            .env("TMPDIR", &cache_dir)
            .env("XDG_CACHE_HOME", &cache_dir)
            .env("PATH", "/system/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| format!("ejs_qjs_timeout_{}ms", QJS_EXEC_TIMEOUT.as_millis()))?
    .map_err(|e| format!("ejs_qjs_spawn_err:{e}"))?;

    if !output.status.success() {
        let stderr_owned = String::from_utf8_lossy(&output.stderr);
        let snippet: String = stderr_owned.trim().chars().take(200).collect();
        return Err(format!(
            "ejs_qjs_exit={:?},stderr={snippet}",
            output.status.code()
        ));
    }

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let Some(parsed) = extract_ejs_result_json(&stdout_str) else {
        let snippet: String = stdout_str.trim().chars().take(160).collect();
        return Err(format!("ejs_qjs_no_json_stdout:{snippet}"));
    };

    let mut sigs_out = HashMap::new();
    let mut ns_out = HashMap::new();
    if let Some(responses) = parsed.get("responses").and_then(|v| v.as_array()) {
        for (idx, resp) in responses.iter().enumerate() {
            let kind = req_kinds.get(idx).copied().unwrap_or("");
            if resp.get("type").and_then(|v| v.as_str()) == Some("error") {
                let err_msg = resp
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                warn!(
                    "libqjs.so ejs-bundle returned {kind} error (player={}, key={}): {err_msg}",
                    player_hash, bundle.source_key
                );
                continue;
            }
            let Some(data_obj) = resp.get("data").and_then(|v| v.as_object()) else {
                continue;
            };
            if kind == "n" {
                for (k, v) in data_obj {
                    if let Some(s) = v
                        .as_str()
                        .filter(|s| {
                            !s.is_empty()
                                && *s != k.as_str()
                                && !s.starts_with("enhanced_except_")
                        })
                    {
                        ns_out.insert(k.clone(), s.to_string());
                    }
                }
            } else if kind == "sig" {
                for (k, v) in data_obj {
                    if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
                        sigs_out.insert(k.clone(), s.to_string());
                    }
                }
            }
        }
    }

    info!(
        "libqjs.so solved ejs-bundle batch (sigs={}/{}, ns={}/{}) in {}ms (player={}, key={})",
        sigs_out.len(),
        sig_inputs.len(),
        ns_out.len(),
        n_inputs.len(),
        started.elapsed().as_millis(),
        player_hash,
        bundle.source_key
    );

    Ok((sigs_out, ns_out))
}

fn sanitize_player_hash(player_hash: &str) -> Option<String> {
    let clean_hash = player_hash.trim();
    if clean_hash.len() < 6
        || !clean_hash
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'_' || b == b'-')
    {
        return None;
    }
    Some(clean_hash.to_ascii_lowercase())
}

const N_UNSOLVED_PREFLIGHT_FAIL_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_EJS_CACHE_SCAN_DEPTH: usize = 3;
const MAX_EJS_CACHE_FILES_PER_ROOT: usize = 256;
const EJS_JS_MAX_BYTES: usize = 4 * 1024 * 1024;

fn n_unsolved_preflight_fail_cache() -> &'static RwLock<HashMap<String, Instant>> {
    static CACHE: OnceLock<RwLock<HashMap<String, Instant>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn n_miss_logged_hashes() -> &'static RwLock<HashSet<String>> {
    static LOGGED: OnceLock<RwLock<HashSet<String>>> = OnceLock::new();
    LOGGED.get_or_init(|| RwLock::new(HashSet::new()))
}

fn is_player_n_unsolved_fail_fast(player_hash: &str) -> bool {
    let Some(hash_lower) = sanitize_player_hash(player_hash) else {
        return false;
    };
    if has_oneforall_ejs_bundle(&hash_lower) || has_oneforall_ejs_n_override(&hash_lower) {
        n_unsolved_preflight_fail_cache().write().remove(&hash_lower);
        return false;
    }
    let cache = n_unsolved_preflight_fail_cache().read();
    if let Some(failed_at) = cache.get(&hash_lower) {
        if failed_at.elapsed() < N_UNSOLVED_PREFLIGHT_FAIL_TTL {
            return true;
        }
    }
    false
}

fn record_player_n_unsolved_403(player_hash: &str) {
    let Some(hash_lower) = sanitize_player_hash(player_hash) else {
        return;
    };
    let mut cache = n_unsolved_preflight_fail_cache().write();
    if cache.len() >= 32 {
        cache.retain(|_, ts| ts.elapsed() < N_UNSOLVED_PREFLIGHT_FAIL_TTL);
    }
    cache.insert(hash_lower, Instant::now());
}

fn utf8_prefix_slice(s: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn looks_like_extracted_n_fn(fn_def: &str) -> bool {
    if !(400..=N_FN_MAX_BYTES).contains(&fn_def.len()) {
        return false;
    }
    if fn_def.contains("enhanced_except_") {
        return true;
    }
    let has_try = fn_def.contains("try{") || fn_def.contains("try {");
    let has_catch = fn_def.contains("catch(") || fn_def.contains("catch (");
    has_try && has_catch && fn_def.contains('[')
}

fn locate_n_fn_via_direct_get_set_n(js: &str) -> Option<(String, String)> {
    static RE_GET_SET_CALL: OnceLock<Option<Regex>> = OnceLock::new();
    let re_call = RE_GET_SET_CALL
        .get_or_init(|| {
            Regex::new(r"\b([A-Za-z_$][A-Za-z0-9_$]{1,24})(?:\[\s*(\d+)\s*\])?\s*\(").ok()
        })
        .as_ref()?;
    for needle in [".get(\"n\")", ".get('n')"] {
        let mut from = 0usize;
        while let Some(rel) = js[from..].find(needle) {
            let pos = from + rel;
            let mut win_end = (pos + 420).min(js.len());
            while win_end > pos && !js.is_char_boundary(win_end) {
                win_end -= 1;
            }
            let window = &js[pos + needle.len()..win_end];
            if window.contains(".set(\"n\",")
                || window.contains(".set('n',")
                || window.contains(".set(\"n\" ,")
            {
                let mut candidates: Vec<String> = Vec::with_capacity(8);
                for caps in re_call.captures_iter(window) {
                    let Some(name) = caps.get(1).map(|m| m.as_str()) else {
                        continue;
                    };
                    if is_js_reserved_or_builtin(name) || name == "get" || name == "set" {
                        continue;
                    }
                    let idx_opt = caps.get(2).and_then(|m| m.as_str().parse::<usize>().ok());
                    if let Some(idx) = idx_opt {
                        if let Some(r) = resolve_array_entry_fn_name(js, name, idx) {
                            if !is_js_reserved_or_builtin(&r) && !candidates.contains(&r) {
                                candidates.push(r);
                            }
                        }
                    } else if let Some(r) = resolve_array_entry_fn_name(js, name, 0) {
                        if !is_js_reserved_or_builtin(&r) && !candidates.contains(&r) {
                            candidates.push(r);
                        }
                    }
                    if !candidates.iter().any(|c| c == name) {
                        candidates.push(name.to_string());
                    }
                }
                for cand in candidates {
                    if let Some(fn_def) = extract_js_function_by_name(js, &cand) {
                        if looks_like_extracted_n_fn(&fn_def) {
                            return Some((cand, fn_def));
                        }
                    }
                }
            }
            from = pos + needle.len();
        }
    }
    None
}

fn locate_n_fn_after_alr_anchor(js: &str, table: Option<&ResolvedStringTable>) -> Option<(String, String)> {
    let alr_pos = find_alr_anchor_pos(js)?;
    let mut start = alr_pos;
    while start > 0 && !js.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (alr_pos + 1800).min(js.len());
    while end > alr_pos && !js.is_char_boundary(end) {
        end -= 1;
    }
    let post_alr = &js[start..end];

    let mut search_regions: Vec<String> = Vec::with_capacity(18);
    search_regions.push(post_alr.to_string());

    // Extract bodies of helper calls appearing immediately after `d.set("alr","yes")` (e.g.
    // `a.B&&BSa(d,a.B)` or `g.BSa(d,a.B)`) plus two levels of nested helper calls for late-2026
    // player layouts (`e03ac44d`+).
    static RE_HELPER_CALL: OnceLock<Option<Regex>> = OnceLock::new();
    let re_helper_opt = RE_HELPER_CALL
        .get_or_init(|| Regex::new(r"(?:[A-Za-z_$][A-Za-z0-9_$]*\.)?\b([A-Za-z_$][A-Za-z0-9_$]{1,24})\s*\(").ok())
        .as_ref();
    static RE_COND_HELPER_CALL: OnceLock<Option<Regex>> = OnceLock::new();
    let re_cond_helper_opt = RE_COND_HELPER_CALL
        .get_or_init(|| Regex::new(r"&&\s*(?:[A-Za-z_$][A-Za-z0-9_$]*\.)?([A-Za-z_$][A-Za-z0-9_$]{1,24})\s*\(").ok())
        .as_ref();
    let mut seen_helpers: HashSet<String> = HashSet::new();
    let mut first_level_bodies: Vec<String> = Vec::with_capacity(8);
    let post_alr_head = utf8_prefix_slice(post_alr, 800);
    if let Some(re_cond) = re_cond_helper_opt {
        for caps in re_cond.captures_iter(post_alr_head) {
            let Some(name) = caps.get(1).map(|m| m.as_str()) else {
                continue;
            };
            if is_js_reserved_or_builtin(name) || !seen_helpers.insert(name.to_string()) {
                continue;
            }
            if let Some(helper_body) = extract_js_helper_body_by_name(js, name) {
                first_level_bodies.push(helper_body.clone());
                search_regions.push(helper_body);
                if search_regions.len() >= 8 {
                    break;
                }
            }
        }
    }
    if let Some(re_helper) = re_helper_opt {
        if search_regions.len() < 8 {
            for caps in re_helper.captures_iter(post_alr_head) {
                let Some(name) = caps.get(1).map(|m| m.as_str()) else {
                    continue;
                };
                if is_js_reserved_or_builtin(name) || !seen_helpers.insert(name.to_string()) {
                    continue;
                }
                if let Some(helper_body) = extract_js_helper_body_by_name(js, name) {
                    first_level_bodies.push(helper_body.clone());
                    search_regions.push(helper_body);
                    if search_regions.len() >= 8 {
                        break;
                    }
                }
            }
        }
        // Two-level nested helper scan inside `BSa(...)`-style wrappers (late-2026 `alr` layout)
        let mut second_level_bodies: Vec<String> = Vec::with_capacity(8);
        for body in &first_level_bodies {
            if search_regions.len() >= 14 {
                break;
            }
            let scan_slice = utf8_prefix_slice(body, 12_000);
            for caps in re_helper.captures_iter(scan_slice) {
                let Some(name) = caps.get(1).map(|m| m.as_str()) else {
                    continue;
                };
                if is_js_reserved_or_builtin(name) || !seen_helpers.insert(name.to_string()) {
                    continue;
                }
                if let Some(nested_body) = extract_js_helper_body_by_name(js, name) {
                    second_level_bodies.push(nested_body.clone());
                    search_regions.push(nested_body);
                    if search_regions.len() >= 14 {
                        break;
                    }
                }
            }
        }
        for body in &second_level_bodies {
            if search_regions.len() >= 18 {
                break;
            }
            let scan_slice = utf8_prefix_slice(body, 4_000);
            for caps in re_helper.captures_iter(scan_slice) {
                let Some(name) = caps.get(1).map(|m| m.as_str()) else {
                    continue;
                };
                if is_js_reserved_or_builtin(name) || !seen_helpers.insert(name.to_string()) {
                    continue;
                }
                if let Some(deep_body) = extract_js_helper_body_by_name(js, name) {
                    search_regions.push(deep_body);
                    if search_regions.len() >= 18 {
                        break;
                    }
                }
            }
        }
    }

    static RE_POST_ALR_N_CALL: OnceLock<Option<Regex>> = OnceLock::new();
    let re_n_call = RE_POST_ALR_N_CALL
        .get_or_init(|| {
            Regex::new(
                r#"(?:\.get\(\s*(?:"n"|'n')\s*\)|\.set\(\s*(?:"n"|'n')\s*,)[\s\S]{0,400}?\b([A-Za-z_$][A-Za-z0-9_$]{1,24})(?:\[\s*(\d+)\s*\])?\s*\("#,
            )
            .ok()
        })
        .as_ref();
    static RE_POST_ALR_GENERIC_CALL: OnceLock<Option<Regex>> = OnceLock::new();
    let re_generic_call = RE_POST_ALR_GENERIC_CALL
        .get_or_init(|| {
            Regex::new(r"\b([A-Za-z_$][A-Za-z0-9_$]{1,24})(?:\[\s*(\d+)\s*\])?\s*\(").ok()
        })
        .as_ref();

    let n_tok = table
        .and_then(|t| t.idx_n.map(|ni| format!("{}[{}]", t.var_name, ni)));
    let get_tok = table
        .and_then(|t| t.idx_get.map(|gi| format!("{}[{}]", t.var_name, gi)));
    let set_tok = table
        .and_then(|t| t.idx_set.map(|si| format!("{}[{}]", t.var_name, si)));

    let mut candidates: Vec<String> = Vec::with_capacity(16);
    let push_candidate = |name: &str, idx_opt: Option<usize>, out: &mut Vec<String>| {
        if is_js_reserved_or_builtin(name) || name == "get" || name == "set" {
            return;
        }
        if table.is_some_and(|t| t.var_name == name) {
            return;
        }
        let resolved = if let Some(idx) = idx_opt {
            resolve_array_entry_fn_name(js, name, idx)
        } else {
            resolve_array_entry_fn_name(js, name, 0)
        };
        if let Some(r) = resolved {
            if !is_js_reserved_or_builtin(&r) && !out.contains(&r) {
                out.push(r);
            }
        }
        if !out.iter().any(|c| c == name) {
            out.push(name.to_string());
        }
    };

    for region in &search_regions {
        if let Some(re) = re_n_call {
            for caps in re.captures_iter(region) {
                if let Some(name) = caps.get(1).map(|m| m.as_str()) {
                    let idx_opt = caps.get(2).and_then(|m| m.as_str().parse::<usize>().ok());
                    push_candidate(name, idx_opt, &mut candidates);
                }
            }
        }
        if let Some(ref nt) = n_tok {
            let mut from = 0usize;
            while let Some(rel) = region[from..].find(nt.as_str()) {
                let pos = from + rel;
                let mut win_end = (pos + 320).min(region.len());
                while win_end > pos && !region.is_char_boundary(win_end) {
                    win_end -= 1;
                }
                let mut back_start = pos.saturating_sub(64);
                while back_start < pos && !region.is_char_boundary(back_start) {
                    back_start += 1;
                }
                let slice = &region[pos..win_end];
                let back_slice = &region[back_start..win_end];
                let has_getter_setter = get_tok
                    .as_deref()
                    .is_some_and(|gt| back_slice.contains(gt))
                    || set_tok
                        .as_deref()
                        .is_some_and(|st| slice.contains(st))
                    || slice.contains(".set(")
                    || back_slice.contains(".get(");
                if has_getter_setter {
                    if let Some(re) = re_generic_call {
                        for caps in re.captures_iter(slice) {
                            if let Some(name) = caps.get(1).map(|m| m.as_str()) {
                                let idx_opt =
                                    caps.get(2).and_then(|m| m.as_str().parse::<usize>().ok());
                                push_candidate(name, idx_opt, &mut candidates);
                            }
                        }
                    }
                }
                from = pos + nt.len();
            }
        }
    }

    for cand in candidates {
        let Some(fn_def) = extract_js_function_by_name(js, &cand)
            .or_else(|| extract_js_helper_body_by_name(js, &cand))
        else {
            continue;
        };
        if looks_like_extracted_n_fn(&fn_def) {
            return Some((cand, fn_def));
        }
    }
    // Check collected nested helper bodies directly for `enhanced_except_` / string-table n-fn markers.
    let ee_tok = table
        .and_then(|t| t.idx_enhanced_except.map(|ei| format!("{}[{}]", t.var_name, ei)));
    for region in search_regions.iter().skip(1) {
        if (region.contains("enhanced_except_")
            || ee_tok.as_deref().is_some_and(|tok| region.contains(tok)))
            && looks_like_extracted_n_fn(region)
        {
            let head = region
                .strip_prefix("function ")
                .or_else(|| region.strip_prefix("var "))
                .or_else(|| region.strip_prefix("let "))
                .or_else(|| region.strip_prefix("const "))
                .unwrap_or(region)
                .trim_start();
            let before_body = head
                .split_once('(')
                .map(|(lhs, _)| lhs)
                .unwrap_or(head);
            let before_eq = before_body
                .split_once('=')
                .map(|(lhs, _)| lhs.trim())
                .unwrap_or(before_body.trim());
            if let Some(name) = before_eq
                .rsplit('.')
                .next()
                .map(str::trim)
                .filter(|s| {
                    !s.is_empty()
                        && s.bytes().all(is_js_ident_char)
                        && !is_js_reserved_or_builtin(s)
                })
            {
                return Some((name.to_string(), region.clone()));
            }
        }
    }
    None
}

fn find_alr_anchor_pos(js: &str) -> Option<usize> {
    js.find("d.set(\"alr\",\"yes\")")
        .or_else(|| js.find(".set(\"alr\",\"yes\")"))
        .or_else(|| js.find("\"alr\",\"yes\""))
        .or_else(|| js.find("'alr','yes'"))
}

fn discover_ytdlp_nsig_cache_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(8);
    if let Some(app_cache) = discover_app_cache_dir() {
        let base = app_cache.join("ytdlp_cache");
        dirs.push(base.join("youtube-ejs"));
        dirs.push(base.join("youtube-nsig"));
        dirs.push(base.join("youtube-sigfuncs"));
        dirs.push(base.join("ejs"));
        dirs.push(base.clone());
    }
    dirs
}

fn collect_matching_cache_files(
    root: &Path,
    hash_lower: &str,
    out: &mut Vec<PathBuf>,
    depth: usize,
    visited: &mut usize,
) {
    if depth > MAX_EJS_CACHE_SCAN_DEPTH || *visited >= MAX_EJS_CACHE_FILES_PER_ROOT {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if *visited >= MAX_EJS_CACHE_FILES_PER_ROOT {
            break;
        }
        *visited += 1;
        let path = entry.path();
        if path.is_dir() {
            collect_matching_cache_files(&path, hash_lower, out, depth + 1, visited);
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let name_lower = name.to_ascii_lowercase();
        if (name_lower.ends_with(".json") || name_lower.ends_with(".js"))
            && name_lower.contains(hash_lower)
            && !name_lower.ends_with(".sig.v2.solver.js")
            && !name_lower.ends_with(".n.v2.solver.js")
            && !name_lower.ends_with(".tbl.v2.solver.js")
            && !out.contains(&path)
        {
            out.push(path);
        }
    }
}

fn wrap_ejs_preprocessed_n_js(raw_js: &str) -> Option<String> {
    let trimmed = raw_js.trim();
    if trimmed.is_empty() || trimmed.len() > EJS_JS_MAX_BYTES {
        return None;
    }
    if trimmed.contains("__ofa_n") {
        return Some(format!("{trimmed}\n"));
    }
    // Support `yt-dlp-ejs` preprocessed scripts (`exportedRawValues` / `n` / `module.exports`)
    if trimmed.contains("exportedRawValues")
        || trimmed.contains("module.exports")
        || trimmed.contains("exports.n")
        || trimmed.contains("function n(")
        || trimmed.contains("var n=")
        || trimmed.contains("const n=")
        || trimmed.contains("let n=")
    {
        return Some(format!(
            "var __ofa_ejs_ret = (function(){{\n{trimmed}\nif(typeof exportedRawValues!=='undefined'&&exportedRawValues){{globalThis.exportedRawValues=exportedRawValues;}}\nif(typeof n==='function'){{return n;}}\nif(typeof exportedRawValues!=='undefined'&&exportedRawValues&&typeof exportedRawValues.n==='function'){{return exportedRawValues.n;}}\nif(typeof module!=='undefined'&&module.exports&&typeof module.exports.n==='function'){{return module.exports.n;}}\nif(typeof exports!=='undefined'&&exports&&typeof exports.n==='function'){{return exports.n;}}\nreturn null;\n}})();\nif(typeof __ofa_n!=='function'&&typeof __ofa_ejs_ret==='function'){{var __ofa_n=__ofa_ejs_ret;}}\n"
        ));
    }
    None
}

fn parse_ytdlp_nsig_json(raw: &str) -> Option<(Vec<String>, String)> {
    let json = serde_json::from_str::<Value>(raw).ok()?;
    let data = json.get("data").unwrap_or(&json);
    if let Some(arr) = data.as_array() {
        if arr.len() == 2 {
            let args = arr[0]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::trim))
                        .filter(|s| {
                            !s.is_empty()
                                && s.bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
                        })
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let code = arr[1].as_str().map(str::trim).unwrap_or("").to_string();
            if !args.is_empty() && !code.is_empty() {
                return Some((args, code));
            }
        }
    } else if let Some(obj) = data.as_object() {
        let args = obj
            .get("args")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::trim))
                    .filter(|s| {
                        !s.is_empty()
                            && s.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
                    })
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let code = obj
            .get("code")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if !args.is_empty() && !code.is_empty() {
            return Some((args, code));
        }
    }
    None
}

fn parse_ytdlp_ejs_json_script(raw: &str) -> Option<String> {
    let json = serde_json::from_str::<Value>(raw).ok()?;
    let data = json.get("data").unwrap_or(&json);
    for key in ["code", "script", "preprocessed", "n", "solver"] {
        if let Some(s) = data.get(key).and_then(|v| v.as_str()) {
            if let Some(wrapped) = wrap_ejs_preprocessed_n_js(s) {
                return Some(wrapped);
            }
        }
    }
    if let Some(s) = data.as_str() {
        if let Some(wrapped) = wrap_ejs_preprocessed_n_js(s) {
            return Some(wrapped);
        }
    }
    None
}

fn load_ytdlp_nsig_cache_fn(player_hash: &str) -> Option<String> {
    let hash_lower = sanitize_player_hash(player_hash)?;

    // Fast path: direct `<cache_dir>/oneforall_ejs_n_<player_hash>.js` override
    if let Some(override_path) = oneforall_ejs_n_override_path(&hash_lower) {
        if override_path.exists() {
            if let Ok(raw) = std::fs::read_to_string(&override_path) {
                if let Some(wrapped) = wrap_ejs_preprocessed_n_js(&raw) {
                    info!(
                        "Loaded oneforall_ejs_n override for player={} from {:?}",
                        hash_lower, override_path
                    );
                    return Some(wrapped);
                }
            }
        }
    }

    // Recursively scan `<cache_dir>/ytdlp_cache/` (youtube-ejs, youtube-nsig, youtube-sigfuncs, ejs)
    let mut matched_files: Vec<PathBuf> = Vec::new();
    for dir in discover_ytdlp_nsig_cache_dirs() {
        let mut visited = 0usize;
        collect_matching_cache_files(&dir, &hash_lower, &mut matched_files, 0, &mut visited);
    }
    for path in matched_files {
        let Some(name_lower) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_ascii_lowercase())
        else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.len() == 0 || meta.len() > EJS_JS_MAX_BYTES as u64 {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        if name_lower.ends_with(".js") {
            if let Some(wrapped) = wrap_ejs_preprocessed_n_js(&raw) {
                info!(
                    "Loaded yt-dlp ejs JS n-solver for player={} from {:?}",
                    hash_lower, path
                );
                return Some(wrapped);
            }
            continue;
        }
        if let Some((args, code)) = parse_ytdlp_nsig_json(&raw) {
            if code.len() <= N_FN_MAX_BYTES {
                let joined_args = args.join(",");
                info!(
                    "Loaded yt-dlp youtube-nsig cached n-function for player={} from {:?} (args={})",
                    hash_lower, path, joined_args
                );
                return Some(format!("var __ofa_n = function({joined_args}){{{code}}};\n"));
            }
        }
        if let Some(wrapped) = parse_ytdlp_ejs_json_script(&raw) {
            info!(
                "Loaded yt-dlp ejs JSON n-solver for player={} from {:?}",
                hash_lower, path
            );
            return Some(wrapped);
        }
    }
    None
}

fn find_sig_callsite_pos(js: &str) -> Option<usize> {
    if let Some(pos) = js.find("\"alr\",\"yes\"").or_else(|| js.find("'alr','yes'")) {
        return Some(pos);
    }
    if let Some(m) = re_sig_func_name().and_then(|re| re.find(js)) {
        return Some(m.start());
    }
    if let Some(m) = re_sig_global_array_call().and_then(|re| re.find(js)) {
        return Some(m.start());
    }
    None
}

fn locate_n_fn_near_sig_callsite(js: &str) -> Option<(String, String)> {
    let sig_pos = find_sig_callsite_pos(js)?;
    let mut win_start = sig_pos.saturating_sub(2500);
    while win_start < sig_pos && !js.is_char_boundary(win_start) {
        win_start += 1;
    }
    let mut win_end = (sig_pos + 2500).min(js.len());
    while win_end > sig_pos && !js.is_char_boundary(win_end) {
        win_end -= 1;
    }
    let window = &js[win_start..win_end];

    let mut candidate_names: Vec<String> = Vec::with_capacity(8);

    // Pattern 1: single-element array indirection near `sig` callsite: `var X=[fn];...X[0](...)`
    if let Ok(re_arr_call) = Regex::new(
        r"(?:\.get\([^)]*\)|\[[A-Za-z0-9_$]+\(\d+\)\])\s*[,;\)].{0,220}?\b([A-Za-z_$][A-Za-z0-9_$]{0,20})\[\s*0\s*\]\(",
    ) {
        for caps in re_arr_call.captures_iter(window) {
            if let Some(arr_name) = caps.get(1).map(|m| m.as_str()) {
                if let Some(resolved) = resolve_array_entry_fn_name(js, arr_name, 0) {
                    if !is_js_reserved_or_builtin(&resolved)
                        && !candidate_names.contains(&resolved)
                    {
                        candidate_names.push(resolved);
                    }
                }
            }
        }
    }

    // Pattern 2: `.set("n", fn(...))` or `.set(key, fn(...))` near `.get("n")` / `[...]`
    if let Ok(re_n_set) = Regex::new(
        r#"(?:\.set\(|\[[A-Za-z0-9_$]+\(\d+\)\]\()\s*(?:"n"|'n'|[A-Za-z_$][A-Za-z0-9_$]{0,16}(?:\[\d+\])?)\s*,\s*([A-Za-z_$][A-Za-z0-9_$]{1,24})(?:\[\s*0\s*\])?\("#,
    ) {
        for caps in re_n_set.captures_iter(window) {
            if let Some(name) = caps.get(1).map(|m| m.as_str()) {
                if let Some(resolved) = resolve_array_entry_fn_name(js, name, 0) {
                    if !is_js_reserved_or_builtin(&resolved)
                        && !candidate_names.contains(&resolved)
                    {
                        candidate_names.push(resolved);
                    }
                }
                if !is_js_reserved_or_builtin(name) && !candidate_names.iter().any(|c| c == name) {
                    candidate_names.push(name.to_string());
                }
            }
        }
    }

    // Pattern 3: `prototype.call` style transform invocation inside the same query-builder block
    if let Ok(re_call) =
        Regex::new(r"\b([A-Za-z_$][A-Za-z0-9_$]{1,24})\.call\([^,]+,\s*[A-Za-z_$][A-Za-z0-9_$]*\)")
    {
        for caps in re_call.captures_iter(window) {
            if let Some(name) = caps.get(1).map(|m| m.as_str()) {
                if !is_js_reserved_or_builtin(name) && !candidate_names.iter().any(|c| c == name) {
                    candidate_names.push(name.to_string());
                }
            }
        }
    }

    for fn_name in candidate_names {
        let Some(fn_def) = extract_js_function_by_name(js, &fn_name) else {
            continue;
        };
        if !(500..=N_FN_MAX_BYTES).contains(&fn_def.len()) {
            continue;
        }
        let looks_like_n_fn = (fn_def.contains("try{") || fn_def.contains("try {"))
            && fn_def.contains("catch(")
            && fn_def.contains('[');
        if looks_like_n_fn {
            return Some((fn_name, fn_def));
        }
    }
    None
}

fn format_n_miss_diagnostic(js: &str, table: Option<&ResolvedStringTable>) -> String {
    if let Some(alr_pos) = find_alr_anchor_pos(js) {
        let mut s = alr_pos;
        while s > 0 && !js.is_char_boundary(s) {
            s -= 1;
        }
        let mut e = (alr_pos + 600).min(js.len());
        while e > alr_pos && !js.is_char_boundary(e) {
            e -= 1;
        }
        let snippet: String = js[s..e]
            .chars()
            .take(600)
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
            .collect();
        let mut helper_diag = String::new();
        static RE_DIAG_HELPER: OnceLock<Option<Regex>> = OnceLock::new();
        if let Some(re) = RE_DIAG_HELPER
            .get_or_init(|| {
                Regex::new(r"&&\s*(?:[A-Za-z_$][A-Za-z0-9_$]*\.)?([A-Za-z_$][A-Za-z0-9_$]{1,24})\s*\(").ok()
            })
            .as_ref()
        {
            if let Some(caps) = re.captures(&snippet) {
                if let Some(hname) = caps.get(1).map(|m| m.as_str()) {
                    if !is_js_reserved_or_builtin(hname) {
                        if let Some(body) = extract_js_helper_body_by_name(js, hname) {
                            let hsnip: String = body
                                .chars()
                                .take(400)
                                .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
                                .collect();
                            helper_diag = format!("; helper_{hname}_400='{hsnip}'");
                        } else {
                            helper_diag = format!("; helper_{hname}=not_found");
                        }
                    }
                }
            }
        }
        return format!("post_alr_600='{snippet}'{helper_diag}");
    }
    if let Some(ee_pos) = js.find("enhanced_except_") {
        let mut s = ee_pos.saturating_sub(45);
        while s < ee_pos && !js.is_char_boundary(s) {
            s += 1;
        }
        let mut e = (ee_pos + 75).min(js.len());
        while e > ee_pos && !js.is_char_boundary(e) {
            e -= 1;
        }
        let snippet: String = js[s..e]
            .chars()
            .take(120)
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
            .collect();
        return format!("enhanced_except_ctx='{snippet}'");
    }
    if let Some(tbl) = table {
        return format!(
            "table={} (n={:?}, ee={:?}, get={:?}, set={:?}, split={:?})",
            tbl.var_name,
            tbl.idx_n,
            tbl.idx_enhanced_except,
            tbl.idx_get,
            tbl.idx_set,
            tbl.idx_split
        );
    }
    if let Some(sig_pos) = find_sig_callsite_pos(js) {
        let mut s = sig_pos.saturating_sub(120);
        while s < sig_pos && !js.is_char_boundary(s) {
            s += 1;
        }
        let mut e = (sig_pos + 120).min(js.len());
        while e > sig_pos && !js.is_char_boundary(e) {
            e -= 1;
        }
        let snippet: String = js[s..e]
            .chars()
            .take(240)
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
            .collect();
        return format!("no_enhanced_except_or_string_table; sig_ctx='{snippet}'");
    }
    "no_enhanced_except_or_string_table".to_string()
}

fn extract_n_solver_js(js: &str, player_hash: &str) -> (Option<String>, Option<String>) {
    let table = discover_n_string_table(js);
    let located = locate_n_fn_via_anchors(js, table.as_ref())
        .or_else(|| locate_n_fn_near_sig_callsite(js));
    let Some((real_fn_name, fn_def)) = located else {
        let hash_key = player_hash.trim().to_ascii_lowercase();
        let should_log = {
            let mut logged = n_miss_logged_hashes().write();
            if logged.len() >= 32 {
                logged.clear();
            }
            logged.insert(hash_key)
        };
        if should_log {
            warn!(
                "player.js n-challenge miss diagnostic (player={}): {}",
                player_hash,
                format_n_miss_diagnostic(js, table.as_ref())
            );
        }
        return (None, table.map(|t| t.declaration_js));
    };
    let core = format!("{fn_def}\nvar __ofa_n = {real_fn_name};\n");
    let table_decl = table
        .as_ref()
        .filter(|t| core.contains(&format!("{}[", t.var_name)))
        .map(|t| t.declaration_js.clone())
        .or_else(|| extract_global_string_table_for_snippet(js, &core));
    (Some(core), table_decl)
}

fn load_or_extract_solver_bundle(player_js: &CachedPlayerJs) -> CachedSolverBundle {
    let dir = discover_player_js_cache_dir();
    let sig_disk = dir.join(format!("{}.sig.v2.solver.js", player_js.hash));
    let n_disk = dir.join(format!("{}.n.v2.solver.js", player_js.hash));
    let tbl_disk = dir.join(format!("{}.tbl.v2.solver.js", player_js.hash));

    {
        let cache = solver_bundle_cache().read();
        if let Some(bundle) = cache.get(&player_js.hash) {
            if bundle.n_js.is_some() {
                return bundle.clone();
            }
            // Upgrade in-memory bundle immediately if yt-dlp populated youtube-nsig since last video.
            if let Some(nsig_js) = load_ytdlp_nsig_cache_fn(&player_js.hash) {
                let mut upgraded = bundle.clone();
                upgraded.n_js = Some(nsig_js.clone());
                let _ = std::fs::write(&n_disk, nsig_js.as_bytes());
                drop(cache);
                solver_bundle_cache()
                    .write()
                    .insert(player_js.hash.clone(), upgraded.clone());
                return upgraded;
            }
            return bundle.clone();
        }
    }

    let sig_js = std::fs::read_to_string(&sig_disk)
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let extracted = extract_sig_solver_js(&player_js.js_source)?;
            let _ = std::fs::write(&sig_disk, extracted.as_bytes());
            Some(extracted)
        });
    let mut string_table_js = std::fs::read_to_string(&tbl_disk)
        .ok()
        .filter(|s| !s.is_empty());
    let n_js = std::fs::read_to_string(&n_disk)
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let from_ytdlp = load_ytdlp_nsig_cache_fn(&player_js.hash)?;
            let _ = std::fs::write(&n_disk, from_ytdlp.as_bytes());
            Some(from_ytdlp)
        })
        .or_else(|| {
            let (extracted_n, extracted_tbl) =
                extract_n_solver_js(&player_js.js_source, &player_js.hash);
            if let Some(ref tbl) = extracted_tbl {
                if !tbl.is_empty() {
                    let _ = std::fs::write(&tbl_disk, tbl.as_bytes());
                    string_table_js = Some(tbl.clone());
                }
            }
            if let Some(ref n_code) = extracted_n {
                let _ = std::fs::write(&n_disk, n_code.as_bytes());
            }
            extracted_n
        });
    let bundle = CachedSolverBundle {
        sig_js,
        n_js,
        string_table_js,
    };
    let mut cache = solver_bundle_cache().write();
    while cache.len() >= MAX_SOLVER_BUNDLE_CACHE_ENTRIES && !cache.contains_key(&player_js.hash) {
        if let Some(evict) = cache.keys().next().cloned() {
            cache.remove(&evict);
        } else {
            break;
        }
    }
    cache.insert(player_js.hash.clone(), bundle.clone());
    bundle
}

fn ejs_prewarm_requested_hashes() -> &'static RwLock<HashSet<String>> {
    static REQUESTED: OnceLock<RwLock<HashSet<String>>> = OnceLock::new();
    REQUESTED.get_or_init(|| RwLock::new(HashSet::new()))
}

/// Fires a single deduplicated non-blocking background callback per `player_hash` to preprocess
/// an already-cached local `player.js` into `oneforall_ejs_bundle_<hash>.json` + `ejs_bundle_<hash>.js`
/// whenever native `n`-extraction missed and no EJS bundle exists yet.
fn maybe_trigger_ejs_bundle_prewarm(player_js: &CachedPlayerJs) {
    let Some(clean_hash) = sanitize_player_hash(&player_js.hash) else {
        return;
    };
    if has_oneforall_ejs_bundle_for_player(player_js) {
        return;
    }
    let already_requested = {
        let mut set = ejs_prewarm_requested_hashes().write();
        if set.len() >= 32 {
            set.clear();
        }
        !set.insert(clean_hash.clone())
    };
    if already_requested {
        return;
    }
    let dir = discover_player_js_cache_dir();
    let js_path = dir.join(format!("{clean_hash}.js"));
    if !js_path.is_file() {
        let _ = std::fs::create_dir_all(&dir);
        if std::fs::write(&js_path, player_js.js_source.as_bytes()).is_err() {
            return;
        }
    }
    let path_str = js_path.to_string_lossy().to_string();
    info!(
        "Triggering 1-shot background EJS bundle pre-warm for player={clean_hash} (path={path_str})"
    );
    crate::jni_bridge::invoke_prewarm_ejs_bundle(&clean_hash, &path_str);
}

/// Runs ONE single batched QuickJS (`libqjs.so`) invocation to decrypt all uncached `signatureCipher`
/// values and transform all uncached `n=` challenge values for a video in ~15–200ms.
/// Caches extracted `(sig_js, n_js, string_table_js)` per `player_hash` on disk.
async fn solve_ciphers_with_qjs_batched(
    player_js: &CachedPlayerJs,
    sig_inputs: &[String],
    n_inputs: &[String],
) -> Result<(HashMap<String, String>, HashMap<String, String>), String> {
    if sig_inputs.is_empty() && n_inputs.is_empty() {
        return Ok((HashMap::new(), HashMap::new()));
    }
    let Some(qjs_path) = discover_qjs_binary() else {
        return Err("qjs_binary_missing".to_string());
    };

    // Fast path: execute the pre-compiled `<cache_dir>/oneforall_ejs_bundle_<hash>.json`
    // (or sha256[:16] alias) directly in Rust's `libqjs.so` so both `sigs` and `ns` solve in ~100ms.
    if let Some(ejs_bundle) = load_oneforall_ejs_bundle_for_player(player_js) {
        match solve_with_ejs_bundle_qjs(&qjs_path, &player_js.hash, &ejs_bundle, sig_inputs, n_inputs).await {
            Ok((sigs_out, ns_out)) => {
                let got_sigs = sig_inputs.is_empty() || !sigs_out.is_empty();
                let got_ns = n_inputs.is_empty() || !ns_out.is_empty();
                if got_sigs && got_ns {
                    return Ok((sigs_out, ns_out));
                }
                warn!(
                    "libqjs.so ejs-bundle returned partial results (player={}, sigs={}/{}, ns={}/{}); falling back to regex extractor",
                    player_js.hash,
                    sigs_out.len(),
                    sig_inputs.len(),
                    ns_out.len(),
                    n_inputs.len()
                );
            }
            Err(reason) => {
                warn!(
                    "libqjs.so ejs-bundle failed (player={}): {}; falling back to regex extractor",
                    player_js.hash, reason
                );
            }
        }
    }

    let solver = load_or_extract_solver_bundle(player_js);
    if !n_inputs.is_empty() && solver.n_js.is_none() {
        maybe_trigger_ejs_bundle_prewarm(player_js);
        if is_player_n_unsolved_fail_fast(&player_js.hash) {
            return Err(format!("n_unsolved_cached_403(player={})", player_js.hash));
        }
    }
    let mut script_parts: Vec<String> = Vec::with_capacity(6);
    script_parts.push(
        "var window=globalThis,self=globalThis,document={},navigator={userAgent:\"\"},location={href:\"https://www.youtube.com/\"},exports={},module={exports:exports},exportedRawValues=globalThis.exportedRawValues||{};".to_string(),
    );
    let mut has_sig_solver = false;
    let mut has_n_solver = false;
    let mut emitted_table = false;

    if let Some(ref tbl) = solver.string_table_js {
        if !tbl.is_empty() {
            script_parts.push(tbl.clone());
            emitted_table = true;
        }
    }

    if !sig_inputs.is_empty() {
        if let Some(ref sig_js) = solver.sig_js {
            let trimmed_sig = if emitted_table {
                if let Some(ref tbl) = solver.string_table_js {
                    sig_js.strip_prefix(tbl.as_str()).unwrap_or(sig_js)
                } else {
                    sig_js
                }
            } else {
                sig_js
            };
            script_parts.push(trimmed_sig.to_string());
            has_sig_solver = true;
        } else {
            warn!(
                "player.js sig solver extractor missed pattern (player={}, sig_inputs={})",
                player_js.hash,
                sig_inputs.len()
            );
        }
    }
    if !n_inputs.is_empty() {
        if let Some(ref n_js) = solver.n_js {
            script_parts.push(n_js.clone());
            has_n_solver = true;
        } else {
            warn!(
                "player.js n-challenge extractor missed pattern (player={}, n_inputs={})",
                player_js.hash,
                n_inputs.len()
            );
        }
    }
    if !has_sig_solver && !has_n_solver {
        let stage = if !sig_inputs.is_empty() && !n_inputs.is_empty() {
            "extract_sig_and_n_missed"
        } else if !sig_inputs.is_empty() {
            "extract_sig_missed"
        } else {
            "extract_n_missed"
        };
        return Err(format!("{stage}(player={})", player_js.hash));
    }

    let sig_json = serde_json::to_string(sig_inputs)
        .map_err(|e| format!("sig_json_encode:{e}"))?;
    let n_json = serde_json::to_string(n_inputs)
        .map_err(|e| format!("n_json_encode:{e}"))?;
    // Isolate sig vs n execution inside separate try/catch blocks so an n-challenge runtime error
    // never aborts signatureCipher decryption or the batch output JSON. Validate n outputs against
    // identity pass-through and `enhanced_except_*` error sentinels.
    script_parts.push(format!(
        "(function(){{\
var si={sig_json};\
var ni={n_json};\
var s={{}};\
var n={{}};\
var se=null;\
var ne=null;\
if(typeof __ofa_sig==='function'){{for(var i=0;i<si.length;i++){{try{{s[si[i]]=String(__ofa_sig(si[i]));}}catch(e){{se=String(e);}}}}}}\
var __ofa_n_fn=(typeof __ofa_n==='function')?__ofa_n:(exportedRawValues&&typeof exportedRawValues.n==='function'?exportedRawValues.n:(globalThis.exportedRawValues&&typeof globalThis.exportedRawValues.n==='function'?globalThis.exportedRawValues.n:(module.exports&&typeof module.exports.n==='function'?module.exports.n:(exports&&typeof exports.n==='function'?exports.n:null))));\
if(typeof __ofa_n_fn==='function'){{for(var j=0;j<ni.length;j++){{try{{var nv=String(__ofa_n_fn(ni[j]));if(nv.length>0&&nv!==ni[j]&&nv.indexOf('enhanced_except_')!==0){{n[ni[j]]=nv;}}else{{ne='invalid_n_out:'+nv.slice(0,40);}}}}catch(e){{ne=String(e);}}}}}}\
var out=JSON.stringify({{sigs:s,ns:n,se:se,ne:ne}});\
if(typeof print==='function'){{print(out);}}else if(typeof std!=='undefined'&&std.out){{std.out.puts(out+'\\n');}}\
}})();"
    ));

    let full_script = script_parts.join("\n");
    let cache_dir = discover_player_js_cache_dir();
    let script_path = cache_dir.join(format!(
        "solve_{}_{}.js",
        std::process::id(),
        next_script_seq()
    ));
    std::fs::write(&script_path, full_script.as_bytes())
        .map_err(|e| format!("write_script_failed:{e}"))?;
    let _tmp_guard = TempScriptGuard {
        path: script_path.clone(),
    };

    let started = Instant::now();
    // Explicitly set cwd/HOME/TMPDIR to our writable app cache directory so QuickJS never
    // inherits `/` or shell paths that trigger SELinux `avc: denied { search }` faults.
    let _ = std::fs::create_dir_all(&cache_dir);
    let output_res = tokio::time::timeout(
        QJS_EXEC_TIMEOUT,
        Command::new(&qjs_path)
            .arg(&script_path)
            .current_dir(&cache_dir)
            .env("HOME", &cache_dir)
            .env("TMPDIR", &cache_dir)
            .env("XDG_CACHE_HOME", &cache_dir)
            .env("PATH", "/system/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output(),
    )
    .await;

    let output = match output_res {
        Ok(Ok(o)) if o.status.success() => o,
        Ok(Ok(o)) => {
            let stderr_owned = String::from_utf8_lossy(&o.stderr);
            let stderr_snippet: String = stderr_owned.trim().chars().take(200).collect();
            let reason = format!(
                "qjs_exit={:?},stderr={}",
                o.status.code(),
                stderr_snippet
            );
            warn!(
                "libqjs.so failed in {}ms (player={}, has_sig={}, has_n={}): {}",
                started.elapsed().as_millis(),
                player_js.hash,
                has_sig_solver,
                has_n_solver,
                reason
            );
            return Err(reason);
        }
        Ok(Err(err)) => {
            let reason = format!("qjs_spawn_err:{err}");
            warn!("Failed spawning libqjs.so at {:?}: {}", qjs_path, reason);
            return Err(reason);
        }
        Err(_) => {
            let reason = format!("qjs_timeout_{}ms", QJS_EXEC_TIMEOUT.as_millis());
            warn!(
                "libqjs.so cipher batch timed out after {}ms (player={})",
                QJS_EXEC_TIMEOUT.as_millis(),
                player_js.hash
            );
            return Err(reason);
        }
    };

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let Some(json_line) = stdout_str
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
    else {
        let stderr_owned = String::from_utf8_lossy(&output.stderr);
        let stderr_snippet: String = stderr_owned.trim().chars().take(160).collect();
        let reason = format!("qjs_no_json_stdout,stderr={stderr_snippet}");
        warn!(
            "libqjs.so produced no JSON output in {}ms (player={}): {}",
            started.elapsed().as_millis(),
            player_js.hash,
            reason
        );
        return Err(reason);
    };
    let parsed: Value = serde_json::from_str(json_line)
        .map_err(|e| format!("qjs_json_parse:{e}"))?;

    let mut sigs_out = HashMap::new();
    if let Some(obj) = parsed.get("sigs").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
                sigs_out.insert(k.clone(), s.to_string());
            }
        }
    }
    let mut ns_out = HashMap::new();
    if let Some(obj) = parsed.get("ns").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(s) = v
                .as_str()
                .filter(|s| !s.is_empty() && *s != k.as_str() && !s.starts_with("enhanced_except_"))
            {
                ns_out.insert(k.clone(), s.to_string());
            }
        }
    }
    let sig_eval_err = parsed.get("se").and_then(|v| v.as_str());
    let n_eval_err = parsed.get("ne").and_then(|v| v.as_str());
    if sig_eval_err.is_some() || n_eval_err.is_some() {
        warn!(
            "libqjs.so partial eval errors (player={}, se={:?}, ne={:?})",
            player_js.hash, sig_eval_err, n_eval_err
        );
    }

    info!(
        "libqjs.so solved batch (sigs={}/{}, ns={}/{}) in {}ms (player={})",
        sigs_out.len(),
        sig_inputs.len(),
        ns_out.len(),
        n_inputs.len(),
        started.elapsed().as_millis(),
        player_js.hash
    );

    Ok((sigs_out, ns_out))
}

// ============================================================================
// InnerTube Request / Response Helpers
// ============================================================================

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
/// minus a 120-second safety margin, defaulting to 30 minutes from now when absent.
fn compute_cache_expiry_epoch(raw_formats: &[RawYtDlpFormat]) -> u64 {
    let now = now_epoch_secs();
    let max_ttl_cap = now.saturating_add(INNERTUBE_DEFAULT_TTL_SECS);
    let min_expire = raw_formats
        .iter()
        .filter_map(|f| extract_url_expire_epoch(&f.url))
        .min();
    match min_expire {
        Some(exp) if exp > now.saturating_add(INNERTUBE_EXPIRE_SAFETY_MARGIN_SECS) => {
            exp.saturating_sub(INNERTUBE_EXPIRE_SAFETY_MARGIN_SECS)
                .min(max_ttl_cap)
        }
        Some(exp) if exp > now => now.saturating_add(30).min(exp),
        _ => max_ttl_cap,
    }
}

fn build_request_body(
    video_id: &str,
    profile: &InnerTubeClientProfile,
    session: &YoutubeSessionTokens,
    sts: Option<u32>,
) -> Value {
    let mut client_obj = json!({
        "clientName": profile.client_name,
        "clientVersion": profile.client_version,
        "hl": "en",
        "gl": "US"
    });
    if let Some(map) = client_obj.as_object_mut() {
        if !profile.os_name.is_empty() {
            map.insert("osName".to_string(), json!(profile.os_name));
        }
        if !profile.os_version.is_empty() {
            map.insert("osVersion".to_string(), json!(profile.os_version));
        }
        if !profile.device_make.is_empty() {
            map.insert("deviceMake".to_string(), json!(profile.device_make));
        }
        if !profile.device_model.is_empty() {
            map.insert("deviceModel".to_string(), json!(profile.device_model));
        }
        if let Some(sdk) = profile.android_sdk_version {
            map.insert("androidSdkVersion".to_string(), json!(sdk));
        }
        if let Some(ref visitor) = session.visitor_data {
            map.insert("visitorData".to_string(), json!(visitor));
        }
    }

    let context_obj = json!({
        "client": client_obj
    });

    let mut body = json!({
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "context": context_obj
    });
    if profile.send_sts {
        if let (Some(sts_val), Some(root_map)) = (sts, body.as_object_mut()) {
            root_map.insert(
                "playbackContext".to_string(),
                json!({
                    "contentPlaybackContext": {
                        "html5Preference": "HTML5_PREF_WANTS",
                        "signatureTimestamp": sts_val
                    }
                }),
            );
        }
    }
    if profile.send_pot {
        if let (Some(ref pot), Some(root_map)) = (session.po_token.as_ref(), body.as_object_mut()) {
            root_map.insert(
                "serviceIntegrityDimensions".to_string(),
                json!({ "poToken": pot }),
            );
        }
    }
    body
}

fn is_valid_visitor_data(raw: &str) -> bool {
    let len = raw.len();
    (16..=512).contains(&len)
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'%' | b'='))
}

fn find_visitor_data_in_json(val: &Value, depth: u8) -> Option<String> {
    if depth > 8 {
        return None;
    }
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with("Cg") && trimmed.len() >= 20 && is_valid_visitor_data(trimmed) {
                Some(trimmed.to_string())
            } else {
                None
            }
        }
        Value::Array(items) => {
            for item in items {
                if let Some(found) = find_visitor_data_in_json(item, depth.saturating_add(1)) {
                    return Some(found);
                }
            }
            None
        }
        Value::Object(map) => {
            for (k, v) in map {
                if k.eq_ignore_ascii_case("visitorData") {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| is_valid_visitor_data(s))
                    {
                        return Some(s.to_string());
                    }
                }
            }
            for v in map.values() {
                if let Some(found) = find_visitor_data_in_json(v, depth.saturating_add(1)) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

/// Fetches a fresh `X-Goog-Visitor-Id` once from YouTube's `sw.js_data` endpoint when neither
/// WebView's live `visitorData` nor the 30-minute in-memory cache is populated.
async fn fetch_visitor_data_from_sw_js_data(client: &Client) -> Option<String> {
    let started = Instant::now();
    let resp = match client
        .get(YOUTUBE_SW_JS_DATA_URL)
        .timeout(VISITOR_ID_FETCH_TIMEOUT)
        .header(ACCEPT, "application/json,text/plain,*/*")
        .header(USER_AGENT, DEFAULT_LIVE_STREAM_UA)
        .header(REFERER, "https://www.youtube.com/")
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            warn!(
                "Rust InnerTube sw.js_data visitorData fetch returned HTTP {} in {}ms",
                r.status().as_u16(),
                started.elapsed().as_millis()
            );
            return None;
        }
        Err(err) => {
            warn!(
                "Rust InnerTube sw.js_data visitorData fetch failed in {}ms: {}",
                started.elapsed().as_millis(),
                err
            );
            return None;
        }
    };

    let raw_body = match resp.text().await {
        Ok(text) => text,
        Err(err) => {
            warn!(
                "Rust InnerTube sw.js_data read failed in {}ms: {}",
                started.elapsed().as_millis(),
                err
            );
            return None;
        }
    };

    let trimmed = raw_body.trim_start();
    let json_slice = trimmed
        .strip_prefix(")]}'")
        .map(str::trim_start)
        .unwrap_or(trimmed);
    let json_val: Value = match serde_json::from_str(json_slice) {
        Ok(v) => v,
        Err(err) => {
            warn!(
                "Rust InnerTube sw.js_data JSON parse failed in {}ms: {}",
                started.elapsed().as_millis(),
                err
            );
            return None;
        }
    };

    let standard_vd = json_val
        .get(0)
        .and_then(|v| v.get(2))
        .and_then(|v| v.get(0))
        .and_then(|v| v.get(0))
        .and_then(|v| v.get(13))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| is_valid_visitor_data(s))
        .map(str::to_string);

    let fresh_vd = standard_vd.or_else(|| find_visitor_data_in_json(&json_val, 0));
    if let Some(ref vd) = fresh_vd {
        info!(
            "Rust InnerTube fetched visitorData from sw.js_data (len={}) in {}ms (cached 30m)",
            vd.len(),
            started.elapsed().as_millis()
        );
    } else {
        warn!(
            "Rust InnerTube sw.js_data did not contain a valid VISITOR_DATA token ({}ms)",
            started.elapsed().as_millis()
        );
    }
    fresh_vd
}

/// Ensures `session.visitor_data` is populated using WebView's live token, the 30-minute
/// in-memory cache, or a single fallback GET to `https://www.youtube.com/sw.js_data`.
async fn ensure_visitor_data(client: &Client, session: &mut YoutubeSessionTokens) {
    let has_session_vd = session
        .visitor_data
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    if has_session_vd {
        return;
    }

    let now = now_epoch_secs();
    {
        let cache = visitor_data_cache().read();
        if let Some((ref cached_vd, expires_at)) = *cache {
            if now < expires_at && !cached_vd.trim().is_empty() {
                session.visitor_data = Some(cached_vd.clone());
                return;
            }
        }
    }

    if let Some(vd) = fetch_visitor_data_from_sw_js_data(client).await {
        let expires_at = now_epoch_secs().saturating_add(VISITOR_DATA_CACHE_TTL_SECS);
        *visitor_data_cache().write() = Some((vd.clone(), expires_at));
        {
            let mut store = session_store().write();
            if store
                .latest
                .visitor_data
                .as_deref()
                .map_or(true, |s| s.trim().is_empty())
            {
                store.latest.visitor_data = Some(vd.clone());
                store.latest.updated_at_epoch = now_epoch_secs();
            }
        }
        session.visitor_data = Some(vd);
    }
}

/// Resolves `visitorData` for `TVHTML5` by reusing WebView's live `visitorData` immediately
/// (avoiding wasted `/youtubei/v1/visitor_id` HTTP 400 calls), falling back to the 30-minute
/// cache or a single `sw.js_data` GET only when no cached token exists yet.
async fn ensure_tv_visitor_data(client: &Client, fallback_vd: Option<&str>) -> Option<String> {
    if let Some(live_vd) = fallback_vd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    {
        return Some(live_vd);
    }
    let now = now_epoch_secs();
    {
        let cache = tv_visitor_data_cache().read();
        if let Some((ref cached_vd, expires_at)) = *cache {
            if now < expires_at && !cached_vd.trim().is_empty() {
                return Some(cached_vd.clone());
            }
        }
    }
    {
        let cache = visitor_data_cache().read();
        if let Some((ref cached_vd, expires_at)) = *cache {
            if now < expires_at && !cached_vd.trim().is_empty() {
                return Some(cached_vd.clone());
            }
        }
    }

    let fresh_vd = fetch_visitor_data_from_sw_js_data(client).await?;
    let expires_at = now_epoch_secs().saturating_add(VISITOR_DATA_CACHE_TTL_SECS);
    *tv_visitor_data_cache().write() = Some((fresh_vd.clone(), expires_at));
    *visitor_data_cache().write() = Some((fresh_vd.clone(), expires_at));
    Some(fresh_vd)
}

fn build_preflight_url(clean_url: &str, start: u64, end: u64) -> String {
    let sep = if clean_url.contains('?') { '&' } else { '?' };
    format!("{clean_url}{sep}range={start}-{end}&rn=3&rbuf=0")
}

const PREFLIGHT_MID_RANGE_OFFSET: u64 = 1_048_576;
const PREFLIGHT_MID_RANGE_MIN_TOTAL: u64 = 2 * 1024 * 1024;

fn compute_video_mid_probe_range(total_bytes: u64) -> (u64, u64) {
    if total_bytes == 0 {
        return (0, PREFLIGHT_INITIAL_RANGE_END);
    }
    let end = PREFLIGHT_INITIAL_RANGE_END.min(total_bytes.saturating_sub(1));
    (0, end)
}

fn compute_audio_probe_range(total_bytes: u64) -> (u64, u64) {
    if total_bytes == 0 {
        return (0, PREFLIGHT_INITIAL_RANGE_END);
    }
    let end = PREFLIGHT_INITIAL_RANGE_END.min(total_bytes.saturating_sub(1));
    (0, end)
}

fn compute_chunk2_probe_range(total_bytes: u64) -> Option<(u64, u64)> {
    if total_bytes <= PREFLIGHT_MID_RANGE_MIN_TOTAL {
        return None;
    }
    let start = PREFLIGHT_MID_RANGE_OFFSET;
    let end = start
        .saturating_add(PREFLIGHT_INITIAL_RANGE_END)
        .min(total_bytes.saturating_sub(1));
    (end >= start).then_some((start, end))
}

async fn send_single_preflight_probe(
    client: &Client,
    sample: &RawYtDlpFormat,
    profile: &InnerTubeClientProfile,
    session: &YoutubeSessionTokens,
    range_start: u64,
    range_end: u64,
    force_append_pot: bool,
) -> Result<(u64, u64, u16), (u64, u64, u16)> {
    let probe_base_url = if force_append_pot {
        append_pot_param_if_missing(&sample.url, session.po_token.as_deref())
    } else {
        sample.url.clone()
    };
    let probe_url = build_preflight_url(&probe_base_url, range_start, range_end);
    let mut req = client
        .get(&probe_url)
        .timeout(PREFLIGHT_TIMEOUT)
        .header(ACCEPT, "*/*")
        .header(ACCEPT_ENCODING, "identity");

    let is_visionos = profile.client_name == VISIONOS_PROFILE.client_name;
    let mut has_ua = false;
    let mut has_origin = false;
    let mut has_referer = false;
    let mut has_cookie = false;
    for (k, v) in &sample.http_headers {
        let kl = k.trim().to_ascii_lowercase();
        let vt = v.trim();
        if kl.is_empty() || vt.is_empty() || kl == "range" || kl == "accept" || kl == "accept-encoding" {
            continue;
        }
        match kl.as_str() {
            "user-agent" => {
                has_ua = true;
                req = req.header(USER_AGENT, vt);
            }
            "origin" if !is_visionos => {
                has_origin = true;
                req = req.header(ORIGIN, vt);
            }
            "referer" if !is_visionos => {
                has_referer = true;
                req = req.header(REFERER, vt);
            }
            "cookie" if !is_visionos => {
                has_cookie = true;
                req = req.header(COOKIE, vt);
            }
            _ => {}
        }
    }
    if !has_ua {
        req = req.header(USER_AGENT, profile.user_agent);
    }
    if !is_visionos && !has_origin && !profile.origin.is_empty() {
        req = req.header(ORIGIN, profile.origin);
    }
    if !is_visionos && !has_referer && !profile.referer.is_empty() {
        req = req.header(REFERER, profile.referer);
    }
    if !is_visionos && !has_cookie && profile.send_cookies {
        if let Some(ref cookie) = session.cookies {
            let attach_cookie = if profile.use_sapisidhash {
                compute_sapisidhash_header(cookie.as_str(), profile.origin).is_some()
            } else {
                true
            };
            if attach_cookie {
                req = req.header(COOKIE, cookie.as_str());
            }
        }
    }

    match req.send().await {
        Ok(mut resp) => {
            let status = resp.status();
            let code = status.as_u16();
            let is_ok_status = status == StatusCode::OK || status == StatusCode::PARTIAL_CONTENT;
            let has_body_byte = if is_ok_status {
                matches!(resp.chunk().await, Ok(Some(chunk)) if !chunk.is_empty())
            } else {
                false
            };
            drop(resp);
            if is_ok_status && has_body_byte {
                Ok((range_start, range_end, code))
            } else {
                Err((range_start, range_end, code))
            }
        }
        Err(_) => Err((range_start, range_end, 0)),
    }
}

/// Hardened dual preflight gate:
/// 1) Probes VIDEO at mid-file (`clen / 2`, clamped `>= 4 MiB` when `clen > 8 MiB`) to catch
///    mid-file HTTP 403 cutoffs BEFORE accepting the client.
/// 2) Probes best AUDIO (`itag=140`/`251`, fallback largest audio) at `1 MiB` (or `clen / 2`)
///    in parallel via `tokio::join!`.
/// 3) Uses the exact same `User-Agent` and headers that `segment_engine.rs` will send.
async fn send_single_preflight_probe_with_pot_retry(
    client: &Client,
    sample: &RawYtDlpFormat,
    profile: &InnerTubeClientProfile,
    session: &YoutubeSessionTokens,
    range_start: u64,
    range_end: u64,
) -> (Result<(u64, u64, u16), (u64, u64, u16)>, bool) {
    // Never append a WebView WEB-minted poToken to TVHTML5 / TVHTML5_SIMPLY / TV_SAMSUNG GVS URLs
    // (YouTube's TV clients reject WEB-scoped `pot` tokens with HTTP 403).
    let is_tv_profile = matches!(profile.client_name, "TVHTML5" | "TVHTML5_SIMPLY");
    let initial_append_pot = !is_tv_profile && (profile.append_pot_to_url || profile.send_pot);
    let mut first = send_single_preflight_probe(
        client,
        sample,
        profile,
        session,
        range_start,
        range_end,
        initial_append_pot,
    )
    .await;
    // One fast retry on transient transport/timeout errors (`HTTP 0`) under download saturation;
    // explicit HTTP 403/404 responses still fail fast without wasting time.
    if matches!(first, Err((_, _, 0))) {
        tokio::time::sleep(Duration::from_millis(120)).await;
        first = send_single_preflight_probe(
            client,
            sample,
            profile,
            session,
            range_start,
            range_end,
            initial_append_pot,
        )
        .await;
    }
    if matches!(first, Err((_, _, 403)))
        && !is_tv_profile
        && !initial_append_pot
        && session.po_token.is_some()
        && !sample.url.contains("pot=")
    {
        let retry = send_single_preflight_probe(
            client,
            sample,
            profile,
            session,
            range_start,
            range_end,
            true,
        )
        .await;
        return (retry, true);
    }
    (first, initial_append_pot && session.po_token.is_some())
}

async fn verify_dual_preflight(
    client: &Client,
    profile: &InnerTubeClientProfile,
    raw_formats: &[RawYtDlpFormat],
    session: &YoutubeSessionTokens,
) -> Result<bool, InnerTubeError> {
    let video_sample = raw_formats
        .iter()
        .filter(|f| f.has_video && !f.has_audio)
        .max_by_key(|f| f.total_bytes)
        .or_else(|| {
            raw_formats
                .iter()
                .filter(|f| f.has_video)
                .max_by_key(|f| f.total_bytes)
        });
    let audio_sample = raw_formats
        .iter()
        .filter(|f| f.has_audio && !f.has_video)
        .max_by_key(|f| {
            let pref: u8 = match f.itag {
                Some(140) => 2,
                Some(251) => 1,
                _ => 0,
            };
            (pref, f.total_bytes)
        });

    if video_sample.is_none() && audio_sample.is_none() {
        return Err(InnerTubeError::NoDirectFormats {
            client: profile.client_name,
        });
    }

    let started = Instant::now();

    let (video_pair, video_mid_pair, audio_pair, audio_mid_pair) = tokio::join!(
        async {
            if let Some(vs) = video_sample {
                let (s, e) = compute_video_mid_probe_range(vs.total_bytes);
                let (r, p) = send_single_preflight_probe_with_pot_retry(
                    client, vs, profile, session, s, e,
                )
                .await;
                (Some(r), p)
            } else {
                (None, false)
            }
        },
        async {
            if let Some(vs) = video_sample {
                if let Some((s, e)) = compute_chunk2_probe_range(vs.total_bytes) {
                    let (r, p) = send_single_preflight_probe_with_pot_retry(
                        client, vs, profile, session, s, e,
                    )
                    .await;
                    return (Some(r), p);
                }
            }
            (None, false)
        },
        async {
            if let Some(aus) = audio_sample {
                let (s, e) = compute_audio_probe_range(aus.total_bytes);
                let (r, p) = send_single_preflight_probe_with_pot_retry(
                    client, aus, profile, session, s, e,
                )
                .await;
                (Some(r), p)
            } else {
                (None, false)
            }
        },
        async {
            if let Some(aus) = audio_sample {
                if let Some((s, e)) = compute_chunk2_probe_range(aus.total_bytes) {
                    let (r, p) = send_single_preflight_probe_with_pot_retry(
                        client, aus, profile, session, s, e,
                    )
                    .await;
                    return (Some(r), p);
                }
            }
            (None, false)
        },
    );

    let (video_init_res, video_pot_url) = video_pair;
    let (video_mid_res, video_mid_pot_url) = video_mid_pair;
    let (audio_init_res, audio_pot_url) = audio_pair;
    let (audio_mid_res, audio_mid_pot_url) = audio_mid_pair;
    let video_res = match (video_init_res, video_mid_res) {
        (Some(Err(e)), _) => Some(Err(e)),
        (_, Some(Err(e))) => Some(Err(e)),
        (Some(Ok(ok)), _) => Some(Ok(ok)),
        (None, mid) => mid,
    };
    let audio_res = match (audio_init_res, audio_mid_res) {
        (Some(Err(e)), _) => Some(Err(e)),
        (_, Some(Err(e))) => Some(Err(e)),
        (Some(Ok(ok)), _) => Some(Ok(ok)),
        (None, mid) => mid,
    };
    let pot_url_appended =
        video_pot_url || video_mid_pot_url || audio_pot_url || audio_mid_pot_url;
    let pot_used = (profile.send_pot && session.po_token.is_some()) || pot_url_appended;

    let video_ok = video_res.as_ref().map_or(true, Result::is_ok);
    let audio_ok = audio_res.as_ref().map_or(true, Result::is_ok);

    if video_ok && audio_ok {
        if profile.client_name == WEBVIEW_DIRECT_PROFILE.client_name {
            info!(
                "Rust WebView-Direct (libqjs) PASSED dual preflight gate in {}ms (formats={}, pot={})",
                started.elapsed().as_millis(),
                raw_formats.len(),
                pot_used
            );
        } else {
            info!(
                "Rust InnerTube ({}) PASSED dual preflight gate in {}ms (formats={}, video={:?}, audio={:?}, pot={})",
                profile.client_name,
                started.elapsed().as_millis(),
                raw_formats.len(),
                video_res,
                audio_res,
                pot_used
            );
        }
        Ok(pot_url_appended)
    } else {
        let reject_status = match (&video_res, &audio_res) {
            (Some(Err((_, _, code))), _) => *code,
            (_, Some(Err((_, _, code)))) => *code,
            _ => 403,
        };
        if profile.client_name == WEBVIEW_DIRECT_PROFILE.client_name {
            warn!(
                "Rust WebView-Direct (libqjs) REJECTED dual preflight gate in {}ms (formats={}, pot={}, video={:?}, audio={:?})",
                started.elapsed().as_millis(),
                raw_formats.len(),
                pot_used,
                video_res,
                audio_res
            );
        } else {
            warn!(
                "Rust InnerTube ({}) REJECTED by dual preflight gate in {}ms (video={:?}, audio={:?}, pot={})",
                profile.client_name,
                started.elapsed().as_millis(),
                video_res,
                audio_res,
                pot_used
            );
        }
        Err(InnerTubeError::PreflightRejected {
            client: profile.client_name,
            status: reject_status,
        })
    }
}

struct PendingFormatCandidate {
    raw_url: String,
    cipher_sig: Option<String>,
    sig_param: String,
    n_param: Option<String>,
    is_progressive_bucket: bool,
    format: RawYtDlpFormat,
}

#[derive(Debug, Clone, Default)]
struct CandidateDiagnostics {
    adaptive: usize,
    direct_url: usize,
    cipher_url: usize,
    sabr_only: usize,
    drm_skipped: usize,
}

#[derive(Debug, Clone, Default)]
struct QjsFinalizeStats {
    qjs_solved: usize,
    qjs_err: Option<String>,
    player_hash: Option<String>,
    n_unsolved_kept: usize,
}

fn parse_signature_cipher(cipher_str: &str) -> Option<(String, String, String)> {
    let mut url_val: Option<String> = None;
    let mut sig_val: Option<String> = None;
    let mut sp_val: String = "signature".to_string();
    for (k, v) in url::form_urlencoded::parse(cipher_str.as_bytes()) {
        match k.as_ref() {
            "url" => {
                let t = v.trim();
                if !t.is_empty() {
                    url_val = Some(t.to_string());
                }
            }
            "s" => {
                let t = v.trim();
                if !t.is_empty() {
                    sig_val = Some(t.to_string());
                }
            }
            "sp" => {
                let t = v.trim();
                if !t.is_empty() {
                    sp_val = t.to_string();
                }
            }
            _ => {}
        }
    }
    Some((url_val?, sig_val?, sp_val))
}

fn parse_innertube_candidates_with_diag(
    video_id: &str,
    canonical_webpage: &str,
    profile: &InnerTubeClientProfile,
    session: &YoutubeSessionTokens,
    root: &Value,
    allow_missing_playability: bool,
) -> (Result<(Vec<PendingFormatCandidate>, ParsedYouTubeMeta), InnerTubeError>, CandidateDiagnostics) {
    let mut diag = CandidateDiagnostics::default();
    let playability = root.get("playabilityStatus");
    if !(allow_missing_playability && playability.is_none()) {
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
            return (
                Err(InnerTubeError::NonOkPlayability {
                    client: profile.client_name,
                    status: playability_status.to_string(),
                    reason,
                }),
                diag,
            );
        }
    }

    let Some(streaming_data) = root.get("streamingData") else {
        return (
            Err(InnerTubeError::NoDirectFormats {
                client: profile.client_name,
            }),
            diag,
        );
    };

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
    diag.adaptive = adaptive_arr.len();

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

    let mut candidates: Vec<PendingFormatCandidate> =
        Vec::with_capacity(adaptive_arr.len() + progressive_arr.len());

    let mut push_entry = |entry: &Value, is_progressive_bucket: bool| {
        let Some(itag_u64) = entry.get("itag").and_then(|v| v.as_u64()) else {
            return;
        };
        let itag_u32 = itag_u64 as u32;
        if entry
            .get("drmFamilies")
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty())
        {
            diag.drm_skipped += 1;
            return;
        }

        let (raw_url, cipher_sig, sig_param, was_direct) = if let Some(direct) = entry
            .get("url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
        {
            (direct.to_string(), None, "signature".to_string(), true)
        } else if let Some(cipher_str) = entry
            .get("signatureCipher")
            .or_else(|| entry.get("cipher"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let Some((u, s, sp)) = parse_signature_cipher(cipher_str) else {
                return;
            };
            if !u.starts_with("https://") && !u.starts_with("http://") {
                return;
            }
            (u, Some(s), sp, false)
        } else {
            if !is_progressive_bucket {
                diag.sabr_only += 1;
            }
            return;
        };

        if is_sabr_or_youtube_hls_url(&raw_url, DownloadProtocol::YouTube) {
            if !is_progressive_bucket {
                diag.sabr_only += 1;
            }
            return;
        }
        if !is_progressive_bucket {
            if was_direct {
                diag.direct_url += 1;
            } else {
                diag.cipher_url += 1;
            }
        }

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

        let mut headers = HashMap::with_capacity(6);
        headers.insert("User-Agent".to_string(), profile.user_agent.to_string());
        headers.insert("Accept".to_string(), "*/*".to_string());
        headers.insert("Accept-Encoding".to_string(), "identity".to_string());
        if !profile.origin.is_empty() {
            headers.insert("Origin".to_string(), profile.origin.to_string());
        }
        if profile.referer_watch_page {
            let base_origin = if profile.origin.is_empty() {
                "https://m.youtube.com"
            } else {
                profile.origin
            };
            headers.insert(
                "Referer".to_string(),
                format!("{base_origin}/watch?v={video_id}"),
            );
        } else if !profile.referer.is_empty() {
            headers.insert("Referer".to_string(), profile.referer.to_string());
        }
        if profile.send_cookies {
            if let Some(ref cookie) = session.cookies {
                let attach = if profile.use_sapisidhash {
                    compute_sapisidhash_header(cookie.as_str(), profile.origin).is_some()
                } else {
                    true
                };
                if attach {
                    headers.insert("Cookie".to_string(), cookie.clone());
                }
            }
        }

        let n_param = extract_query_param(&raw_url, "n");
        let audio_prov = if has_audio {
            crate::media_fetcher::infer_audio_provenance_innertube(entry, &raw_url)
        } else {
            crate::media_fetcher::AudioTrackProvenance::default()
        };
        candidates.push(PendingFormatCandidate {
            raw_url: raw_url.clone(),
            cipher_sig,
            sig_param,
            n_param,
            is_progressive_bucket,
            format: RawYtDlpFormat {
                format_id: itag_u32.to_string(),
                itag: Some(itag_u32),
                url: raw_url,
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
                audio_is_original: audio_prov.is_original,
                audio_is_dubbed: audio_prov.is_dubbed,
                audio_is_descriptive: audio_prov.is_descriptive,
                audio_lang: audio_prov.lang,
                audio_track_id: audio_prov.track_id,
            },
        });
    };

    for entry in adaptive_arr {
        push_entry(entry, false);
    }
    for entry in progressive_arr {
        push_entry(entry, true);
    }

    if candidates.is_empty() {
        return (
            Err(InnerTubeError::NoDirectFormats {
                client: profile.client_name,
            }),
            diag,
        );
    }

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

    (Ok((candidates, meta)), diag)
}

/// Applies batched `libqjs.so` cipher + `n`-challenge solving to candidate formats when needed.
async fn finalize_candidates_with_qjs_hint(
    client: &Client,
    clean_vid: &str,
    profile: &InnerTubeClientProfile,
    session: &YoutubeSessionTokens,
    candidates: Vec<PendingFormatCandidate>,
    player_js_url_hint: Option<&str>,
    stats: &mut QjsFinalizeStats,
) -> Result<(Vec<RawYtDlpFormat>, usize), InnerTubeError> {
    let needs_any_sig = candidates.iter().any(|c| c.cipher_sig.is_some());
    let needs_any_n = candidates.iter().any(|c| c.n_param.is_some());
    if !needs_any_sig
        && !needs_any_n
        && candidates
            .iter()
            .all(|c| c.raw_url.is_empty() && c.cipher_sig.is_none())
    {
        return Err(InnerTubeError::NoDirectFormats {
            client: profile.client_name,
        });
    }

    let mut solved_sigs: HashMap<String, String> = HashMap::new();
    let mut solved_ns: HashMap<String, String> = HashMap::new();

    if needs_any_sig || needs_any_n {
        if let Some(player_js) =
            ensure_player_js_with_hint(client, clean_vid, player_js_url_hint).await
        {
            stats.player_hash = Some(player_js.hash.clone());
            let mut missing_sigs: Vec<String> = Vec::new();
            let mut seen_sigs: HashSet<String> = HashSet::new();
            let mut missing_ns: Vec<String> = Vec::new();
            let mut seen_ns: HashSet<String> = HashSet::new();

            {
                let cache = qjs_solved_cache().read();
                for c in &candidates {
                    if let Some(ref s) = c.cipher_sig {
                        if let Some(val) = cache.sigs.get(&(player_js.hash.clone(), s.clone())) {
                            solved_sigs.insert(s.clone(), val.clone());
                        } else if seen_sigs.insert(s.clone()) {
                            missing_sigs.push(s.clone());
                        }
                    }
                    if let Some(ref n) = c.n_param {
                        if let Some(val) = cache.ns.get(&(player_js.hash.clone(), n.clone())) {
                            solved_ns.insert(n.clone(), val.clone());
                        } else if seen_ns.insert(n.clone()) {
                            missing_ns.push(n.clone());
                        }
                    }
                }
            }

            if !missing_sigs.is_empty() || !missing_ns.is_empty() {
                let skip_for_cached_n_403 = !missing_ns.is_empty()
                    && !has_oneforall_ejs_bundle_for_player(&player_js)
                    && !has_oneforall_ejs_n_override(&player_js.hash)
                    && is_player_n_unsolved_fail_fast(&player_js.hash);
                if skip_for_cached_n_403 {
                    stats.qjs_err = Some("cached_n_unsolved_403_no_bundle".to_string());
                } else {
                    match solve_ciphers_with_qjs_batched(&player_js, &missing_sigs, &missing_ns).await {
                        Ok((batch_sigs, batch_ns)) => {
                            let mut cache = qjs_solved_cache().write();
                            if cache.sigs.len() >= MAX_QJS_CACHE_ENTRIES {
                                cache.sigs.clear();
                            }
                            if cache.ns.len() >= MAX_QJS_CACHE_ENTRIES {
                                cache.ns.clear();
                            }
                            for (k, v) in batch_sigs {
                                cache.sigs.insert((player_js.hash.clone(), k.clone()), v.clone());
                                solved_sigs.insert(k, v);
                            }
                            for (k, v) in batch_ns {
                                cache.ns.insert((player_js.hash.clone(), k.clone()), v.clone());
                                solved_ns.insert(k, v);
                            }
                        }
                        Err(reason) => {
                            stats.qjs_err = Some(reason);
                        }
                    }
                }
            }
            stats.qjs_solved = solved_sigs.len() + solved_ns.len();
        } else {
            stats.qjs_err = Some("player_js_unavailable".to_string());
        }
    }

    let mut raw_formats: Vec<RawYtDlpFormat> = Vec::with_capacity(candidates.len());
    let mut adaptive_count: usize = 0;
    let mut n_unsolved_kept: usize = 0;

    for mut cand in candidates {
        let mut url = cand.raw_url;
        let is_ciphered = cand.cipher_sig.is_some();
        if let Some(ref s) = cand.cipher_sig {
            let Some(decrypted) = solved_sigs.get(s) else {
                continue;
            };
            url = replace_or_append_query_param(&url, &cand.sig_param, decrypted);
        }
        if let Some(ref n_val) = cand.n_param {
            if let Some(solved_n) = solved_ns.get(n_val) {
                url = replace_or_append_query_param(&url, "n", solved_n);
            } else if !is_ciphered && !url.is_empty() {
                // Keep already-direct URLs when n-parameter solving fails so we never discard
                // usable formats (e.g. TVHTML5_SIMPLY direct=26, cipher=0) and fall back to yt-dlp.
                n_unsolved_kept += 1;
            } else {
                continue;
            }
        }
        let stripped = strip_gvs_transient_params(&url);
        if stripped.is_empty() {
            continue;
        }
        let final_url = if profile.append_pot_to_url {
            append_pot_param_if_missing(&stripped, session.po_token.as_deref())
        } else {
            stripped
        };
        cand.format.url = final_url;
        if !cand.is_progressive_bucket {
            adaptive_count += 1;
        }
        raw_formats.push(cand.format);
    }

    stats.n_unsolved_kept = n_unsolved_kept;
    if n_unsolved_kept > 0 {
        warn!(
            "Rust InnerTube ({}) kept {} direct format(s) with n_unsolved for {} (qjs_err={:?})",
            profile.client_name, n_unsolved_kept, clean_vid, stats.qjs_err
        );
    }

    if raw_formats.is_empty() || adaptive_count == 0 {
        return Err(InnerTubeError::NoDirectFormats {
            client: profile.client_name,
        });
    }

    let format_count = raw_formats.len();
    Ok((raw_formats, format_count))
}

async fn resolve_single_client_profile(
    client: Client,
    profile: &'static InnerTubeClientProfile,
    clean_vid: String,
    canonical_webpage: String,
    mut session: YoutubeSessionTokens,
    has_pot: bool,
    initial_sts: Option<u32>,
) -> Result<InnerTubeResolved, InnerTubeError> {
    let started = Instant::now();
    // TVHTML5 and TVHTML5_SIMPLY reuse WebView visitorData when available (avoiding HTTP 400).
    // Preserve cookies on TVHTML5 only when authenticated with SAPISID; keep anonymous sessions cookieless.
    if profile.client_name == "TVHTML5" || profile.client_name == "TVHTML5_SIMPLY" {
        session.visitor_data =
            ensure_tv_visitor_data(&client, session.visitor_data.as_deref()).await;
        if profile.client_name == "TVHTML5" && !has_sapisid_cookie(&session) {
            session.cookies = None;
        }
    }
    let use_desktop_bundle = profile.client_name == "TVHTML5_SIMPLY" || profile.client_name == "TVHTML5";
    let player_js_hint = if use_desktop_bundle {
        None
    } else {
        get_webview_player_js_url_hint(&clean_vid)
    };
    // Always match `sts` to the exact player JS bundle used to solve `sig`/`n` for this client.
    let sts = if profile.send_sts {
        let bundle_sts = ensure_player_js_with_hint(&client, &clean_vid, player_js_hint.as_deref())
            .await
            .and_then(|p| p.sts)
            .filter(|&s| is_valid_sts(s));
        bundle_sts
            .or_else(|| {
                if use_desktop_bundle {
                    initial_sts.filter(|&s| is_valid_sts(s))
                } else {
                    get_webview_sts_hint(&clean_vid)
                        .or(initial_sts)
                        .filter(|&s| is_valid_sts(s))
                }
            })
    } else {
        None
    };

    let body = build_request_body(&clean_vid, profile, &session, sts);
    let mut req = client
        .post(INNERTUBE_PLAYER_ENDPOINT)
        .timeout(INNERTUBE_REQUEST_TIMEOUT)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json")
        .header(USER_AGENT, profile.user_agent)
        .header("X-YouTube-Client-Name", profile.client_name_id)
        .header("X-YouTube-Client-Version", profile.client_version);
    if !profile.origin.is_empty() {
        req = req.header(ORIGIN, profile.origin);
    }
    if profile.referer_watch_page {
        let base_origin = if profile.origin.is_empty() {
            "https://m.youtube.com"
        } else {
            profile.origin
        };
        let watch_referer = format!("{base_origin}/watch?v={clean_vid}");
        req = req.header(REFERER, watch_referer.as_str());
    } else if !profile.referer.is_empty() {
        req = req.header(REFERER, profile.referer);
    }
    if let Some(ref visitor) = session.visitor_data {
        req = req.header("X-Goog-Visitor-Id", visitor.as_str());
    }
    if profile.send_cookies {
        if let Some(ref cookie) = session.cookies {
            if profile.use_sapisidhash {
                if let Some(auth_header) =
                    compute_sapisidhash_header(cookie.as_str(), profile.origin)
                {
                    req = req
                        .header(COOKIE, cookie.as_str())
                        .header(AUTHORIZATION, auth_header.as_str())
                        .header("X-Origin", profile.origin)
                        .header("X-Goog-AuthUser", "0");
                }
            } else {
                req = req.header(COOKIE, cookie.as_str());
            }
        }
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
            return Err(InnerTubeError::Network(err.to_string()));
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
        return Err(InnerTubeError::HttpStatus {
            client: profile.client_name,
            status: status.as_u16(),
        });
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
            return Err(InnerTubeError::Parse {
                client: profile.client_name,
                detail: err.to_string(),
            });
        }
    };

    let has_hls = json_val
        .get("streamingData")
        .and_then(|sd| sd.get("hlsManifestUrl"))
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty());

    let (parsed_res, diag) = parse_innertube_candidates_with_diag(
        &clean_vid,
        &canonical_webpage,
        profile,
        &session,
        &json_val,
        false,
    );
    let (candidates, meta) = match parsed_res {
        Ok(parsed) => parsed,
        Err(err) => {
            if let InnerTubeError::NonOkPlayability { ref status, .. } = err {
                record_client_hard_failure(profile.client_name, status);
            }
            warn!(
                "Rust InnerTube ({}) unusable for {} in {}ms (adaptive={}, direct={}, cipher={}, sabr_only={}, has_hls={}, drm={}): {}",
                profile.client_name,
                clean_vid,
                started.elapsed().as_millis(),
                diag.adaptive,
                diag.direct_url,
                diag.cipher_url,
                diag.sabr_only,
                has_hls,
                diag.drm_skipped,
                err
            );
            return Err(err);
        }
    };

    if diag.direct_url == 0 && diag.cipher_url == 0 {
        info!(
            "Rust InnerTube ({}) returned 100% SABR-only response for {} in {}ms (adaptive={}, direct=0, cipher=0, sabr_only={}, has_hls={}); skipping libqjs",
            profile.client_name,
            clean_vid,
            started.elapsed().as_millis(),
            diag.adaptive,
            diag.sabr_only,
            has_hls
        );
        return Err(InnerTubeError::NoDirectFormats {
            client: profile.client_name,
        });
    }

    let mut qjs_stats = QjsFinalizeStats::default();
    let (mut raw_formats, direct_count) = match finalize_candidates_with_qjs_hint(
        &client,
        &clean_vid,
        profile,
        &session,
        candidates,
        player_js_hint.as_deref(),
        &mut qjs_stats,
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            warn!(
                "Rust InnerTube ({}) cipher/n solve produced no usable formats for {} in {}ms (adaptive={}, direct={}, cipher={}, sabr_only={}, has_hls={}, qjs_ok={}, qjs_err={:?}): {}",
                profile.client_name,
                clean_vid,
                started.elapsed().as_millis(),
                diag.adaptive,
                diag.direct_url,
                diag.cipher_url,
                diag.sabr_only,
                has_hls,
                qjs_stats.qjs_solved,
                qjs_stats.qjs_err,
                err
            );
            return Err(err);
        }
    };

    // 0ms fail-fast gate: never burn a doomed dual-preflight HTTP 403 round-trip on URLs whose
    // `n` challenge remained unsolved. Only record the negative cache when no EJS bundle exists so
    // a freshly persisted `oneforall_ejs_bundle_<hash>.json` is picked up immediately next call.
    if qjs_stats.n_unsolved_kept > 0 {
        if let Some(ref ph) = qjs_stats.player_hash {
            let has_bundle = has_oneforall_ejs_bundle(ph) || has_oneforall_ejs_n_override(ph);
            if !has_bundle {
                record_player_n_unsolved_403(ph);
            }
            info!(
                "Rust InnerTube ({}) fast-failing preflight for {} in 0ms (player={} n_unsolved_kept={}, has_bundle={}); handing off to yt-dlp",
                profile.client_name, clean_vid, ph, qjs_stats.n_unsolved_kept, has_bundle
            );
        } else {
            info!(
                "Rust InnerTube ({}) fast-failing preflight for {} in 0ms (n_unsolved_kept={}); handing off to yt-dlp",
                profile.client_name, clean_vid, qjs_stats.n_unsolved_kept
            );
        }
        return Err(InnerTubeError::PreflightRejected {
            client: profile.client_name,
            status: 403,
        });
    }

    // Hardened dual preflight gate: mid-file video (>= 4 MiB when clen > 8 MiB) + audio in parallel.
    let used_pot_url = match verify_dual_preflight(&client, profile, &raw_formats, &session).await {
        Ok(v) => v,
        Err(err) => {
            if qjs_stats.n_unsolved_kept > 0 {
                if let InnerTubeError::PreflightRejected { status: 403, .. } = err {
                    if let Some(ref ph) = qjs_stats.player_hash {
                        record_player_n_unsolved_403(ph);
                    }
                }
            }
            return Err(err);
        }
    };
    if used_pot_url {
        for fmt in &mut raw_formats {
            fmt.url = append_pot_param_if_missing(&fmt.url, session.po_token.as_deref());
        }
    }

    let expires_at_epoch_secs = compute_cache_expiry_epoch(&raw_formats);
    match build_youtube_media_result(meta, raw_formats) {
        Ok(result) => {
            record_client_success(profile.client_name);
            let elapsed_ms = started.elapsed().as_millis() as u64;
            info!(
                "Rust InnerTube ({}) VERIFIED {} formats for {} (pot={}, sts={:?}) in {}ms",
                profile.client_name, direct_count, clean_vid, has_pot, sts, elapsed_ms
            );
            Ok(InnerTubeResolved {
                result,
                client_name: profile.client_name,
                user_agent: profile.user_agent,
                direct_format_count: direct_count,
                expires_at_epoch_secs,
                elapsed_ms,
            })
        }
        Err(detail) => {
            warn!(
                "Rust InnerTube ({}) format assembly error for {}: {}",
                profile.client_name, clean_vid, detail
            );
            Err(InnerTubeError::Parse {
                client: profile.client_name,
                detail,
            })
        }
    }
}

/// Direct WebView `streamingData` decipher fast path (`strategy=-12`, `youtube-webview-direct`):
/// Deciphers WebView's already-captured `signatureCipher` + `n`-challenge formats in a single
/// batched `libqjs.so` invocation using cached `base.js` fetched from `playerJsUrl`, appends
/// `&pot=<poToken>` when present, and validates via the hardened dual preflight gate.
pub async fn try_resolve_webview_direct(
    client: &Client,
    video_id: &str,
) -> Result<InnerTubeResolved, InnerTubeError> {
    let clean_vid = video_id.trim();
    if !is_valid_youtube_id(clean_vid) {
        return Err(InnerTubeError::InvalidVideoId(clean_vid.to_string()));
    }
    let started = Instant::now();
    let slot = {
        let now = now_epoch_secs();
        let store = webview_player_store().read();
        store
            .get(clean_vid)
            .filter(|s| now.saturating_sub(s.stored_at_epoch) < WEBVIEW_PLAYER_TTL_SECS)
            .cloned()
    }
    .ok_or(InnerTubeError::NoDirectFormats {
        client: WEBVIEW_DIRECT_PROFILE.client_name,
    })?;

    let mut session = get_youtube_session(clean_vid);
    if session.visitor_data.is_none() {
        session.visitor_data = slot.visitor_data.clone();
    }
    if session.po_token.is_none() {
        session.po_token = slot.po_token.clone();
    }
    let has_pot = session
        .po_token
        .as_deref()
        .is_some_and(|p| p.trim().len() >= 16);

    let json_val: Value = serde_json::from_str(&slot.raw_json).map_err(|err| {
        let inner = InnerTubeError::Parse {
            client: WEBVIEW_DIRECT_PROFILE.client_name,
            detail: err.to_string(),
        };
        warn!(
            "Rust WebView-Direct (libqjs) REJECTED payload JSON for {} in {}ms: {}",
            clean_vid,
            started.elapsed().as_millis(),
            inner
        );
        inner
    })?;
    let pr_root = json_val.get("playerResponse").unwrap_or(&json_val);

    let (parsed_res, diag) = parse_innertube_candidates_with_diag(
        clean_vid,
        &slot.webpage_url,
        &WEBVIEW_DIRECT_PROFILE,
        &session,
        pr_root,
        true,
    );
    let (candidates, mut meta) = match parsed_res {
        Ok(parsed) => parsed,
        Err(err) => {
            if diag.direct_url == 0 && diag.cipher_url == 0 && (diag.sabr_only > 0 || diag.adaptive > 0) {
                mark_webview_payload_sabr_only(clean_vid, slot.slot_seq);
                info!(
                    "WebView playerResponse is SABR-only (0 direct/cipher URLs; adaptive={}, direct_url={}, cipher_url={}, sabr_only={}, drm={}); skipping libqjs for {} in {}ms",
                    diag.adaptive,
                    diag.direct_url,
                    diag.cipher_url,
                    diag.sabr_only,
                    diag.drm_skipped,
                    clean_vid,
                    started.elapsed().as_millis()
                );
            } else {
                warn!(
                    "Rust WebView-Direct (libqjs) REJECTED candidates for {} in {}ms (pot={}, has_player_js={}, adaptive={}, direct_url={}, cipher_url={}, sabr_only={}, drm={}): {}",
                    clean_vid,
                    started.elapsed().as_millis(),
                    has_pot,
                    slot.player_js_url.is_some(),
                    diag.adaptive,
                    diag.direct_url,
                    diag.cipher_url,
                    diag.sabr_only,
                    diag.drm_skipped,
                    err
                );
            }
            return Err(err);
        }
    };
    meta.extractor = WEBVIEW_DIRECT_EXTRACTOR_NAME.to_string();

    if diag.direct_url == 0 && diag.cipher_url == 0 {
        mark_webview_payload_sabr_only(clean_vid, slot.slot_seq);
        info!(
            "WebView playerResponse is SABR-only (0 direct/cipher URLs; adaptive={}, direct_url=0, cipher_url=0, sabr_only={}); skipping libqjs for {} in {}ms",
            diag.adaptive,
            diag.sabr_only,
            clean_vid,
            started.elapsed().as_millis()
        );
        return Err(InnerTubeError::NoDirectFormats {
            client: WEBVIEW_DIRECT_PROFILE.client_name,
        });
    }

    let mut qjs_stats = QjsFinalizeStats::default();
    let (mut raw_formats, direct_count) = match finalize_candidates_with_qjs_hint(
        client,
        clean_vid,
        &WEBVIEW_DIRECT_PROFILE,
        &session,
        candidates,
        slot.player_js_url.as_deref(),
        &mut qjs_stats,
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            if diag.direct_url == 0 && diag.cipher_url == 0 {
                mark_webview_payload_sabr_only(clean_vid, slot.slot_seq);
                info!(
                    "WebView playerResponse is SABR-only (0 direct/cipher URLs; adaptive={}, direct_url={}, cipher_url={}, sabr_only={}, qjs_solved={}); skipping libqjs for {} in {}ms",
                    diag.adaptive,
                    diag.direct_url,
                    diag.cipher_url,
                    diag.sabr_only,
                    qjs_stats.qjs_solved,
                    clean_vid,
                    started.elapsed().as_millis()
                );
            } else {
                warn!(
                    "Rust WebView-Direct (libqjs) decipher failed for {} in {}ms (pot={}, has_player_js={}, adaptive={}, direct_url={}, cipher_url={}, sabr_only={}, qjs_solved={}, qjs_err={:?}): {}",
                    clean_vid,
                    started.elapsed().as_millis(),
                    has_pot,
                    slot.player_js_url.is_some(),
                    diag.adaptive,
                    diag.direct_url,
                    diag.cipher_url,
                    diag.sabr_only,
                    qjs_stats.qjs_solved,
                    qjs_stats.qjs_err,
                    err
                );
            }
            return Err(err);
        }
    };

    if qjs_stats.n_unsolved_kept > 0 {
        if let Some(ref ph) = qjs_stats.player_hash {
            let has_bundle = has_oneforall_ejs_bundle(ph) || has_oneforall_ejs_n_override(ph);
            if !has_bundle {
                record_player_n_unsolved_403(ph);
            }
            info!(
                "Rust WebView-Direct (libqjs) fast-failing preflight for {} in 0ms (player={} n_unsolved_kept={}, has_bundle={}); handing off to yt-dlp",
                clean_vid, ph, qjs_stats.n_unsolved_kept, has_bundle
            );
        } else {
            info!(
                "Rust WebView-Direct (libqjs) fast-failing preflight for {} in 0ms (n_unsolved_kept={}); handing off to yt-dlp",
                clean_vid, qjs_stats.n_unsolved_kept
            );
        }
        return Err(InnerTubeError::PreflightRejected {
            client: WEBVIEW_DIRECT_PROFILE.client_name,
            status: 403,
        });
    }

    let used_pot_url = match verify_dual_preflight(client, &WEBVIEW_DIRECT_PROFILE, &raw_formats, &session).await {
        Ok(v) => v,
        Err(err) => {
            if qjs_stats.n_unsolved_kept > 0 {
                if let InnerTubeError::PreflightRejected { status: 403, .. } = err {
                    if let Some(ref ph) = qjs_stats.player_hash {
                        record_player_n_unsolved_403(ph);
                    }
                }
            }
            return Err(err);
        }
    };
    if used_pot_url {
        for fmt in &mut raw_formats {
            fmt.url = append_pot_param_if_missing(&fmt.url, session.po_token.as_deref());
        }
    }

    let expires_at_epoch_secs = compute_cache_expiry_epoch(&raw_formats);
    match build_youtube_media_result(meta, raw_formats) {
        Ok(result) => {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            info!(
                "Rust WebView-Direct (libqjs) VERIFIED {} formats for {} (pot={}, has_player_js={}, sts={:?}) in {}ms",
                direct_count,
                clean_vid,
                has_pot,
                slot.player_js_url.is_some(),
                slot.sts,
                elapsed_ms
            );
            Ok(InnerTubeResolved {
                result,
                client_name: WEBVIEW_DIRECT_PROFILE.client_name,
                user_agent: WEBVIEW_DIRECT_PROFILE.user_agent,
                direct_format_count: direct_count,
                expires_at_epoch_secs,
                elapsed_ms,
            })
        }
        Err(detail) => Err(InnerTubeError::Parse {
            client: WEBVIEW_DIRECT_PROFILE.client_name,
            detail,
        }),
    }
}

/// Resolves direct or QuickJS-solved YouTube stream URLs in pure Rust by **racing**:
/// - `WEBVIEW_DIRECT` (`strategy=-12`) when WebView already supplied raw `streamingData`
/// - `VISIONOS`, `TV_SAMSUNG` (`TVHTML5` v5.20260707), `TVHTML5_SIMPLY`
///
/// Auto-refreshes a 30-minute cached `X-Goog-Visitor-Id` (separate cache for `TVHTML5`/`TVHTML5_SIMPLY`)
/// and a 24-hour cached player JS (`sts`).
/// Batched `libqjs.so` solves all `signatureCipher` + `n=` challenges in ONE invocation when needed.
/// Returns immediately on the **first** profile passing the hardened dual preflight gate.
pub async fn resolve_youtube_formats(
    client: &Client,
    video_id: &str,
    _webpage_url: &str,
) -> Result<InnerTubeResolved, InnerTubeError> {
    let clean_vid = video_id.trim();
    if !is_valid_youtube_id(clean_vid) {
        return Err(InnerTubeError::InvalidVideoId(clean_vid.to_string()));
    }
    let race_started = Instant::now();
    let canonical_webpage = format!("https://www.youtube.com/watch?v={clean_vid}");
    let mut session = get_youtube_session(clean_vid);
    ensure_visitor_data(client, &mut session).await;

    let cached_sts = get_cached_sts_fast();
    let has_pot = session
        .po_token
        .as_ref()
        .is_some_and(|p| !p.trim().is_empty());
    let has_sapisid_auth = has_sapisid_cookie(&session);
    let profile_order: &[&'static InnerTubeClientProfile] = if has_pot || has_sapisid_auth {
        &CLIENT_ORDER_WITH_POT_OR_AUTH
    } else {
        &CLIENT_ORDER_NO_POT
    };

    let mut join_set = JoinSet::new();
    let spawned_webview_direct = has_webview_player_payload(clean_vid);
    if spawned_webview_direct {
        let client_clone = client.clone();
        let vid_owned = clean_vid.to_string();
        join_set.spawn(async move {
            try_resolve_webview_direct(&client_clone, &vid_owned).await
        });
    }
    let active_profiles: Vec<&'static InnerTubeClientProfile> = profile_order
        .iter()
        .copied()
        .filter(|p| !is_client_in_cooldown(p.client_name))
        .collect();
    let effective_profiles: Vec<&'static InnerTubeClientProfile> = if active_profiles.is_empty() {
        vec![&TVHTML5_SIMPLY_PROFILE]
    } else {
        active_profiles
    };
    for profile in effective_profiles.iter().copied() {
        let client_clone = client.clone();
        let vid_owned = clean_vid.to_string();
        let webpage_owned = canonical_webpage.clone();
        let session_clone = session.clone();
        join_set.spawn(async move {
            resolve_single_client_profile(
                client_clone,
                profile,
                vid_owned,
                webpage_owned,
                session_clone,
                has_pot,
                cached_sts,
            )
            .await
        });
    }

    let total_clients = effective_profiles.len() + usize::from(spawned_webview_direct);
    let mut last_err = InnerTubeError::NoDirectFormats {
        client: TVHTML5_SIMPLY_PROFILE.client_name,
    };

    while let Some(join_res) = join_set.join_next().await {
        match join_res {
            Ok(Ok(mut resolved)) => {
                let winner = resolved.client_name;
                let mut av1_source: Option<&'static str> =
                    result_has_av1(&resolved.result).then_some(winner);
                // If the first winner omits AV1 (e.g. `VISIONOS`), give in-flight AV1-capable
                // clients (`TV_SAMSUNG` / `TVHTML5_SIMPLY` / `WEBVIEW_DIRECT`) up to 450ms to
                // supply direct signed AV1 formats before aborting the race.
                if !result_has_av1(&resolved.result) && !join_set.is_empty() {
                    let grace_deadline =
                        tokio::time::Instant::now() + Duration::from_millis(450);
                    loop {
                        match tokio::time::timeout_at(grace_deadline, join_set.join_next()).await {
                            Ok(Some(Ok(Ok(other)))) => {
                                let merged =
                                    merge_missing_av1_formats(&mut resolved.result, &other.result);
                                if merged > 0 {
                                    resolved.direct_format_count =
                                        resolved.direct_format_count.saturating_add(merged);
                                    if av1_source.is_none() {
                                        av1_source = Some(other.client_name);
                                    }
                                    info!(
                                        "Rust InnerTube grace-window merged {merged} direct AV1 format(s) from {} into {} (vid='{}')",
                                        other.client_name, winner, clean_vid
                                    );
                                }
                                if result_has_av1(&resolved.result) {
                                    break;
                                }
                            }
                            Ok(Some(Ok(Err(_)))) => {}
                            Ok(Some(Err(_))) => {}
                            Ok(None) | Err(_) => break,
                        }
                    }
                }
                let total_ms = race_started.elapsed().as_millis() as u64;
                join_set.abort_all();
                info!(
                    "Rust InnerTube race WON by {} in {}ms (vid='{}', formats={}, av1={}, av1_src={}, pot={}, sapisid_auth={})",
                    winner,
                    total_ms,
                    clean_vid,
                    resolved.direct_format_count,
                    result_has_av1(&resolved.result),
                    av1_source.unwrap_or("none"),
                    has_pot,
                    has_sapisid_auth
                );
                return Ok(resolved);
            }
            Ok(Err(err)) => {
                last_err = err;
            }
            Err(join_err) => {
                if !join_err.is_cancelled() {
                    warn!(
                        "Rust InnerTube race task aborted unexpectedly for {}: {}",
                        clean_vid, join_err
                    );
                }
            }
        }
    }

    warn!(
        "Rust InnerTube race exhausted all {} clients for {} in {}ms (pot={}, sapisid_auth={}): {}",
        total_clients,
        clean_vid,
        race_started.elapsed().as_millis(),
        has_pot,
        has_sapisid_auth,
        last_err
    );
    Err(last_err)
}
