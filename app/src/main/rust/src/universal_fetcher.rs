use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use log::info;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::network::{canonicalize_media_url, strip_poisoned_browser_headers};

/// Maximum number of canonical media/asset entries retained per browser tab.
const MAX_ASSETS_PER_TAB: usize = 120;

/// Maximum number of tabs retained in memory simultaneously.
const MAX_TRACKED_TABS: usize = 12;

/// Maximum length of sanitized human-readable filename stem.
const MAX_RESOLVED_FILENAME_STEM_CHARS: usize = 85;

/// Minimum width/height (px) required for an image asset to be eligible as a FAB thumbnail.
const MIN_THUMBNAIL_DIMENSION_PX: u32 = 120;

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
    pub poster_url: Option<String>,
    #[serde(default)]
    pub thumbnail_url: Option<String>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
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
    #[serde(default, alias = "assetTitle", alias = "videoTitle")]
    pub title: String,
    #[serde(default, alias = "sizeBytes", alias = "totalBytes")]
    pub size_bytes: u64,
    #[serde(default, alias = "pageUrl")]
    pub page_url: String,
    #[serde(default, alias = "pageTitle")]
    pub page_title: String,
    #[serde(default, alias = "iframeUrl")]
    pub iframe_url: String,
    #[serde(default, alias = "posterUrl")]
    pub poster_url: String,
    #[serde(default, alias = "thumbnailUrl")]
    pub thumbnail_url: String,
    #[serde(default, alias = "ogImageUrl", alias = "twitterImageUrl", alias = "ogImage")]
    pub og_image_url: String,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub source: Option<BrowserAssetSource>,
    #[serde(default, alias = "confirmedPlayable")]
    pub confirmed_playable: bool,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

#[derive(Clone, Debug, Default)]
struct TabPageMeta {
    page_url: String,
    page_title: String,
    og_image_url: Option<String>,
    updated_at_ms: u64,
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

fn tab_meta_store() -> &'static DashMap<String, TabPageMeta> {
    static STORE: OnceLock<DashMap<String, TabPageMeta>> = OnceLock::new();
    STORE.get_or_init(DashMap::new)
}

/// Validates a thumbnail/poster candidate URL (strictly `http://` or `https://`).
#[inline]
fn clean_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 {
        return None;
    }
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return None;
    }
    Some(trimmed.to_string())
}

/// Returns `true` when an image URL likely points to a favicon, tracking pixel, or UI icon.
fn is_tiny_icon_or_tracker_image(raw_url: &str, width: Option<u32>, height: Option<u32>) -> bool {
    if let (Some(w), Some(h)) = (width, height) {
        if w > 0 && h > 0 && w < MIN_THUMBNAIL_DIMENSION_PX && h < MIN_THUMBNAIL_DIMENSION_PX {
            return true;
        }
    }
    let lower = raw_url.to_ascii_lowercase();
    lower.contains("favicon")
        || lower.contains("1x1")
        || lower.contains("/pixel")
        || lower.contains("/beacon")
        || lower.contains("sprite")
        || lower.contains("apple-touch-icon")
        || lower.contains("analytics")
        || lower.contains("doubleclick")
        || lower.ends_with(".ico")
        || lower.contains(".ico?")
        || lower.ends_with(".svg")
        || lower.contains(".svg?")
}

/// Returns `true` when a filename stem is meaningless/generic (e.g., `file`, `video`, `stream`,
/// `master`, `index`, `720p`, or a pure hex/alphanumeric hash >= 16 chars).
pub fn is_generic_filename_stem(raw_stem: &str) -> bool {
    let s = raw_stem.trim().trim_matches(|c: char| c == '.' || c == '_' || c == '-');
    if s.is_empty() {
        return true;
    }
    let lower = s.to_ascii_lowercase();
    const GENERIC_STEMS: &[&str] = &[
        "file",
        "video",
        "stream",
        "media",
        "play",
        "playback",
        "index",
        "master",
        "playlist",
        "chunklist",
        "manifest",
        "download",
        "get",
        "watch",
        "v",
        "vid",
        "clip",
        "source",
        "output",
        "default",
        "load",
        "bin",
        "tmp",
        "part",
        "dat",
        "720p",
        "1080p",
        "1440p",
        "2160p",
        "480p",
        "360p",
        "240p",
        "4k",
        "2k",
        "hd",
        "sd",
        "fhd",
        "uhd",
        "hls",
        "dash",
    ];
    if GENERIC_STEMS.contains(&lower.as_str()) {
        return true;
    }
    // Pure digits or resolution tokens like `1080` or `360_001`
    if lower.chars().all(|c| c.is_ascii_digit() || c == '_' || c == '-') {
        return true;
    }
    // Long pure hex or unbroken alphanumeric hash (`len >= 16`, no spaces or natural words).
    if lower.len() >= 16 && !lower.contains(' ') {
        let is_unbroken_alnum = lower
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if is_unbroken_alnum {
            let hex_digits = lower
                .chars()
                .filter(|c| c.is_ascii_hexdigit())
                .count();
            let digit_count = lower.chars().filter(|c| c.is_ascii_digit()).count();
            let has_separator = lower.contains('-') || lower.contains('_');
            if hex_digits * 10 >= lower.len() * 8
                || (!has_separator && digit_count >= 4)
                || (digit_count * 10 >= lower.len() * 4 && lower.len() >= 20)
            {
                return true;
            }
        }
    }
    false
}

/// Strips illegal filesystem characters, control chars, and common site/player title suffixes
/// (e.g. ` - Watch Online`, ` | ExampleSite`, ` - Free ...`), capped at `max_chars`.
fn clean_title_stem(raw: &str, max_chars: usize) -> String {
    let mut s = raw
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                ' '
            } else {
                c
            }
        })
        .collect::<String>();
    // Collapse whitespace.
    s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = s.to_ascii_lowercase();
    const STRIP_SUFFIXES: &[&str] = &[
        " - watch online",
        " | watch online",
        " - watch free",
        " - free online",
        " - full video",
        " - hd video",
        " - online player",
        " - video player",
        " - stream online",
    ];
    for suf in STRIP_SUFFIXES {
        if let Some(idx) = lower.rfind(suf) {
            if idx >= 6 {
                s.truncate(idx);
                break;
            }
        }
    }
    // Strip trailing ` | SiteName` when the left side is already meaningful (>= 10 chars).
    if let Some((left, right)) = s.rsplit_once(" | ") {
        if left.chars().count() >= 10 && right.chars().count() <= 32 {
            s = left.trim().to_string();
        }
    }
    // Strip trailing ` - Free ...` when the left side is already meaningful (>= 10 chars).
    let low_after = s.to_ascii_lowercase();
    if let Some(idx) = low_after.rfind(" - free ") {
        if idx >= 10 {
            s.truncate(idx);
        }
    }
    let trimmed = s
        .trim()
        .trim_matches(|c: char| c == '.' || c == '-' || c == '_' || c == ' ');
    let total_chars = trimmed.chars().count();
    let out: String = if total_chars <= max_chars {
        trimmed.to_string()
    } else {
        let mut chars = trimmed.chars();
        let prefix: String = chars.by_ref().take(max_chars).collect();
        let next_char = chars.next();
        let at_word_boundary = next_char.is_none()
            || next_char.is_some_and(|c| c.is_ascii_whitespace() || c == '-' || c == '_');
        if at_word_boundary {
            prefix
        } else {
            // Trim back cleanly to the last ASCII whitespace / '-' / '_' boundary when stem stays >= 32 chars.
            let min_stem_chars = 32usize.min(max_chars);
            let last_boundary_byte = prefix
                .char_indices()
                .rev()
                .find(|(_, c)| c.is_ascii_whitespace() || *c == '-' || *c == '_')
                .map(|(idx, _)| idx);
            if let Some(byte_idx) = last_boundary_byte {
                let candidate = &prefix[..byte_idx];
                if candidate.trim_end().chars().count() >= min_stem_chars {
                    candidate.to_string()
                } else {
                    prefix
                }
            } else {
                prefix
            }
        }
    };
    out.trim()
        .trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, '.' | '-' | '_' | ',' | ';' | ':' | '(' | '[')
        })
        .trim()
        .to_string()
}

fn extension_from_mime_or_url(url: &str, mime_type: &str) -> &'static str {
    let mime_base = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match mime_base.as_str() {
        "video/mp4" | "video/x-m4v" => return "mp4",
        "video/webm" => return "webm",
        "video/x-matroska" | "video/mkv" => return "mkv",
        "video/quicktime" => return "mov",
        "video/x-msvideo" => return "avi",
        "video/mp2t" => return "ts",
        "application/vnd.apple.mpegurl" | "application/x-mpegurl" => return "m3u8",
        "application/dash+xml" => return "mpd",
        "audio/mpeg" => return "mp3",
        "audio/mp4" | "audio/x-m4a" => return "m4a",
        "audio/aac" => return "aac",
        "audio/opus" => return "opus",
        "audio/ogg" => return "ogg",
        "audio/flac" => return "flac",
        "audio/wav" => return "wav",
        "image/jpeg" | "image/jpg" => return "jpg",
        "image/png" => return "png",
        "image/webp" => return "webp",
        "image/gif" => return "gif",
        "image/avif" => return "avif",
        "application/pdf" => return "pdf",
        "application/zip" => return "zip",
        "application/vnd.android.package-archive" => return "apk",
        _ => {}
    }
    let path_l = Url::parse(url)
        .ok()
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_else(|| {
            url.split('?')
                .next()
                .unwrap_or(url)
                .to_ascii_lowercase()
        });
    for ext in [
        "mp4", "m4v", "webm", "mkv", "mov", "avi", "m3u8", "mpd", "ts", "mp3", "m4a", "aac",
        "opus", "ogg", "flac", "wav", "jpg", "jpeg", "png", "webp", "gif", "avif", "pdf", "zip",
        "apk", "tar", "gz", "7z",
    ] {
        let suffix = format!(".{ext}");
        if path_l.ends_with(&suffix) {
            return ext;
        }
    }
    ""
}

fn split_stem_and_ext(name: &str) -> (&str, &str) {
    let trimmed = name.trim();
    if let Some((stem, ext)) = trimmed.rsplit_once('.') {
        if !ext.is_empty() && ext.len() <= 6 && ext.chars().all(|c| c.is_ascii_alphanumeric()) {
            return (stem, ext);
        }
    }
    (trimmed, "")
}

/// Resolves the best human-readable filename for any non-YouTube asset.
/// When the URL basename stem is generic (`file.mp4`, `stream`, `master`, hex hash, etc.),
/// falls back in order: `content_disposition_name` -> `asset_title` -> cleaned `page_title` ->
/// URL stem -> `"media"`, appends the verified extension, and deduplicates `Title (1).ext` when
/// `dest_dir` is provided.
pub fn resolve_best_filename(
    url: &str,
    content_disposition_name: Option<&str>,
    asset_title: Option<&str>,
    page_title: Option<&str>,
    mime_type: &str,
    dest_dir: Option<&str>,
) -> String {
    let url_tail = Url::parse(url)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut s| s.next_back())
                .map(|seg| percent_decode_simple(seg))
        })
        .unwrap_or_else(|| {
            url.split('?')
                .next()
                .unwrap_or(url)
                .rsplit('/')
                .next()
                .unwrap_or("")
                .to_string()
        });
    let (url_stem, url_ext) = split_stem_and_ext(&url_tail);
    let verified_ext = {
        let e = extension_from_mime_or_url(url, mime_type);
        if !e.is_empty() {
            e.to_string()
        } else if !url_ext.is_empty() {
            url_ext.to_ascii_lowercase()
        } else {
            String::new()
        }
    };

    let chosen_stem = (|| {
        // 1. Non-generic Content-Disposition filename
        if let Some(cd) = content_disposition_name.map(str::trim).filter(|s| !s.is_empty()) {
            let (cd_stem, _) = split_stem_and_ext(cd);
            let cleaned = clean_title_stem(cd_stem, MAX_RESOLVED_FILENAME_STEM_CHARS);
            if !cleaned.is_empty() && !is_generic_filename_stem(&cleaned) {
                return cleaned;
            }
        }
        // 2. Non-generic URL basename (only when clearly human-readable)
        let url_cleaned = clean_title_stem(url_stem, MAX_RESOLVED_FILENAME_STEM_CHARS);
        let url_is_generic = url_cleaned.is_empty() || is_generic_filename_stem(&url_cleaned);
        if !url_is_generic {
            return url_cleaned;
        }
        // 3. Asset title / <video title> / aria-label
        if let Some(at) = asset_title.map(str::trim).filter(|s| !s.is_empty()) {
            let (at_stem, _) = split_stem_and_ext(at);
            let cleaned = clean_title_stem(at_stem, MAX_RESOLVED_FILENAME_STEM_CHARS);
            if !cleaned.is_empty() && !is_generic_filename_stem(&cleaned) {
                return cleaned;
            }
        }
        // 4. Cleaned page_title
        if let Some(pt) = page_title.map(str::trim).filter(|s| !s.is_empty()) {
            let cleaned = clean_title_stem(pt, MAX_RESOLVED_FILENAME_STEM_CHARS);
            if !cleaned.is_empty() && !is_generic_filename_stem(&cleaned) {
                return cleaned;
            }
        }
        if !url_cleaned.is_empty() {
            url_cleaned
        } else {
            "media".to_string()
        }
    })();

    let base_name = if verified_ext.is_empty() {
        chosen_stem.clone()
    } else {
        format!("{chosen_stem}.{verified_ext}")
    };

    if let Some(dir) = dest_dir.map(str::trim).filter(|s| !s.is_empty()) {
        let dir_path = std::path::Path::new(dir);
        if !dir_path.join(&base_name).exists() {
            return base_name;
        }
        for idx in 1..=999u32 {
            let candidate = if verified_ext.is_empty() {
                format!("{chosen_stem} ({idx})")
            } else {
                format!("{chosen_stem} ({idx}).{verified_ext}")
            };
            if !dir_path.join(&candidate).exists() {
                return candidate;
            }
        }
    }
    base_name
}

fn percent_decode_simple(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Lightweight helper returning the Maglev-style thumbnail for a YouTube tab URL without
/// running `universal_fetcher` ingestion on any YouTube host.
pub fn youtube_fab_thumbnail_url(page_url: &str) -> Option<String> {
    if !is_youtube_host(page_url) {
        return None;
    }
    let vid = crate::media_fetcher::extract_youtube_video_id(page_url)?;
    if vid.is_empty() {
        return None;
    }
    Some(format!("https://i.ytimg.com/vi/{vid}/mqdefault.jpg"))
}

fn update_tab_page_meta(tab_id: &str, page_url: &str, page_title: &str, og_image_url: &str) {
    let clean_tab = tab_id.trim();
    if clean_tab.is_empty() {
        return;
    }
    let meta_store = tab_meta_store();
    if meta_store.len() >= MAX_TRACKED_TABS && !meta_store.contains_key(clean_tab) {
        if let Some(evict) = meta_store
            .iter()
            .min_by_key(|e| e.value().updated_at_ms)
            .map(|e| e.key().clone())
        {
            meta_store.remove(&evict);
        }
    }
    let now_ms = now_epoch_ms();
    let mut entry = meta_store.entry(clean_tab.to_string()).or_default();
    let pu = page_url.trim();
    if !pu.is_empty() {
        entry.page_url = pu.to_string();
    }
    let pt = page_title.trim();
    if !pt.is_empty() {
        entry.page_title = pt.to_string();
    }
    if let Some(og) = clean_http_url(og_image_url) {
        if !is_tiny_icon_or_tracker_image(&og, None, None) {
            entry.og_image_url = Some(og);
        }
    }
    entry.updated_at_ms = now_ms;
}

pub fn get_tab_page_meta(tab_id: &str) -> Option<(String, String, Option<String>)> {
    tab_meta_store()
        .get(tab_id.trim())
        .map(|e| (e.page_url.clone(), e.page_title.clone(), e.og_image_url.clone()))
}

/// Computes the Maglev-style Browser FAB thumbnail URL natively for `tab_id`:
/// 1) Playing/detected video's `poster_url`
/// 2) Page's `og:image` / `twitter:image`
/// 3) Largest captured `Image` asset (ignoring icons/favicons/pixels `< 120 px`)
/// 4) YouTube tabs: `https://i.ytimg.com/vi/<vid>/mqdefault.jpg`.
pub fn compute_tab_fab_thumbnail_url(tab_id: &str) -> Option<String> {
    let clean_tab = tab_id.trim();
    if clean_tab.is_empty() {
        return None;
    }
    let meta = tab_meta_store().get(clean_tab).map(|m| m.clone());
    if let Some(ref m) = meta {
        if is_youtube_host(&m.page_url) {
            return youtube_fab_thumbnail_url(&m.page_url);
        }
    }
    if let Some(entry) = asset_store().get(clean_tab) {
        let map = entry.value();
        // 1. Video/HLS/DASH poster_url (preferring confirmed playable & newest).
        if let Some(poster) = map
            .values()
            .filter(|a| matches!(a.kind, AssetKind::Video | AssetKind::Hls | AssetKind::Dash))
            .filter_map(|a| {
                a.poster_url
                    .as_deref()
                    .and_then(clean_http_url)
                    .map(|u| (a.confirmed_playable, a.size_bytes, a.updated_at_ms, u))
            })
            .max_by_key(|(pl, sz, ts, _)| (*pl, *sz, *ts))
            .map(|(_, _, _, u)| u)
        {
            return Some(poster);
        }
        // 2. Page og:image / twitter:image.
        if let Some(og) = meta.as_ref().and_then(|m| m.og_image_url.clone()) {
            return Some(og);
        }
        // 3. Largest non-icon Image asset.
        if let Some(best_img) = map
            .values()
            .filter(|a| a.kind == AssetKind::Image)
            .filter(|a| !is_tiny_icon_or_tracker_image(&a.url, a.width, a.height))
            .max_by_key(|a| {
                let area = u64::from(a.width.unwrap_or(0)) * u64::from(a.height.unwrap_or(0));
                (area, a.size_bytes, a.updated_at_ms)
            })
            .map(|a| a.url.clone())
        {
            return Some(best_img);
        }
    } else if let Some(og) = meta.as_ref().and_then(|m| m.og_image_url.clone()) {
        return Some(og);
    }
    None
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
    if !payload.page_title.trim().is_empty()
        || !payload.og_image_url.trim().is_empty()
        || !page_url.is_empty()
    {
        update_tab_page_meta(tab_id, page_url, &payload.page_title, &payload.og_image_url);
    }
    let canonical = canonicalize_media_url(raw_url);
    if canonical.is_empty() {
        return false;
    }
    let incoming_source = payload.source.unwrap_or(BrowserAssetSource::Network);
    let incoming_kind = classify_asset_kind(raw_url, &payload.mime_type);
    let incoming_poster = clean_http_url(&payload.poster_url)
        .filter(|u| !is_tiny_icon_or_tracker_image(u, None, None));
    let incoming_thumb = clean_http_url(&payload.thumbnail_url)
        .filter(|u| !is_tiny_icon_or_tracker_image(u, None, None));
    let tab_meta = tab_meta_store().get(tab_id).map(|m| m.clone());
    let effective_page_title = if !payload.page_title.trim().is_empty() {
        Some(payload.page_title.trim().to_string())
    } else {
        tab_meta
            .as_ref()
            .map(|m| m.page_title.clone())
            .filter(|s| !s.is_empty())
    };
    let effective_asset_title = if !payload.title.trim().is_empty() {
        Some(payload.title.trim())
    } else if !payload.filename.trim().is_empty() {
        Some(payload.filename.trim())
    } else {
        None
    };
    let resolved_name = resolve_best_filename(
        raw_url,
        None,
        effective_asset_title,
        effective_page_title.as_deref(),
        &payload.mime_type,
        None,
    );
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
        let prev_thumb = existing.thumbnail_url.clone();
        let prev_name = existing.filename.clone();
        let (resolved_stem, _) = split_stem_and_ext(&resolved_name);
        let (existing_stem, _) = split_stem_and_ext(&existing.filename);
        if !resolved_name.is_empty()
            && (existing.filename.is_empty()
                || is_generic_filename_stem(existing_stem)
                || (!is_generic_filename_stem(resolved_stem) && is_richer_source))
        {
            existing.filename = resolved_name;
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
        if incoming_poster.is_some() && existing.poster_url.is_none() {
            existing.poster_url = incoming_poster.clone();
        }
        if payload.width.unwrap_or(0) > existing.width.unwrap_or(0) {
            existing.width = payload.width;
        }
        if payload.height.unwrap_or(0) > existing.height.unwrap_or(0) {
            existing.height = payload.height;
        }
        let tab_og = tab_meta.as_ref().and_then(|m| m.og_image_url.clone());
        let best_thumb = existing
            .poster_url
            .clone()
            .or(incoming_thumb)
            .or_else(|| existing.thumbnail_url.clone())
            .or_else(|| {
                if existing.kind == AssetKind::Image
                    && !is_tiny_icon_or_tracker_image(&existing.url, existing.width, existing.height)
                {
                    Some(existing.url.clone())
                } else if matches!(
                    existing.kind,
                    AssetKind::Video | AssetKind::Hls | AssetKind::Dash
                ) {
                    tab_og
                } else {
                    None
                }
            });
        existing.thumbnail_url = best_thumb;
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
            || existing.url.len() > prev_url_len
            || existing.thumbnail_url != prev_thumb
            || existing.filename != prev_name;
        if upgraded {
            crate::ui_snapshot::bump_browser_assets_state_version();
        }
        return false;
    }

    if tab_map.len() >= MAX_ASSETS_PER_TAB {
        // Evict lowest-priority oldest asset first (images/other before confirmed videos/streams).
        if let Some(evict_key) = tab_map
            .iter()
            .min_by_key(|(_, a)| {
                let keep_rank = match a.kind {
                    AssetKind::Video | AssetKind::Hls | AssetKind::Dash => 3u8,
                    AssetKind::Audio | AssetKind::Document => 2u8,
                    AssetKind::Image => 1u8,
                    AssetKind::Other => 0u8,
                };
                (keep_rank, a.confirmed_playable, a.updated_at_ms)
            })
            .map(|(k, _)| k.clone())
        {
            tab_map.remove(&evict_key);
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
    let tab_og = tab_meta.as_ref().and_then(|m| m.og_image_url.clone());
    let initial_thumb = incoming_poster
        .clone()
        .or(incoming_thumb)
        .or_else(|| {
            if incoming_kind == AssetKind::Image
                && !is_tiny_icon_or_tracker_image(raw_url, payload.width, payload.height)
            {
                Some(raw_url.to_string())
            } else if matches!(incoming_kind, AssetKind::Video | AssetKind::Hls | AssetKind::Dash) {
                tab_og
            } else {
                None
            }
        });
    let asset = BrowserAsset {
        id: asset_id,
        url: raw_url.to_string(),
        canonical_url: canonical.clone(),
        tab_id: tab_id.to_string(),
        kind: incoming_kind,
        route: Some(infer_fetch_route(incoming_kind)),
        mime_type: payload.mime_type.trim().to_string(),
        filename: resolved_name,
        size_bytes: payload.size_bytes,
        page_url: page_url.to_string(),
        iframe_url: payload.iframe_url.trim().to_string(),
        source: incoming_source,
        confirmed_playable,
        headers,
        poster_url: incoming_poster,
        thumbnail_url: initial_thumb,
        width: payload.width,
        height: payload.height,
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
    page_title: &str,
    raw_json: &str,
) -> usize {
    let clean_tab = tab_id.trim();
    let trimmed = raw_json.trim();
    if clean_tab.is_empty() || trimmed.is_empty() {
        return 0;
    }
    if !page_url.trim().is_empty() && is_youtube_host(page_url) {
        update_tab_page_meta(clean_tab, page_url, page_title, "");
        return 0;
    }
    update_tab_page_meta(clean_tab, page_url, page_title, "");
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
    let clean_title = page_title.trim();
    for p in &mut payloads {
        if !clean_page.is_empty() && p.page_url.trim().is_empty() {
            p.page_url = clean_page.to_string();
        }
        if !clean_title.is_empty() && p.page_title.trim().is_empty() {
            p.page_title = clean_title.to_string();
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
    if !clean_tab.is_empty() {
        tab_meta_store().remove(clean_tab);
        if asset_store().remove(clean_tab).is_some() {
            crate::ui_snapshot::invalidate_tab_assets_cache(clean_tab);
            crate::ui_snapshot::bump_browser_assets_state_version();
        }
    }
}

/// Trims stale background tabs and low-priority image assets according to Android `onTrimMemory`.
pub fn trim_memory(level: i32, active_tab_id: Option<&str>) -> usize {
    let store = asset_store();
    let meta = tab_meta_store();
    let active = active_tab_id.map(str::trim).filter(|s| !s.is_empty());
    let mut freed = 0usize;

    // Android ComponentCallbacks2 levels:
    // TRIM_MEMORY_RUNNING_LOW = 10, TRIM_MEMORY_UI_HIDDEN = 20,
    // TRIM_MEMORY_BACKGROUND = 40, TRIM_MEMORY_MODERATE = 60, TRIM_MEMORY_COMPLETE = 80.
    if level >= 20 {
        let keys_to_drop: Vec<String> = store
            .iter()
            .filter(|e| active.is_none_or(|a| e.key() != a))
            .map(|e| e.key().clone())
            .collect();
        for k in keys_to_drop {
            if let Some((_, removed)) = store.remove(&k) {
                freed += removed.len();
            }
            meta.remove(&k);
            crate::ui_snapshot::invalidate_tab_assets_cache(&k);
        }
    } else if store.len() > MAX_TRACKED_TABS / 2 {
        let mut tabs: Vec<(String, u64)> = store
            .iter()
            .filter(|e| active.is_none_or(|a| e.key() != a))
            .map(|e| {
                let ts = e.value().values().map(|a| a.updated_at_ms).max().unwrap_or(0);
                (e.key().clone(), ts)
            })
            .collect();
        tabs.sort_by_key(|(_, ts)| *ts);
        let drop_count = store.len().saturating_sub(MAX_TRACKED_TABS / 2);
        for (k, _) in tabs.into_iter().take(drop_count) {
            if let Some((_, removed)) = store.remove(&k) {
                freed += removed.len();
            }
            meta.remove(&k);
            crate::ui_snapshot::invalidate_tab_assets_cache(&k);
        }
    }

    if level >= 10 {
        let image_cap = if level >= 60 { 8usize } else { 24usize };
        for mut entry in store.iter_mut() {
            let map = entry.value_mut();
            let mut images: Vec<(String, u64)> = map
                .iter()
                .filter(|(_, a)| a.kind == AssetKind::Image)
                .map(|(k, a)| (k.clone(), a.updated_at_ms))
                .collect();
            if images.len() > image_cap {
                images.sort_by_key(|(_, ts)| *ts);
                let to_remove = images.len() - image_cap;
                for (k, _) in images.into_iter().take(to_remove) {
                    if map.remove(&k).is_some() {
                        freed += 1;
                    }
                }
            }
        }
    }

    if freed > 0 {
        crate::ui_snapshot::bump_browser_assets_state_version();
    }
    freed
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
