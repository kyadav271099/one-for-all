use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use parking_lot::RwLock;
use serde::Serialize;

use crate::models::{DownloadProtocol, DownloadStatus, DownloadTask, PendingMuxStatus};
use crate::universal_fetcher::{self, AssetKind, BrowserAsset};
use crate::ENGINE;

/// Minimum interval (ms) between coalesced byte/speed/ETA version bumps across ALL
/// concurrent 1..32 worker tasks. Prevents 16 parallel workers from flooding UI snapshots.
pub const TELEMETRY_COALESCE_WINDOW_MS: u64 = 120;

/// Maximum number of `(tab_id, category, include_blocked)` JSON cache entries retained.
const MAX_TAB_ASSET_CACHE_ENTRIES: usize = 32;

/// Lock-free monotonic version counter dedicated to `universal_fetcher` browser assets.
/// Incremented ONLY when an asset is inserted, upgraded, or a tab's assets are cleared.
pub static BROWSER_ASSETS_STATE_VERSION: AtomicU64 = AtomicU64::new(1);

/// Last monotonic timestamp (ms since process boot) when a coalesced telemetry version bump
/// was emitted for downloads progress/speed/ETA.
static LAST_TELEMETRY_BUMP_MS: AtomicU64 = AtomicU64::new(0);

/// Single-source-of-truth monotonic downloads version alias backed by `jni_bridge::DOWNLOADS_VERSION`.
#[inline]
pub fn downloads_state_version() -> u64 {
    crate::jni_bridge::current_state_version()
}

/// Immediate structural/status version bump (task added/removed/paused/resumed/muxing/completed/failed).
#[inline]
pub fn bump_downloads_state_version() -> u64 {
    crate::jni_bridge::bump_state_version()
}

/// Coalesced byte/speed/ETA telemetry version bump. Uses a lock-free CAS gate so parallel workers
/// bump `DOWNLOADS_STATE_VERSION` at most once every `TELEMETRY_COALESCE_WINDOW_MS` (120 ms).
/// Returns `true` when the version actually incremented, `false` when coalesced away.
#[inline]
pub fn bump_downloads_telemetry_version_coalesced() -> bool {
    let now_ms = monotonic_ms();
    let prev = LAST_TELEMETRY_BUMP_MS.load(Ordering::Relaxed);
    if prev != 0 && now_ms.saturating_sub(prev) < TELEMETRY_COALESCE_WINDOW_MS {
        return false;
    }
    if LAST_TELEMETRY_BUMP_MS
        .compare_exchange(prev, now_ms, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
        crate::jni_bridge::bump_state_version();
        true
    } else {
        false
    }
}

#[inline]
pub fn browser_assets_state_version() -> u64 {
    BROWSER_ASSETS_STATE_VERSION.load(Ordering::Acquire)
}

#[inline]
pub fn bump_browser_assets_state_version() -> u64 {
    BROWSER_ASSETS_STATE_VERSION
        .fetch_add(1, Ordering::Release)
        .wrapping_add(1)
}

#[inline]
fn monotonic_ms() -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    let origin = ORIGIN.get_or_init(Instant::now);
    origin.elapsed().as_millis().min(u64::MAX as u128) as u64
}

// ============================================================================
// Pre-Computed Display Formatting (Zero Kotlin Allocation / Formatting)
// ============================================================================

/// Formats byte counts compactly (`"0 B"`, `"420 KB"`, `"18.5 MB"`, `"2.34 GB"`).
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MIB {
        format!("{:.0} KB", b / KIB)
    } else if b < GIB {
        format!("{:.1} MB", b / MIB)
    } else if b < TIB {
        format!("{:.2} GB", b / GIB)
    } else {
        format!("{:.2} TB", b / TIB)
    }
}

/// Formats transfer speed (`"12.4 MB/s"`, `"840 KB/s"`, `"—"` when zero).
pub fn format_speed_bps(speed_bps: u64) -> String {
    if speed_bps == 0 {
        "—".to_string()
    } else {
        format!("{}/s", format_bytes(speed_bps))
    }
}

/// Formats ETA seconds compactly (`"14s"`, `"2m 08s"`, `"1h 15m"`, `"—"` when unknown).
pub fn format_eta(eta_seconds: Option<u64>) -> String {
    let Some(secs) = eta_seconds else {
        return "—".to_string();
    };
    if secs == 0 || secs > 86_400 * 7 {
        return "—".to_string();
    }
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        let hrs = secs / 3600;
        let mins = (secs % 3600) / 60;
        format!("{hrs}h {:02}m", mins)
    }
}

/// Formats progress byte ratio (`"42.1 MB / 120.0 MB"`, `"18.5 MB"`, `"Calculating…"`).
pub fn format_size_progress(downloaded: u64, total: u64, status: DownloadStatus) -> String {
    if status == DownloadStatus::Completed {
        let size = total.max(downloaded);
        return if size > 0 {
            format_bytes(size)
        } else {
            "—".to_string()
        };
    }
    if total > 0 {
        format!("{} / {}", format_bytes(downloaded.min(total)), format_bytes(total))
    } else if downloaded > 0 {
        format_bytes(downloaded)
    } else {
        "Calculating…".to_string()
    }
}

/// Computes a NaN-safe clamped progress fraction strictly inside `0.0..=1.0`.
#[inline]
pub fn compute_progress_fraction(downloaded: u64, total: u64, status: DownloadStatus) -> f32 {
    if status == DownloadStatus::Completed {
        return 1.0;
    }
    if total == 0 {
        return 0.0;
    }
    let ratio = (downloaded as f64) / (total as f64);
    if !ratio.is_finite() {
        return 0.0;
    }
    ratio.clamp(0.0, 1.0) as f32
}

#[inline]
fn is_task_muxing(task: &DownloadTask) -> bool {
    task.pending_mux
        .as_ref()
        .map(|pm| matches!(pm.status, PendingMuxStatus::Pending | PendingMuxStatus::Muxing))
        .unwrap_or(false)
}

#[inline]
fn is_task_queued(task: &DownloadTask) -> bool {
    task.status == DownloadStatus::Downloading
        && !is_task_muxing(task)
        && task.active_connections == 0
        && task.speed_bps == 0
        && task.downloaded_bytes == 0
}

#[inline]
fn status_badge_label(task: &DownloadTask) -> &'static str {
    if is_task_muxing(task) {
        return "Muxing";
    }
    if is_task_queued(task) {
        return "Queued";
    }
    match task.status {
        DownloadStatus::Downloading => "Downloading",
        DownloadStatus::Verifying => "Verifying",
        DownloadStatus::Paused => "Paused",
        DownloadStatus::Failed => "Failed",
        DownloadStatus::Completed => "Completed",
    }
}

/// Deterministic UI sort rank:
/// `0` = Active / Muxing / Verifying, `1` = Queued, `2` = Paused, `3` = Failed, `4` = Completed.
#[inline]
fn task_sort_rank(task: &DownloadTask) -> u8 {
    if is_task_muxing(task) || task.status == DownloadStatus::Verifying {
        return 0;
    }
    match task.status {
        DownloadStatus::Downloading => {
            if is_task_queued(task) {
                1
            } else {
                0
            }
        }
        DownloadStatus::Verifying => 0,
        DownloadStatus::Paused => 2,
        DownloadStatus::Failed => 3,
        DownloadStatus::Completed => 4,
    }
}

#[inline]
fn protocol_label(proto: DownloadProtocol) -> &'static str {
    match proto {
        DownloadProtocol::Http => "http",
        DownloadProtocol::Hls => "hls",
        DownloadProtocol::YouTube => "youtube",
        DownloadProtocol::Torrent => "torrent",
        DownloadProtocol::Aria2 => "aria2",
        DownloadProtocol::Ed2k => "ed2k",
    }
}

#[inline]
fn status_wire_label(status: DownloadStatus) -> &'static str {
    match status {
        DownloadStatus::Downloading => "downloading",
        DownloadStatus::Verifying => "verifying",
        DownloadStatus::Paused => "paused",
        DownloadStatus::Failed => "failed",
        DownloadStatus::Completed => "completed",
    }
}

// ============================================================================
// Downloads UI Projection Snapshot & O(1) Cached Serialization
// ============================================================================

#[derive(Clone, Debug, Serialize)]
pub struct UiTaskProjection {
    pub id: String,
    pub name: String,
    pub url: String,
    pub final_path: String,
    pub protocol: &'static str,
    pub status: &'static str,
    pub status_badge: &'static str,
    pub is_muxing: bool,
    pub total_bytes: u64,
    pub downloaded_bytes: u64,
    pub speed_bps: u64,
    pub eta_seconds: Option<u64>,
    pub progress_fraction: f32,
    pub speed_text: String,
    pub eta_text: String,
    pub size_text: String,
    pub active_connections: u16,
    pub target_connections: u16,
    pub created_at_epoch: u64,
    pub completed_at_epoch: Option<u64>,
    pub error_message: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct UiDownloadsSnapshot {
    pub version: u64,
    pub initialized: bool,
    pub active_count: u32,
    pub muxing_count: u32,
    pub total_speed_bps: u64,
    pub total_speed_text: String,
    pub quic_enabled: bool,
    pub tor_socks5h_enabled: bool,
    pub adblock_rules_loaded: u32,
    pub network_generation: u64,
    pub tasks: Vec<UiTaskProjection>,
}

struct CachedDownloadsSnapshot {
    version: u64,
    json: Arc<String>,
}

fn downloads_cache() -> &'static RwLock<CachedDownloadsSnapshot> {
    static CACHE: OnceLock<RwLock<CachedDownloadsSnapshot>> = OnceLock::new();
    CACHE.get_or_init(|| {
        RwLock::new(CachedDownloadsSnapshot {
            version: 0,
            json: Arc::new(String::from(
                r#"{"version":0,"initialized":false,"active_count":0,"muxing_count":0,"total_speed_bps":0,"total_speed_text":"—","quic_enabled":true,"tor_socks5h_enabled":false,"adblock_rules_loaded":0,"network_generation":0,"tasks":[]}"#,
            )),
        })
    })
}

/// Builds a deterministically sorted, pre-formatted downloads projection strictly in Rust.
pub fn build_downloads_projection(version: u64) -> UiDownloadsSnapshot {
    let Some(app) = ENGINE.get() else {
        return UiDownloadsSnapshot {
            version,
            initialized: false,
            active_count: 0,
            muxing_count: 0,
            total_speed_bps: 0,
            total_speed_text: "—".to_string(),
            quic_enabled: true,
            tor_socks5h_enabled: false,
            adblock_rules_loaded: 0,
            network_generation: 0,
            tasks: Vec::new(),
        };
    };

    let (active_downloads, total_speed_bps) = app.segment_engine.active_summary();
    let mut raw_tasks = app.segment_engine.snapshot_tasks();
    for task in &mut raw_tasks {
        crate::segment_engine::sanitize_task_for_json(task);
    }

    // Active/Muxing -> Queued -> Paused -> Failed -> Completed (newest-first); tie-break by task_id.
    raw_tasks.sort_by(|a, b| {
        let ra = task_sort_rank(a);
        let rb = task_sort_rank(b);
        ra.cmp(&rb)
            .then_with(|| {
                let ta = if ra == 4 {
                    a.completed_at_epoch.unwrap_or(a.created_at_epoch)
                } else {
                    a.created_at_epoch
                };
                let tb = if rb == 4 {
                    b.completed_at_epoch.unwrap_or(b.created_at_epoch)
                } else {
                    b.created_at_epoch
                };
                tb.cmp(&ta)
            })
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut muxing_count: u32 = 0;
    let mut projected = Vec::with_capacity(raw_tasks.len());
    for task in raw_tasks {
        let muxing = is_task_muxing(&task);
        if muxing {
            muxing_count = muxing_count.saturating_add(1);
        }
        let progress_fraction =
            compute_progress_fraction(task.downloaded_bytes, task.total_bytes, task.status);
        let speed_text = format_speed_bps(task.speed_bps);
        let eta_text = format_eta(task.eta_seconds);
        let size_text = format_size_progress(task.downloaded_bytes, task.total_bytes, task.status);
        let status_badge = status_badge_label(&task);
        projected.push(UiTaskProjection {
            id: task.id,
            name: task.name,
            url: task.url,
            final_path: task.final_path,
            protocol: protocol_label(task.protocol),
            status: status_wire_label(task.status),
            status_badge,
            is_muxing: muxing,
            total_bytes: task.total_bytes,
            downloaded_bytes: task.downloaded_bytes,
            speed_bps: task.speed_bps,
            eta_seconds: task.eta_seconds,
            progress_fraction,
            speed_text,
            eta_text,
            size_text,
            active_connections: task.active_connections,
            target_connections: task.target_connections,
            created_at_epoch: task.created_at_epoch,
            completed_at_epoch: task.completed_at_epoch,
            error_message: task.error_message,
        });
    }

    let safe_speed = total_speed_bps.min((i64::MAX as u64).saturating_sub(1));
    UiDownloadsSnapshot {
        version,
        initialized: true,
        active_count: active_downloads,
        muxing_count,
        total_speed_bps: safe_speed,
        total_speed_text: format_speed_bps(safe_speed),
        quic_enabled: app.network.is_quic_available(),
        tor_socks5h_enabled: app.network.is_orbot_enabled(),
        adblock_rules_loaded: app.adblock.rules_count(),
        network_generation: app.network.network_generation(),
        tasks: projected,
    }
}

/// Conditional O(1) downloads snapshot poll.
/// Returns `None` immediately with ZERO lock acquisition and ZERO allocation if
/// `currentVersion == last_version`. When changed, serves the cached `Arc<String>` JSON
/// rebuilt at most once per version bump.
pub fn get_downloads_snapshot_if_changed(last_version: i64) -> Option<Arc<String>> {
    let current = downloads_state_version();
    if last_version > 0 && current == (last_version as u64) {
        return None;
    }
    let cache = downloads_cache();
    {
        let guard = cache.read();
        if guard.version == current {
            return Some(Arc::clone(&guard.json));
        }
    }
    let projection = build_downloads_projection(current);
    let encoded = serde_json::to_string(&projection).ok()?;
    let arc_json = Arc::new(encoded);
    {
        let mut guard = cache.write();
        if guard.version < current {
            guard.version = current;
            guard.json = Arc::clone(&arc_json);
        } else if guard.version == current {
            return Some(Arc::clone(&guard.json));
        }
    }
    Some(arc_json)
}

// ============================================================================
// Universal Browser Assets Projection Snapshot & O(1) Conditional Cache
// ============================================================================

#[derive(Clone, Debug, Serialize)]
pub struct UiBrowserAssetProjection {
    pub id: String,
    pub url: String,
    pub canonical_url: String,
    pub kind: &'static str,
    pub category: &'static str,
    pub extension_badge: String,
    pub display_title: String,
    pub host_label: String,
    pub mime_type: String,
    pub filename: String,
    pub size_bytes: u64,
    pub size_text: String,
    pub page_url: String,
    pub source: &'static str,
    pub confirmed_playable: bool,
    pub header_count: usize,
    pub thumbnail_url: Option<String>,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct UiTabAssetsSnapshot {
    pub version: u64,
    pub tab_id: String,
    pub category: String,
    pub total_in_tab: usize,
    pub filtered_count: usize,
    pub fab_thumbnail_url: Option<String>,
    pub assets: Vec<UiBrowserAssetProjection>,
}

#[derive(Clone, Debug, Serialize)]
pub struct UiTabFabSummary {
    pub version: u64,
    pub count: usize,
    pub thumbnail_url: Option<String>,
}

struct CachedTabAssetsSnapshot {
    version: u64,
    json: Arc<String>,
}

type TabAssetCacheKey = (String, String, bool);

fn tab_assets_cache() -> &'static RwLock<HashMap<TabAssetCacheKey, CachedTabAssetsSnapshot>> {
    static CACHE: OnceLock<RwLock<HashMap<TabAssetCacheKey, CachedTabAssetsSnapshot>>> =
        OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

pub fn invalidate_tab_assets_cache(tab_id: &str) {
    let clean = tab_id.trim();
    if clean.is_empty() {
        return;
    }
    let mut guard = tab_assets_cache().write();
    guard.retain(|(t, _, _), _| t != clean);
}

/// Drops cached tab snapshot JSON buffers on Android `onTrimMemory`.
pub fn trim_snapshot_caches(level: i32) -> usize {
    let mut guard = tab_assets_cache().write();
    let before = guard.len();
    if level >= 20 {
        guard.clear();
        before
    } else if level >= 10 && guard.len() > 8 {
        let drop_keys: Vec<TabAssetCacheKey> =
            guard.keys().take(guard.len() - 8).cloned().collect();
        for k in drop_keys {
            guard.remove(&k);
        }
        before.saturating_sub(guard.len())
    } else {
        0
    }
}

/// Returns compact `{"version":N,"count":C,"thumbnail_url":"..."}` JSON for the Browser FAB badge.
pub fn get_tab_fab_summary(tab_id: &str) -> String {
    let clean_tab = tab_id.trim();
    let version = browser_assets_state_version();
    let count = universal_fetcher::snapshot_tab_assets(clean_tab)
        .into_iter()
        .filter(|a| !is_likely_blocked_tracker_url(&a.url))
        .count();
    let thumbnail_url = universal_fetcher::compute_tab_fab_thumbnail_url(clean_tab);
    let summary = UiTabFabSummary {
        version,
        count,
        thumbnail_url,
    };
    serde_json::to_string(&summary)
        .unwrap_or_else(|_| format!(r#"{{"version":{version},"count":0,"thumbnail_url":null}}"#))
}

#[inline]
fn asset_kind_wire(kind: AssetKind) -> &'static str {
    match kind {
        AssetKind::Video => "video",
        AssetKind::Hls => "hls",
        AssetKind::Dash => "dash",
        AssetKind::Audio => "audio",
        AssetKind::Image => "image",
        AssetKind::Document => "document",
        AssetKind::Other => "other",
    }
}

#[inline]
fn asset_source_wire(source: universal_fetcher::BrowserAssetSource) -> &'static str {
    match source {
        universal_fetcher::BrowserAssetSource::DomLink => "dom_link",
        universal_fetcher::BrowserAssetSource::JsMediaElement => "js_media_element",
        universal_fetcher::BrowserAssetSource::Network => "network",
    }
}

fn classify_asset_category(asset: &BrowserAsset) -> &'static str {
    let path = asset
        .url
        .to_ascii_lowercase()
        .split('?')
        .next()
        .unwrap_or("")
        .split('#')
        .next()
        .unwrap_or("")
        .to_string();
    let name_lower = asset.filename.to_ascii_lowercase();
    let mime_lower = asset.mime_type.to_ascii_lowercase();
    const ARCHIVE_EXTS: &[&str] = &[
        ".zip", ".rar", ".7z", ".tar", ".gz", ".xz", ".bz2", ".iso", ".apk", ".dmg", ".exe",
    ];
    if ARCHIVE_EXTS
        .iter()
        .any(|ext| path.ends_with(ext) || name_lower.ends_with(ext))
        || mime_lower.contains("zip")
        || mime_lower.contains("rar")
        || mime_lower.contains("7z")
        || mime_lower.contains("package-archive")
    {
        return "archives";
    }
    match asset.kind {
        AssetKind::Hls | AssetKind::Dash => "streams",
        AssetKind::Video => "videos",
        AssetKind::Audio => "audio",
        AssetKind::Image => "images",
        AssetKind::Document => "docs",
        AssetKind::Other => {
            if mime_lower.starts_with("video/") {
                "videos"
            } else if mime_lower.starts_with("audio/") {
                "audio"
            } else if mime_lower.starts_with("image/") {
                "images"
            } else if mime_lower.contains("mpegurl") || mime_lower.contains("dash+xml") {
                "streams"
            } else {
                "docs"
            }
        }
    }
}

fn extract_host_label(raw_url: &str) -> String {
    url::Url::parse(raw_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .map(|h| h.strip_prefix("www.").unwrap_or(&h).to_string())
        .unwrap_or_default()
}

fn build_display_title(asset: &BrowserAsset) -> String {
    if !asset.filename.trim().is_empty() {
        return asset.filename.trim().to_string();
    }
    let path_tail = asset
        .url
        .split('?')
        .next()
        .unwrap_or("")
        .split('#')
        .next()
        .unwrap_or("")
        .rsplit('/')
        .next()
        .unwrap_or("");
    if !path_tail.is_empty() {
        return path_tail.to_string();
    }
    let host = extract_host_label(&asset.url);
    if !host.is_empty() {
        host
    } else {
        "media_asset".to_string()
    }
}

fn build_extension_badge(display_title: &str, kind: AssetKind, category: &str) -> String {
    if let Some(dot) = display_title.rfind('.') {
        let ext = &display_title[dot + 1..];
        if !ext.is_empty() && ext.len() <= 6 && ext.chars().all(|c| c.is_ascii_alphanumeric()) {
            return ext.to_ascii_uppercase();
        }
    }
    match category {
        "streams" => {
            if kind == AssetKind::Dash {
                "DASH".to_string()
            } else {
                "HLS".to_string()
            }
        }
        "videos" => "VID".to_string(),
        "audio" => "AUD".to_string(),
        "images" => "IMG".to_string(),
        "archives" => "ARC".to_string(),
        _ => "FILE".to_string(),
    }
}

#[inline]
fn is_likely_blocked_tracker_url(raw_url: &str) -> bool {
    let lower = raw_url.to_ascii_lowercase();
    lower.contains("doubleclick.net")
        || lower.contains("googlesyndication")
        || lower.contains("google-analytics")
        || lower.contains("adservice.")
        || lower.contains("/beacon")
        || lower.contains("/pixel")
        || lower.contains("1x1")
}

/// Conditional O(1) browser assets projection poll scoped by `(tab_id, category, include_blocked)`.
/// Returns `None` immediately if `BROWSER_ASSETS_STATE_VERSION == last_version`.
pub fn get_tab_assets_snapshot_if_changed(
    tab_id: &str,
    category: &str,
    include_blocked: bool,
    last_version: i64,
) -> Option<Arc<String>> {
    let current = browser_assets_state_version();
    if last_version > 0 && current == (last_version as u64) {
        return None;
    }
    let clean_tab = tab_id.trim();
    let norm_cat = {
        let c = category.trim().to_ascii_lowercase();
        if c.is_empty() {
            "all".to_string()
        } else {
            c
        }
    };
    let key: TabAssetCacheKey = (clean_tab.to_string(), norm_cat.clone(), include_blocked);
    {
        let guard = tab_assets_cache().read();
        if let Some(cached) = guard.get(&key) {
            if cached.version == current {
                return Some(Arc::clone(&cached.json));
            }
        }
    }

    let raw_assets = universal_fetcher::snapshot_tab_assets(clean_tab);
    let total_in_tab = raw_assets.len();
    let mut projected = Vec::with_capacity(total_in_tab);
    for asset in raw_assets {
        if !include_blocked && is_likely_blocked_tracker_url(&asset.url) {
            continue;
        }
        let cat = classify_asset_category(&asset);
        if norm_cat != "all" && cat != norm_cat {
            continue;
        }
        let display_title = build_display_title(&asset);
        let extension_badge = build_extension_badge(&display_title, asset.kind, cat);
        let host_label = extract_host_label(&asset.url);
        let size_text = if asset.size_bytes > 0 {
            format_bytes(asset.size_bytes)
        } else {
            String::new()
        };
        projected.push(UiBrowserAssetProjection {
            id: asset.id,
            url: asset.url,
            canonical_url: asset.canonical_url,
            kind: asset_kind_wire(asset.kind),
            category: cat,
            extension_badge,
            display_title,
            host_label,
            mime_type: asset.mime_type,
            filename: asset.filename,
            size_bytes: asset.size_bytes,
            size_text,
            page_url: asset.page_url,
            source: asset_source_wire(asset.source),
            confirmed_playable: asset.confirmed_playable,
            header_count: asset.headers.len(),
            thumbnail_url: asset.thumbnail_url,
            updated_at_ms: asset.updated_at_ms,
        });
    }

    let fab_thumbnail_url = universal_fetcher::compute_tab_fab_thumbnail_url(clean_tab);
    let snap = UiTabAssetsSnapshot {
        version: current,
        tab_id: clean_tab.to_string(),
        category: norm_cat,
        total_in_tab,
        filtered_count: projected.len(),
        fab_thumbnail_url,
        assets: projected,
    };
    let encoded = serde_json::to_string(&snap).ok()?;
    let arc_json = Arc::new(encoded);
    {
        let mut guard = tab_assets_cache().write();
        if guard.len() >= MAX_TAB_ASSET_CACHE_ENTRIES && !guard.contains_key(&key) {
            if let Some(evict_key) = guard.keys().next().cloned() {
                guard.remove(&evict_key);
            }
        }
        guard.insert(
            key,
            CachedTabAssetsSnapshot {
                version: current,
                json: Arc::clone(&arc_json),
            },
        );
    }
    Some(arc_json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_helpers() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2 KB");
        assert_eq!(format_bytes(10 * 1024 * 1024), "10.0 MB");
        assert_eq!(format_speed_bps(0), "—");
        assert_eq!(format_speed_bps(2 * 1024 * 1024), "2.0 MB/s");
        assert_eq!(format_eta(None), "—");
        assert_eq!(format_eta(Some(45)), "45s");
        assert_eq!(format_eta(Some(125)), "2m 05s");
        assert_eq!(format_eta(Some(3660)), "1h 01m");
    }

    #[test]
    fn test_progress_clamping() {
        assert_eq!(compute_progress_fraction(0, 0, DownloadStatus::Downloading), 0.0);
        assert_eq!(compute_progress_fraction(50, 100, DownloadStatus::Downloading), 0.5);
        assert_eq!(compute_progress_fraction(150, 100, DownloadStatus::Downloading), 1.0);
        assert_eq!(compute_progress_fraction(0, 100, DownloadStatus::Completed), 1.0);
    }

    #[test]
    fn test_conditional_unchanged_returns_none() {
        let ver = downloads_state_version() as i64;
        assert!(get_downloads_snapshot_if_changed(ver).is_none());
        let assets_ver = browser_assets_state_version() as i64;
        assert!(get_tab_assets_snapshot_if_changed("tab_1", "all", false, assets_ver).is_none());
    }
}
