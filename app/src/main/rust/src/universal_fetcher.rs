use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use log::info;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::network::{canonicalize_media_url, strip_poisoned_browser_headers};

/// Maximum number of canonical media/asset entries retained per browser tab.
const MAX_ASSETS_PER_TAB: usize = 512;

/// Maximum number of tabs retained in memory simultaneously.
const MAX_TRACKED_TABS: usize = 64;

/// Allowed non-poisoned headers preserved verbatim from WebView `shouldInterceptRequest`
/// plus per-URL `CookieManager.getCookie(assetUrl)`.
///
/// NOTE: `Origin` is preserved **ONLY** when WebView itself sent it — this module NEVER
/// fabricates an `Origin` header for `<video>` requests.
const PRESERVED_HEADER_KEYS: &[&str] = &[
    "user-agent",
    "referer",
    "cookie",
    "accept",
    "accept-language",
    "sec-ch-ua",
    "sec-ch-ua-mobile",
    "sec-ch-ua-platform",
    "sec-fetch-dest",
    "sec-fetch-mode",
    "sec-fetch-site",
    "origin",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserAssetSource {
    DomLink = 0,
    JsMediaElement = 1,
    Network = 2,
}

impl Default for BrowserAssetSource {
    fn default() -> Self {
        Self::DomLink
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetKind {
    Video,
    Hls,
    Dash,
    Audio,
    Image,
    Document,
    Other,
}

impl Default for AssetKind {
    fn default() -> Self {
        Self::Other
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchRoute {
    DirectHttp,
    HlsDash,
    YtDlpPage,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BrowserAsset {
    #[serde(default)]
    pub id: String,
    pub url: String,
    pub canonical_url: String,
    pub tab_id: String,
    #[serde(default)]
    pub kind: AssetKind,
    #[serde(default)]
    pub route: Option<FetchRoute>,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub page_url: String,
    #[serde(default)]
    pub iframe_url: String,
    #[serde(default)]
    pub source: BrowserAssetSource,
    #[serde(default)]
    pub confirmed_playable: bool,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct IngestBrowserAssetPayload {
    #[serde(default)]
    pub url: String,
    #[serde(default, alias = "mimeType")]
    pub mime_type: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default, alias = "sizeBytes", alias = "totalBytes")]
    pub size_bytes: u64,
    #[serde(default, alias = "pageUrl")]
    pub page_url: String,
    #[serde(default, alias = "iframeUrl")]
    pub iframe_url: String,
    #[serde(default)]
    pub source: Option<BrowserAssetSource>,
    #[serde(default, alias = "confirmedPlayable")]
    pub confirmed_playable: bool,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AssetLookupResult {
    pub found: bool,
    pub asset: Option<BrowserAsset>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct BrowserAssetsListResult {
    pub tab_id: String,
    pub total: usize,
    pub assets: Vec<BrowserAsset>,
}

/// Generates a deterministic short ID for a canonical URL using FNV-1a 64-bit hashing.
#[inline]
pub fn asset_id_for_canonical(canonical_url: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in canonical_url.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("uf_{hash:016x}")
}

fn asset_store() -> &'static DashMap<String, HashMap<String, BrowserAsset>> {
    static STORE: OnceLock<DashMap<String, HashMap<String, BrowserAsset>>> = OnceLock::new();
    STORE.get_or_init(DashMap::new)
}

#[inline]
fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Strictly returns `true` for ALL YouTube / GoogleVideo / ytimg hosts so the universal fetcher
/// leaves YouTube extraction and playback paths 100% untouched.
pub fn is_youtube_host(raw_url: &str) -> bool {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return false;
    }
    let parsed = match Url::parse(trimmed) {
        Ok(u) => u,
        Err(_) => {
            let lower = trimmed.to_ascii_lowercase();
            return lower.contains("youtube.com")
                || lower.contains("youtu.be")
                || lower.contains("googlevideo.com")
                || lower.contains("youtube-nocookie.com")
                || lower.contains("ytimg.com");
        }
    };
    let host = parsed
        .host_str()
        .map(|h| h.to_ascii_lowercase())
        .unwrap_or_default();
    if host.is_empty() {
        return false;
    }
    host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtu.be"
        || host.ends_with(".youtu.be")
        || host == "googlevideo.com"
        || host.ends_with(".googlevideo.com")
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com")
        || host == "ytimg.com"
        || host.ends_with(".ytimg.com")
}

/// Maps any header name to its canonical HTTP casing while restricting preserved entries to the
/// Chromium/WebView identity & anti-hotlink allowlist (never fabricating `Origin`).
fn canonical_preserved_header_name(raw_name: &str) -> Option<&'static str> {
    let lower = raw_name.trim().to_ascii_lowercase();
    if !PRESERVED_HEADER_KEYS.contains(&lower.as_str()) {
        return None;
    }
    match lower.as_str() {
        "user-agent" => Some("User-Agent"),
        "referer" => Some("Referer"),
        "cookie" => Some("Cookie"),
        "accept" => Some("Accept"),
        "accept-language" => Some("Accept-Language"),
        "sec-ch-ua" => Some("Sec-CH-UA"),
        "sec-ch-ua-mobile" => Some("Sec-CH-UA-Mobile"),
        "sec-ch-ua-platform" => Some("Sec-CH-UA-Platform"),
        "sec-fetch-dest" => Some("Sec-Fetch-Dest"),
        "sec-fetch-mode" => Some("Sec-Fetch-Mode"),
        "sec-fetch-site" => Some("Sec-Fetch-Site"),
        "origin" => Some("Origin"),
        _ => None,
    }
}

#[inline]
fn is_clean_header_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 8192
        && !value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
}

/// Case-insensitively merges `incoming` browser headers into `target`, keeping newest non-empty
/// values while **never** fabricating `Origin`. When `prefer_incoming_referer` is false, an
/// existing non-empty `Referer` is retained unless `incoming` provides a richer value.
pub fn merge_browser_headers(
    target: &mut HashMap<String, String>,
    incoming: &HashMap<String, String>,
    prefer_incoming_referer: bool,
) {
    let clean_in = strip_poisoned_browser_headers(incoming);
    for (k, v) in clean_in {
        let Some(canon_key) = canonical_preserved_header_name(&k) else {
            continue;
        };
        let trimmed_val = v.trim();
        if !is_clean_header_value(trimmed_val) {
            continue;
        }
        if canon_key == "Referer" && !prefer_incoming_referer {
            let has_existing = target
                .iter()
                .any(|(ek, ev)| ek.eq_ignore_ascii_case("referer") && !ev.trim().is_empty());
            if has_existing {
                continue;
            }
        }
        if canon_key == "Cookie" {
            let existing_cookie = target
                .iter()
                .find(|(ek, _)| ek.eq_ignore_ascii_case("cookie"))
                .map(|(_, ev)| ev.trim().to_string())
                .unwrap_or_default();
            let merged_cookie = merge_cookie_strings(&existing_cookie, trimmed_val);
            if !merged_cookie.is_empty() {
                target.retain(|ek, _| !ek.eq_ignore_ascii_case("cookie"));
                target.insert("Cookie".to_string(), merged_cookie);
            }
            continue;
        }
        target.retain(|ek, _| !ek.eq_ignore_ascii_case(canon_key));
        target.insert(canon_key.to_string(), trimmed_val.to_string());
    }
}

/// Merges two `Cookie:` header strings keeping newest values per cookie name without duplicates.
pub fn merge_cookie_strings(existing: &str, incoming: &str) -> String {
    let mut order: Vec<String> = Vec::new();
    let mut pairs: HashMap<String, String> = HashMap::new();
    for src in [existing, incoming] {
        for part in src.split(';') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((name, val)) = trimmed.split_once('=') else {
                continue;
            };
            let n = name.trim();
            let v = val.trim();
            if n.is_empty() {
                continue;
            }
            if !pairs.contains_key(n) {
                order.push(n.to_string());
            }
            pairs.insert(n.to_string(), v.to_string());
        }
    }
    let mut out = String::new();
    for (idx, name) in order.iter().enumerate() {
        if let Some(val) = pairs.get(name) {
            if idx > 0 {
                out.push_str("; ");
            }
            out.push_str(name);
            out.push('=');
            out.push_str(val);
        }
    }
    out
}

pub fn classify_asset_kind(url: &str, mime_type: &str) -> AssetKind {
    let url_l = url.to_ascii_lowercase();
    let mime_l = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let path_l = Url::parse(url)
        .ok()
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_else(|| url_l.clone());

    if mime_l.contains("mpegurl") || path_l.ends_with(".m3u8") || path_l.ends_with(".m3u") {
        AssetKind::Hls
    } else if mime_l.contains("dash+xml") || path_l.ends_with(".mpd") {
        AssetKind::Dash
    } else if mime_l.starts_with("video/")
        || path_l.ends_with(".mp4")
        || path_l.ends_with(".mkv")
        || path_l.ends_with(".webm")
        || path_l.ends_with(".mov")
        || path_l.ends_with(".avi")
        || path_l.ends_with(".m4v")
        || path_l.ends_with(".ts")
    {
        AssetKind::Video
    } else if mime_l.starts_with("audio/")
        || path_l.ends_with(".mp3")
        || path_l.ends_with(".m4a")
        || path_l.ends_with(".aac")
        || path_l.ends_with(".opus")
        || path_l.ends_with(".ogg")
        || path_l.ends_with(".flac")
        || path_l.ends_with(".wav")
    {
        AssetKind::Audio
    } else if mime_l.starts_with("image/")
        || path_l.ends_with(".jpg")
        || path_l.ends_with(".jpeg")
        || path_l.ends_with(".png")
        || path_l.ends_with(".webp")
        || path_l.ends_with(".gif")
        || path_l.ends_with(".avif")
    {
        AssetKind::Image
    } else if mime_l == "application/pdf"
        || mime_l == "application/zip"
        || mime_l.starts_with("application/x-")
        || path_l.ends_with(".pdf")
        || path_l.ends_with(".zip")
        || path_l.ends_with(".apk")
        || path_l.ends_with(".tar")
        || path_l.ends_with(".gz")
        || path_l.ends_with(".7z")
    {
        AssetKind::Document
    } else {
        AssetKind::Other
    }
}

pub fn infer_fetch_route(kind: AssetKind) -> FetchRoute {
    match kind {
        AssetKind::Hls | AssetKind::Dash => FetchRoute::HlsDash,
        _ => FetchRoute::DirectHttp,
    }
}

#[inline]
pub fn extract_host_for_log(url: &str) -> String {
    Url::parse(url.trim())
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "-".to_string())
}

/// Logs the canonical enqueue telemetry line for non-YouTube universal fetcher tasks.
pub fn log_enqueue_telemetry(
    task_id: &str,
    route: FetchRoute,
    headers: &HashMap<String, String>,
) {
    let cookie_len = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
        .map(|(_, v)| v.len())
        .unwrap_or(0);
    let ref_host = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("referer"))
        .map(|(_, v)| extract_host_for_log(v))
        .unwrap_or_else(|| "-".to_string());
    let route_name = match route {
        FetchRoute::DirectHttp => "direct_http",
        FetchRoute::HlsDash => "hls_dash",
        FetchRoute::YtDlpPage => "ytdlp_page",
    };
    info!(
        "universal_fetcher: enqueue id={} route={} hdrs={} cookie_len={} ref_host={}",
        task_id,
        route_name,
        headers.len(),
        cookie_len,
        ref_host
    );
}

fn upsert_single_asset(
    tab_map: &mut HashMap<String, BrowserAsset>,
    tab_id: &str,
    payload: IngestBrowserAssetPayload,
) -> bool {
    let raw_url = payload.url.trim();
    if raw_url.is_empty()
        || (!raw_url.starts_with("http://") && !raw_url.starts_with("https://"))
        || is_youtube_host(raw_url)
    {
        return false;
    }
    let page_url = payload.page_url.trim();
    if !page_url.is_empty() && is_youtube_host(page_url) {
        return false;
    }
    let canonical = canonicalize_media_url(raw_url);
    if canonical.is_empty() {
        return false;
    }
    let incoming_source = payload.source.unwrap_or(BrowserAssetSource::Network);
    let incoming_kind = classify_asset_kind(raw_url, &payload.mime_type);
    let now_ms = now_epoch_ms();
    let incoming_has_explicit_referer = payload
        .headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("referer") && !v.trim().is_empty());

    if let Some(existing) = tab_map.get_mut(&canonical) {
        let prev_hdrs_len = existing.headers.len();
        let prev_kind = existing.kind;
        let prev_playable = existing.confirmed_playable;
        let prev_size = existing.size_bytes;
        let prev_url_len = existing.url.len();
        let is_richer_source = incoming_source >= existing.source;
        // Prefer actual WebResourceRequest Referer over fallback page_url.
        merge_browser_headers(
            &mut existing.headers,
            &payload.headers,
            is_richer_source || incoming_has_explicit_referer,
        );
        // Only fill Referer from iframe_url / page_url if NO request Referer exists yet.
        let has_referer_now = existing
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("referer") && !v.trim().is_empty());
        if !has_referer_now {
            let fallback_ref = if !payload.iframe_url.trim().is_empty() {
                payload.iframe_url.trim()
            } else if !page_url.is_empty() {
                page_url
            } else {
                ""
            };
            if is_clean_header_value(fallback_ref)
                && (fallback_ref.starts_with("http://") || fallback_ref.starts_with("https://"))
            {
                existing
                    .headers
                    .insert("Referer".to_string(), fallback_ref.to_string());
            }
        }
        if incoming_source > existing.source {
            existing.source = incoming_source;
        }
        if payload.size_bytes > existing.size_bytes {
            existing.size_bytes = payload.size_bytes;
        }
        let mime_trimmed = payload.mime_type.trim();
        if !mime_trimmed.is_empty()
            && (existing.mime_type.is_empty()
                || existing.mime_type.eq_ignore_ascii_case("application/octet-stream")
                || is_richer_source)
        {
            existing.mime_type = mime_trimmed.to_string();
        }
        let fname_trimmed = payload.filename.trim();
        if !fname_trimmed.is_empty() && (existing.filename.is_empty() || is_richer_source) {
            existing.filename = fname_trimmed.to_string();
        }
        if !page_url.is_empty() && existing.page_url.is_empty() {
            existing.page_url = page_url.to_string();
        }
        let iframe_trimmed = payload.iframe_url.trim();
        if !iframe_trimmed.is_empty() {
            existing.iframe_url = iframe_trimmed.to_string();
        }
        if incoming_kind != AssetKind::Other
            && (existing.kind == AssetKind::Other || is_richer_source)
        {
            existing.kind = incoming_kind;
            existing.route = Some(infer_fetch_route(incoming_kind));
        }
        if payload.confirmed_playable
            || matches!(
                existing.source,
                BrowserAssetSource::Network | BrowserAssetSource::JsMediaElement
            )
        {
            existing.confirmed_playable = true;
        }
        if raw_url.len() >= existing.url.len() || is_richer_source {
            existing.url = raw_url.to_string();
        }
        existing.updated_at_ms = now_ms;
        let upgraded = existing.headers.len() > prev_hdrs_len
            || existing.kind != prev_kind
            || existing.confirmed_playable != prev_playable
            || existing.size_bytes > prev_size
            || existing.url.len() > prev_url_len;
        if upgraded {
            crate::ui_snapshot::bump_browser_assets_state_version();
        }
        return false;
    }

    if tab_map.len() >= MAX_ASSETS_PER_TAB {
        if let Some(oldest_key) = tab_map
            .iter()
            .min_by_key(|(_, a)| a.updated_at_ms)
            .map(|(k, _)| k.clone())
        {
            tab_map.remove(&oldest_key);
        }
    }

    let mut headers = HashMap::new();
    merge_browser_headers(&mut headers, &payload.headers, true);
    let has_referer_now = headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("referer") && !v.trim().is_empty());
    if !has_referer_now {
        let fallback_ref = if !payload.iframe_url.trim().is_empty() {
            payload.iframe_url.trim()
        } else {
            page_url
        };
        if is_clean_header_value(fallback_ref)
            && (fallback_ref.starts_with("http://") || fallback_ref.starts_with("https://"))
        {
            headers.insert("Referer".to_string(), fallback_ref.to_string());
        }
    }

    let confirmed_playable = payload.confirmed_playable
        || matches!(
            incoming_source,
            BrowserAssetSource::Network | BrowserAssetSource::JsMediaElement
        );
    let asset_id = asset_id_for_canonical(&canonical);
    let asset = BrowserAsset {
        id: asset_id,
        url: raw_url.to_string(),
        canonical_url: canonical.clone(),
        tab_id: tab_id.to_string(),
        kind: incoming_kind,
        route: Some(infer_fetch_route(incoming_kind)),
        mime_type: payload.mime_type.trim().to_string(),
        filename: payload.filename.trim().to_string(),
        size_bytes: payload.size_bytes,
        page_url: page_url.to_string(),
        iframe_url: payload.iframe_url.trim().to_string(),
        source: incoming_source,
        confirmed_playable,
        headers,
        updated_at_ms: now_ms,
    };
    tab_map.insert(canonical, asset);
    true
}

/// Ingests either a single JSON `IngestBrowserAssetPayload` object or a JSON array of payloads
/// for `tab_id`, immediately bypassing YouTube hosts and merging headers in place.
pub fn ingest_browser_assets_json(tab_id: &str, raw_json: &str) -> usize {
    let clean_tab = tab_id.trim();
    let trimmed = raw_json.trim();
    if clean_tab.is_empty() || trimmed.is_empty() {
        return 0;
    }

    let payloads: Vec<IngestBrowserAssetPayload> = if trimmed.starts_with('[') {
        match serde_json::from_str::<Vec<IngestBrowserAssetPayload>>(trimmed) {
            Ok(v) => v,
            Err(_) => return 0,
        }
    } else {
        match serde_json::from_str::<IngestBrowserAssetPayload>(trimmed) {
            Ok(one) => vec![one],
            Err(_) => return 0,
        }
    };
    if payloads.is_empty() {
        return 0;
    }

    let store = asset_store();
    if store.len() >= MAX_TRACKED_TABS && !store.contains_key(clean_tab) {
        if let Some(evict_key) = store
            .iter()
            .min_by_key(|entry| {
                entry
                    .value()
                    .values()
                    .map(|a| a.updated_at_ms)
                    .max()
                    .unwrap_or(0)
            })
            .map(|entry| entry.key().clone())
        {
            store.remove(&evict_key);
        }
    }

    let mut added = 0usize;
    let (total, vid_c, hls_c, img_c, doc_c) = {
        let mut entry = store.entry(clean_tab.to_string()).or_default();
        for p in payloads {
            if upsert_single_asset(entry.value_mut(), clean_tab, p) {
                added += 1;
            }
        }
        let mut vid = 0usize;
        let mut hls = 0usize;
        let mut img = 0usize;
        let mut doc = 0usize;
        for a in entry.value().values() {
            match a.kind {
                AssetKind::Video => vid += 1,
                AssetKind::Hls | AssetKind::Dash => hls += 1,
                AssetKind::Image => img += 1,
                AssetKind::Document => doc += 1,
                AssetKind::Audio | AssetKind::Other => {}
            }
        }
        (entry.value().len(), vid, hls, img, doc)
    };

    if added > 0 {
        crate::ui_snapshot::bump_browser_assets_state_version();
        info!(
            "universal_fetcher: ingested=+{} total={} (vid={} hls={} img={} doc={}) tab={}",
            added, total, vid_c, hls_c, img_c, doc_c, clean_tab
        );
    }
    total
}

/// Batch ingestion helper carrying shared `page_url` and `page_title` context from WebView's
/// 350 ms batch flusher. Strictly bypasses YouTube hosts.
pub fn ingest_browser_assets_batch(
    tab_id: &str,
    page_url: &str,
    _page_title: &str,
    raw_json: &str,
) -> usize {
    let clean_tab = tab_id.trim();
    let trimmed = raw_json.trim();
    if clean_tab.is_empty() || trimmed.is_empty() {
        return 0;
    }
    if !page_url.trim().is_empty() && is_youtube_host(page_url) {
        return 0;
    }
    let mut payloads: Vec<IngestBrowserAssetPayload> = if trimmed.starts_with('[') {
        match serde_json::from_str::<Vec<IngestBrowserAssetPayload>>(trimmed) {
            Ok(v) => v,
            Err(_) => return 0,
        }
    } else {
        match serde_json::from_str::<IngestBrowserAssetPayload>(trimmed) {
            Ok(one) => vec![one],
            Err(_) => return 0,
        }
    };
    if payloads.is_empty() {
        return 0;
    }
    let clean_page = page_url.trim();
    if !clean_page.is_empty() {
        for p in &mut payloads {
            if p.page_url.trim().is_empty() {
                p.page_url = clean_page.to_string();
            }
        }
    }
    let store = asset_store();
    if store.len() >= MAX_TRACKED_TABS && !store.contains_key(clean_tab) {
        if let Some(evict_key) = store
            .iter()
            .min_by_key(|entry| {
                entry
                    .value()
                    .values()
                    .map(|a| a.updated_at_ms)
                    .max()
                    .unwrap_or(0)
            })
            .map(|entry| entry.key().clone())
        {
            store.remove(&evict_key);
        }
    }
    let mut added = 0usize;
    let (total, vid_c, hls_c, img_c, doc_c) = {
        let mut entry = store.entry(clean_tab.to_string()).or_default();
        for p in payloads {
            if upsert_single_asset(entry.value_mut(), clean_tab, p) {
                added += 1;
            }
        }
        let mut vid = 0usize;
        let mut hls = 0usize;
        let mut img = 0usize;
        let mut doc = 0usize;
        for a in entry.value().values() {
            match a.kind {
                AssetKind::Video => vid += 1,
                AssetKind::Hls | AssetKind::Dash => hls += 1,
                AssetKind::Image => img += 1,
                AssetKind::Document => doc += 1,
                AssetKind::Audio | AssetKind::Other => {}
            }
        }
        (entry.value().len(), vid, hls, img, doc)
    };
    if added > 0 {
        crate::ui_snapshot::bump_browser_assets_state_version();
        info!(
            "universal_fetcher: ingested=+{} total={} (vid={} hls={} img={} doc={}) tab={}",
            added, total, vid_c, hls_c, img_c, doc_c, clean_tab
        );
    }
    total
}

fn kind_sort_rank(kind: AssetKind) -> u8 {
    match kind {
        AssetKind::Video => 0,
        AssetKind::Hls | AssetKind::Dash => 1,
        AssetKind::Audio => 2,
        AssetKind::Document => 3,
        AssetKind::Image => 4,
        AssetKind::Other => 5,
    }
}

/// Returns all stored non-YouTube assets for `tab_id` sorted deterministically by media priority
/// then confirmed playability, header richness, size, and recency.
pub fn snapshot_tab_assets(tab_id: &str) -> Vec<BrowserAsset> {
    let clean_tab = tab_id.trim();
    let mut assets: Vec<BrowserAsset> = asset_store()
        .get(clean_tab)
        .map(|entry| entry.value().values().cloned().collect())
        .unwrap_or_default();
    assets.sort_by(|a, b| {
        kind_sort_rank(a.kind)
            .cmp(&kind_sort_rank(b.kind))
            .then_with(|| b.confirmed_playable.cmp(&a.confirmed_playable))
            .then_with(|| b.headers.len().cmp(&a.headers.len()))
            .then_with(|| b.size_bytes.cmp(&a.size_bytes))
            .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
    });
    assets
}

/// Returns all stored non-YouTube assets for `tab_id` sorted by media priority then recency.
pub fn get_browser_assets_json(tab_id: &str) -> String {
    let clean_tab = tab_id.trim();
    let assets = snapshot_tab_assets(clean_tab);
    let result = BrowserAssetsListResult {
        tab_id: clean_tab.to_string(),
        total: assets.len(),
        assets,
    };
    serde_json::to_string(&result)
        .unwrap_or_else(|_| r#"{"tab_id":"","total":0,"assets":[]}"#.to_string())
}

/// Resolves matching stored `BrowserAsset` records for `asset_ids` inside `tab_id`.
pub fn resolve_batch_assets(tab_id: &str, asset_ids: &[String]) -> Vec<BrowserAsset> {
    let clean_tab = tab_id.trim();
    if clean_tab.is_empty() || asset_ids.is_empty() {
        return Vec::new();
    }
    let Some(entry) = asset_store().get(clean_tab) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(asset_ids.len());
    for wanted in asset_ids {
        let w = wanted.trim();
        if w.is_empty() {
            continue;
        }
        if let Some(found) = entry
            .value()
            .values()
            .find(|a| a.id == w || a.canonical_url == w || a.url == w)
        {
            out.push(found.clone());
        }
    }
    out
}

/// Clears stored universal-fetcher assets for `tab_id` on cross-page navigation.
pub fn clear_tab_assets(tab_id: &str) {
    let clean_tab = tab_id.trim();
    if !clean_tab.is_empty() && asset_store().remove(clean_tab).is_some() {
        crate::ui_snapshot::invalidate_tab_assets_cache(clean_tab);
        crate::ui_snapshot::bump_browser_assets_state_version();
    }
}

/// Looks up the richest stored `BrowserAsset` matching `url` (checking `tab_id` first, then
/// newest match across active tabs). Returns `None` for YouTube hosts.
pub fn lookup_asset(tab_id: Option<&str>, raw_url: &str) -> Option<BrowserAsset> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || is_youtube_host(trimmed) {
        return None;
    }
    let canonical = canonicalize_media_url(trimmed);
    if canonical.is_empty() {
        return None;
    }
    let store = asset_store();
    if let Some(tid) = tab_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(tab_map) = store.get(tid) {
            if let Some(found) = tab_map.get(&canonical) {
                return Some(found.clone());
            }
        }
    }
    let mut best: Option<BrowserAsset> = None;
    for entry in store.iter() {
        if let Some(candidate) = entry.value().get(&canonical) {
            let take = match best.as_ref() {
                None => true,
                Some(prev) => {
                    (candidate.source, candidate.headers.len(), candidate.updated_at_ms)
                        > (prev.source, prev.headers.len(), prev.updated_at_ms)
                }
            };
            if take {
                best = Some(candidate.clone());
            }
        }
    }
    best
}

/// Convenience helper returning `(headers, page_or_iframe_url, size_bytes, mime_type)` for
/// automatic header hydration inside `nativeEnqueueDownload`.
pub fn lookup_asset_headers(
    tab_id: Option<&str>,
    raw_url: &str,
) -> Option<(HashMap<String, String>, Option<String>, Option<u64>, Option<String>)> {
    let asset = lookup_asset(tab_id, raw_url)?;
    let fallback_page = if !asset.page_url.is_empty() {
        Some(asset.page_url.clone())
    } else if !asset.iframe_url.is_empty() {
        Some(asset.iframe_url.clone())
    } else {
        None
    };
    let size_opt = (asset.size_bytes > 0).then_some(asset.size_bytes);
    let mime_opt = (!asset.mime_type.is_empty()).then_some(asset.mime_type.clone());
    Some((asset.headers, fallback_page, size_opt, mime_opt))
}

/// Returns `true` when WebView already confirmed this non-YouTube URL loaded/played (`Network` or
/// `JsMediaElement`) so legacy unauthenticated HTTP probes skip destructive 403 tagging.
pub fn is_asset_confirmed_playable(raw_url: &str) -> bool {
    if is_youtube_host(raw_url) {
        return false;
    }
    lookup_asset(None, raw_url).is_some_and(|a| {
        a.confirmed_playable
            || matches!(
                a.source,
                BrowserAssetSource::Network | BrowserAssetSource::JsMediaElement
            )
    })
}

/// Serializes the matching `BrowserAsset` for `nativeGetBrowserAssetByUrlJson`.
pub fn get_browser_asset_by_url_json(tab_id: &str, raw_url: &str) -> String {
    let asset = lookup_asset(Some(tab_id), raw_url);
    let payload = AssetLookupResult {
        found: asset.is_some(),
        asset,
    };
    serde_json::to_string(&payload).unwrap_or_else(|_| "{\"found\":false}".to_string())
}
