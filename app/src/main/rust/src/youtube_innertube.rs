use std::collections::HashMap;
use std::fmt;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use log::{info, warn};
use parking_lot::RwLock;
use reqwest::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE, COOKIE, ORIGIN, REFERER, USER_AGENT};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use url::Url;

use crate::media_fetcher::{
    build_youtube_media_result, is_googlevideo_url, is_sabr_or_youtube_hls_url,
    is_valid_youtube_id, parse_fps_from_note, parse_height_from_text, parse_json_f64,
    parse_json_u64, resolve_youtube_standard_tier, split_mime_and_codecs,
    strip_gvs_transient_params, MediaFetchResult, ParsedYouTubeMeta, RawYtDlpFormat,
};
use crate::models::{now_epoch_secs, DownloadProtocol};

const INNERTUBE_PLAYER_ENDPOINT: &str =
    "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const INNERTUBE_VISITOR_ID_ENDPOINT: &str =
    "https://www.youtube.com/youtubei/v1/visitor_id?prettyPrint=false";
const INNERTUBE_REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const VISITOR_ID_FETCH_TIMEOUT: Duration = Duration::from_secs(4);
const VISITOR_DATA_CACHE_TTL_SECS: u64 = 30 * 60;
const INNERTUBE_EXPIRE_SAFETY_MARGIN_SECS: u64 = 120;
const INNERTUBE_DEFAULT_TTL_SECS: u64 = 20 * 60;
const LIVE_STREAM_EXPIRE_SAFETY_MARGIN_SECS: u64 = 60;
const DEFAULT_LIVE_STREAM_UA: &str =
    "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Mobile Safari/537.36";

/// 1 MiB PO-token 403 wall preflight gate: probes 128 bytes starting at byte 1,048,576.
const PREFLIGHT_RANGE_START: u64 = 1_048_576;
const PREFLIGHT_RANGE_END: u64 = 1_048_703;
const PREFLIGHT_TIMEOUT: Duration = Duration::from_millis(2_500);
const MAX_SESSION_VIDEOS: usize = 64;
const FRESH_GLOBAL_POT_MAX_AGE_SECS: u64 = 5 * 60;
const POT_TOKEN_SIGNAL_PREFIX: &str = "pot://token/";

/// Extractor tag stored on `MediaFetchResult::extractor` for pure-Rust InnerTube direct results.
pub const INNERTUBE_EXTRACTOR_NAME: &str = "youtube-innertube";
/// Extractor tag for live signed+PO-token GVS streams captured directly from Chromium playback.
pub const LIVE_WEBVIEW_EXTRACTOR_NAME: &str = "youtube-webview-live";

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
        // Enable waiter registration BEFORE checking the store so no notify_waiters() is missed.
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
    // Decode any `%XX` percent-escapes safely without external crates or panics.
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

    let should_notify = p_tok.is_some() || v_tok.is_some();
    let mut store = session_store().write();
    if let Some(ref v) = v_tok {
        store.latest.visitor_data = Some(v.clone());
    }
    if let Some(ref p) = p_tok {
        store.latest.po_token = Some(p.clone());
        store.latest.po_token_updated_at_epoch = now;
    }
    if let Some(ref c) = c_tok {
        store.latest.cookies = Some(c.clone());
    }
    store.latest.updated_at_epoch = now;

    let clean_vid = video_id.trim();
    if is_valid_youtube_id(clean_vid) {
        evict_oldest_session_if_full(&mut store, clean_vid);
        let entry = store.by_video.entry(clean_vid.to_string()).or_default();
        if let Some(v) = v_tok {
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
    let has_pot = store.latest.po_token.is_some();
    let has_cookies = store.latest.cookies.is_some();
    drop(store);

    if should_notify {
        session_token_notify().notify_waiters();
    }
    info!(
        "Updated YouTube session tokens (vid='{}', visitor={}, pot={}, cookies={})",
        clean_vid, has_visitor, has_pot, has_cookies
    );
}

/// Captures EITHER:
/// 1. A direct `pot://token/<raw_po_token>` synthetic signal delivered immediately from
///    `POST /youtubei/v1/player` (`serviceIntegrityDimensions.poToken`) without changing JNI signatures;
/// 2. A live `googlevideo.com/videoplayback` URL directly from Chromium playback:
///    - Strips ephemeral playback params (`range`, `rn`, `rbuf`, `ump`, `srfvp`, `alr`, `cpn`)
///    - Extracts `itag`, `pot`, `clen`, `mime`, and `expire`
///    - Immediately updates `SessionTokenStore` with any non-empty `pot`
///    - Stores the clean verified GVS stream in the per-`(video_id, itag)` Live Verified Stream Cache
///
/// Always wakes any awaiting `wait_for_pot_or_session(...)` tasks whenever a `poToken` is captured
/// or a live GVS stream is cached.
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

    // Fast path: direct synthetic `pot://token/<raw_po_token>` delivery
    if let Some(raw_pot) = extract_pot_token_signal(raw_url) {
        let now = now_epoch_secs();
        let pot_len = raw_pot.len();
        let mut store = session_store().write();
        evict_oldest_session_if_full(&mut store, clean_vid);
        let prev_pot = store
            .by_video
            .get(clean_vid)
            .and_then(|e| e.po_token.clone());
        let captured_new_pot = prev_pot.as_deref() != Some(raw_pot.as_str());
        store.latest.po_token = Some(raw_pot.clone());
        store.latest.po_token_updated_at_epoch = now;
        store.latest.updated_at_epoch = now;

        let entry = store.by_video.entry(clean_vid.to_string()).or_default();
        entry.po_token = Some(raw_pot);
        entry.po_token_updated_at_epoch = now;
        entry.updated_at_epoch = now;
        drop(store);

        session_token_notify().notify_waiters();
        if captured_new_pot {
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

    // Ignore empty-itag, empty-pot SABR/UMP multiplexed endpoints without caching or log spam.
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
/// For audio tracks (`is_audio == true`), falls back to any fresh captured live audio stream
/// for the same `video_id`. For video tracks, requires an exact `itag` match so requested
/// resolution is never downgraded silently.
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
                return Some(exact.clone());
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
            .max_by_key(|item| item.content_length_bytes)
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
                write!(f, "InnerTube ({client}) returned no direct unciphered formats")
            }
            InnerTubeError::PreflightRejected { client, status } => {
                write!(
                    f,
                    "InnerTube ({client}) failed 1 MiB preflight gate (HTTP {status})"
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
}

const MWEB_PROFILE: InnerTubeClientProfile = InnerTubeClientProfile {
    client_name: "MWEB",
    client_name_id: "2",
    client_version: "2.20260301.01.00",
    android_sdk_version: None,
    device_make: "Apple",
    device_model: "iPhone",
    os_name: "iPhone",
    os_version: "18.3",
    user_agent: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_3 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Mobile/15E148 Safari/604.1",
    strategy_id: -10,
    append_pot_to_url: true,
    send_cookies: true,
    send_pot: true,
};

const ANDROID_VR_PROFILE: InnerTubeClientProfile = InnerTubeClientProfile {
    client_name: "ANDROID_VR",
    client_name_id: "28",
    client_version: "1.71.26",
    android_sdk_version: Some(34),
    device_make: "Oculus",
    device_model: "Quest 3",
    os_name: "Android",
    os_version: "14",
    user_agent: "com.google.android.apps.youtube.vr.oculus/1.71.26 (Linux; U; Android 14; eureka-user Build/UP1A.231005.007) gzip",
    strategy_id: -13,
    append_pot_to_url: false,
    send_cookies: false,
    send_pot: false,
};

const WEB_EMBEDDED_PLAYER_PROFILE: InnerTubeClientProfile = InnerTubeClientProfile {
    client_name: "WEB_EMBEDDED_PLAYER",
    client_name_id: "56",
    client_version: "1.20260301.01.00",
    android_sdk_version: None,
    device_make: "",
    device_model: "",
    os_name: "Windows",
    os_version: "10.0",
    user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Safari/537.36",
    strategy_id: -14,
    append_pot_to_url: false,
    send_cookies: false,
    send_pot: false,
};

const IOS_PROFILE: InnerTubeClientProfile = InnerTubeClientProfile {
    client_name: "IOS",
    client_name_id: "5",
    client_version: "20.10.4",
    android_sdk_version: None,
    device_make: "Apple",
    device_model: "iPhone16,2",
    os_name: "iPhone",
    os_version: "18.3.2.22D82",
    user_agent: "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
    strategy_id: -11,
    append_pot_to_url: true,
    send_cookies: true,
    send_pot: true,
};

/// Client profiles raced concurrently when a fresh WebView `poToken` is present:
/// `MWEB` (with `poToken` + cookies + `&pot=`), `ANDROID_VR`, `WEB_EMBEDDED_PLAYER`, `IOS`.
const CLIENT_ORDER_WITH_POT: [&InnerTubeClientProfile; 4] = [
    &MWEB_PROFILE,
    &ANDROID_VR_PROFILE,
    &WEB_EMBEDDED_PLAYER_PROFILE,
    &IOS_PROFILE,
];

/// Client profiles raced concurrently when `poToken` is absent:
/// `ANDROID_VR` (Oculus Quest 3, no cookies/no pot), `WEB_EMBEDDED_PLAYER` (no cookies/no pot), `IOS`.
const CLIENT_ORDER_NO_POT: [&InnerTubeClientProfile; 3] = [
    &ANDROID_VR_PROFILE,
    &WEB_EMBEDDED_PLAYER_PROFILE,
    &IOS_PROFILE,
];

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
/// minus a 120-second safety margin, defaulting to 20 minutes from now when absent.
fn compute_cache_expiry_epoch(raw_formats: &[RawYtDlpFormat]) -> u64 {
    let now = now_epoch_secs();
    let min_expire = raw_formats
        .iter()
        .filter_map(|f| extract_url_expire_epoch(&f.url))
        .min();
    match min_expire {
        Some(exp) if exp > now.saturating_add(INNERTUBE_EXPIRE_SAFETY_MARGIN_SECS) => {
            exp.saturating_sub(INNERTUBE_EXPIRE_SAFETY_MARGIN_SECS)
        }
        Some(exp) if exp > now => now.saturating_add(30).min(exp),
        _ => now.saturating_add(INNERTUBE_DEFAULT_TTL_SECS),
    }
}

fn build_request_body(
    video_id: &str,
    profile: &InnerTubeClientProfile,
    session: &YoutubeSessionTokens,
) -> Value {
    let mut client_obj = json!({
        "clientName": profile.client_name,
        "clientVersion": profile.client_version,
        "osName": profile.os_name,
        "osVersion": profile.os_version,
        "hl": "en",
        "gl": "US"
    });
    if let Some(map) = client_obj.as_object_mut() {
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

    let mut context_obj = json!({
        "client": client_obj
    });
    if profile.client_name == "WEB_EMBEDDED_PLAYER" {
        if let Some(ctx_map) = context_obj.as_object_mut() {
            ctx_map.insert(
                "thirdParty".to_string(),
                json!({ "embedUrl": "https://www.youtube.com/" }),
            );
        }
    }

    let mut body = json!({
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "context": context_obj
    });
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

/// Ensures `session.visitor_data` is populated using either the 30-minute in-memory cache
/// or a single lightweight POST to `/youtubei/v1/visitor_id?prettyPrint=false`.
/// Never fails hard: if the endpoint times out or rejects, callers proceed without it.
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

    let started = Instant::now();
    let payload = json!({
        "context": {
            "client": {
                "clientName": ANDROID_VR_PROFILE.client_name,
                "clientVersion": ANDROID_VR_PROFILE.client_version,
                "deviceMake": ANDROID_VR_PROFILE.device_make,
                "deviceModel": ANDROID_VR_PROFILE.device_model,
                "osName": ANDROID_VR_PROFILE.os_name,
                "osVersion": ANDROID_VR_PROFILE.os_version,
                "androidSdkVersion": ANDROID_VR_PROFILE.android_sdk_version.unwrap_or(34),
                "hl": "en",
                "gl": "US"
            }
        }
    });

    let resp = match client
        .post(INNERTUBE_VISITOR_ID_ENDPOINT)
        .timeout(VISITOR_ID_FETCH_TIMEOUT)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json")
        .header(USER_AGENT, ANDROID_VR_PROFILE.user_agent)
        .header("X-YouTube-Client-Name", ANDROID_VR_PROFILE.client_name_id)
        .header("X-YouTube-Client-Version", ANDROID_VR_PROFILE.client_version)
        .json(&payload)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            warn!(
                "Rust InnerTube visitor_id refresh returned HTTP {} in {}ms",
                r.status().as_u16(),
                started.elapsed().as_millis()
            );
            return;
        }
        Err(err) => {
            warn!(
                "Rust InnerTube visitor_id refresh failed in {}ms: {}",
                started.elapsed().as_millis(),
                err
            );
            return;
        }
    };

    let json_val: Value = match resp.json().await {
        Ok(v) => v,
        Err(err) => {
            warn!(
                "Rust InnerTube visitor_id JSON decode failed in {}ms: {}",
                started.elapsed().as_millis(),
                err
            );
            return;
        }
    };

    let fresh_vd = json_val
        .get("responseContext")
        .and_then(|rc| rc.get("visitorData"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if let Some(vd) = fresh_vd {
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
        info!(
            "Rust InnerTube refreshed visitorData (len={}) in {}ms (cached 30m)",
            vd.len(),
            started.elapsed().as_millis()
        );
        session.visitor_data = Some(vd);
    }
}

fn build_preflight_url(clean_url: &str, start: u64, end: u64) -> String {
    let sep = if clean_url.contains('?') { '&' } else { '?' };
    format!("{clean_url}{sep}range={start}-{end}&rn=3&rbuf=0")
}

/// Mandatory 1 MiB PO-token 403 preflight gate:
/// Fires ONE lightweight 128-byte GET past YouTube's 1 MiB wall (`1048576-1048703&rn=3`)
/// using the exact matching client `User-Agent` (and `Cookie` if captured).
/// Returns `Ok(())` on HTTP `200`/`206`, or `Err(InnerTubeError::PreflightRejected)` otherwise.
async fn verify_1mib_preflight(
    client: &Client,
    profile: &InnerTubeClientProfile,
    raw_formats: &[RawYtDlpFormat],
    session: &YoutubeSessionTokens,
) -> Result<(), InnerTubeError> {
    let candidate = raw_formats
        .iter()
        .find(|f| f.has_audio && !f.has_video && f.total_bytes > PREFLIGHT_RANGE_END)
        .or_else(|| {
            raw_formats
                .iter()
                .find(|f| f.has_video && !f.has_audio && f.total_bytes > PREFLIGHT_RANGE_END)
        })
        .or_else(|| raw_formats.iter().find(|f| f.total_bytes > PREFLIGHT_RANGE_END))
        .or_else(|| raw_formats.first());

    let Some(sample) = candidate else {
        return Err(InnerTubeError::NoDirectFormats {
            client: profile.client_name,
        });
    };

    let (range_start, range_end) = if sample.total_bytes > PREFLIGHT_RANGE_END {
        (PREFLIGHT_RANGE_START, PREFLIGHT_RANGE_END)
    } else {
        let end = sample.total_bytes.saturating_sub(1).min(127);
        (0, end)
    };
    let probe_url = build_preflight_url(&sample.url, range_start, range_end);
    let started = Instant::now();

    let mut req = client
        .get(&probe_url)
        .timeout(PREFLIGHT_TIMEOUT)
        .header(USER_AGENT, profile.user_agent)
        .header(ACCEPT, "*/*")
        .header(ACCEPT_ENCODING, "identity");
    if profile.send_cookies {
        if let Some(ref cookie) = session.cookies {
            req = req.header(COOKIE, cookie.as_str());
        }
    }

    match req.send().await {
        Ok(mut resp) => {
            let status = resp.status();
            let code = status.as_u16();
            let is_ok_status = status == StatusCode::OK || status == StatusCode::PARTIAL_CONTENT;
            let has_body_byte = if is_ok_status {
                match resp.chunk().await {
                    Ok(Some(chunk)) => !chunk.is_empty(),
                    Ok(None) => false,
                    Err(err) => {
                        warn!(
                            "Rust InnerTube ({}) 1 MiB preflight body read error in {}ms: {}",
                            profile.client_name,
                            started.elapsed().as_millis(),
                            err
                        );
                        false
                    }
                }
            } else {
                false
            };
            drop(resp);
            let pot_used = profile.send_pot && session.po_token.is_some();
            if is_ok_status && has_body_byte {
                info!(
                    "Rust InnerTube ({}) PASSED 1 MiB preflight gate in {}ms (formats={}, range={}-{}, HTTP {}, pot={})",
                    profile.client_name,
                    started.elapsed().as_millis(),
                    raw_formats.len(),
                    range_start,
                    range_end,
                    code,
                    pot_used
                );
                Ok(())
            } else {
                warn!(
                    "Rust InnerTube ({}) REJECTED by 1 MiB preflight gate (range={}-{}, HTTP {}, has_byte={}, pot={}) in {}ms",
                    profile.client_name,
                    range_start,
                    range_end,
                    code,
                    has_body_byte,
                    pot_used,
                    started.elapsed().as_millis()
                );
                Err(InnerTubeError::PreflightRejected {
                    client: profile.client_name,
                    status: code,
                })
            }
        }
        Err(err) => {
            warn!(
                "Rust InnerTube ({}) 1 MiB preflight network error in {}ms: {}",
                profile.client_name,
                started.elapsed().as_millis(),
                err
            );
            Err(InnerTubeError::PreflightRejected {
                client: profile.client_name,
                status: 0,
            })
        }
    }
}

fn parse_innertube_player_response(
    video_id: &str,
    canonical_webpage: &str,
    profile: &InnerTubeClientProfile,
    session: &YoutubeSessionTokens,
    root: &Value,
) -> Result<(Vec<RawYtDlpFormat>, ParsedYouTubeMeta, usize, u64), InnerTubeError> {
    let playability = root.get("playabilityStatus");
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
        return Err(InnerTubeError::NonOkPlayability {
            client: profile.client_name,
            status: playability_status.to_string(),
            reason,
        });
    }

    let streaming_data = root
        .get("streamingData")
        .ok_or_else(|| InnerTubeError::NoDirectFormats {
            client: profile.client_name,
        })?;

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

    let mut raw_formats: Vec<RawYtDlpFormat> =
        Vec::with_capacity(adaptive_arr.len() + progressive_arr.len());
    let mut adaptive_direct_count: usize = 0;

    let mut push_direct_entry = |entry: &Value, is_progressive_bucket: bool| {
        let Some(itag_u64) = entry.get("itag").and_then(|v| v.as_u64()) else {
            return;
        };
        let itag_u32 = itag_u64 as u32;
        if entry
            .get("drmFamilies")
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty())
        {
            return;
        }
        // Strictly reject ciphered / signatureCipher entries — pure-Rust InnerTube accepts ONLY direct URLs.
        let has_cipher = entry
            .get("signatureCipher")
            .or_else(|| entry.get("cipher"))
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty());
        if has_cipher {
            return;
        }
        let Some(raw_url) = entry
            .get("url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| {
                (s.starts_with("https://") || s.starts_with("http://"))
                    && !is_sabr_or_youtube_hls_url(s, DownloadProtocol::YouTube)
            })
        else {
            return;
        };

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

        // Strip ephemeral playback params so segment_engine controls `&range=&rn=&rbuf=0`,
        // append `&pot=<encoded>` when missing on PO-token-aware clients, and preserve the
        // exact matching client `User-Agent` (plus `Cookie` if captured).
        let stripped = strip_gvs_transient_params(raw_url);
        let clean_url = if profile.append_pot_to_url {
            append_pot_param_if_missing(&stripped, session.po_token.as_deref())
        } else {
            stripped
        };
        let mut headers = HashMap::with_capacity(4);
        headers.insert("User-Agent".to_string(), profile.user_agent.to_string());
        headers.insert("Accept".to_string(), "*/*".to_string());
        headers.insert("Accept-Encoding".to_string(), "identity".to_string());
        if profile.send_cookies {
            if let Some(ref cookie) = session.cookies {
                headers.insert("Cookie".to_string(), cookie.clone());
            }
        }

        if !is_progressive_bucket {
            adaptive_direct_count += 1;
        }

        raw_formats.push(RawYtDlpFormat {
            format_id: itag_u32.to_string(),
            itag: Some(itag_u32),
            url: clean_url,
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
        });
    };

    for entry in adaptive_arr {
        push_direct_entry(entry, false);
    }
    for entry in progressive_arr {
        push_direct_entry(entry, true);
    }

    if raw_formats.is_empty() || adaptive_direct_count == 0 {
        return Err(InnerTubeError::NoDirectFormats {
            client: profile.client_name,
        });
    }

    let expires_at_epoch_secs = compute_cache_expiry_epoch(&raw_formats);
    let direct_count = raw_formats.len();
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

    Ok((raw_formats, meta, direct_count, expires_at_epoch_secs))
}

async fn resolve_single_client_profile(
    client: Client,
    profile: &'static InnerTubeClientProfile,
    clean_vid: String,
    canonical_webpage: String,
    session: YoutubeSessionTokens,
    has_pot: bool,
) -> Result<InnerTubeResolved, InnerTubeError> {
    let started = Instant::now();
    let body = build_request_body(&clean_vid, profile, &session);
    let mut req = client
        .post(INNERTUBE_PLAYER_ENDPOINT)
        .timeout(INNERTUBE_REQUEST_TIMEOUT)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json")
        .header(USER_AGENT, profile.user_agent)
        .header("X-YouTube-Client-Name", profile.client_name_id)
        .header("X-YouTube-Client-Version", profile.client_version);
    if profile.client_name == "WEB_EMBEDDED_PLAYER" {
        req = req
            .header(ORIGIN, "https://www.youtube.com")
            .header(REFERER, "https://www.youtube.com/");
    } else if profile.send_cookies {
        req = req.header(ORIGIN, "https://www.youtube.com");
    }
    if let Some(ref visitor) = session.visitor_data {
        req = req.header("X-Goog-Visitor-Id", visitor.as_str());
    }
    if profile.send_cookies {
        if let Some(ref cookie) = session.cookies {
            req = req.header(COOKIE, cookie.as_str());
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

    let (raw_formats, meta, direct_count, expires_at_epoch_secs) =
        match parse_innertube_player_response(
            &clean_vid,
            &canonical_webpage,
            profile,
            &session,
            &json_val,
        ) {
            Ok(parsed) => parsed,
            Err(err) => {
                warn!(
                    "Rust InnerTube ({}) unusable for {} in {}ms: {}",
                    profile.client_name,
                    clean_vid,
                    started.elapsed().as_millis(),
                    err
                );
                return Err(err);
            }
        };

    // Mandatory 1 MiB PO-token 403 preflight gate: NEVER cache an unverified 403 URL!
    if let Err(preflight_err) =
        verify_1mib_preflight(&client, profile, &raw_formats, &session).await
    {
        return Err(preflight_err);
    }

    match build_youtube_media_result(meta, raw_formats) {
        Ok(result) => {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            info!(
                "Rust InnerTube ({}) VERIFIED {} direct formats for {} (pot={}) in {}ms",
                profile.client_name, direct_count, clean_vid, has_pot, elapsed_ms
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

/// Resolves direct, cipher-free YouTube stream URLs in pure Rust by **racing** InnerTube
/// `/youtubei/v1/player?prettyPrint=false` client profiles concurrently via `tokio::task::JoinSet`:
/// - With `poToken`: `MWEB`, `ANDROID_VR`, `WEB_EMBEDDED_PLAYER`, `IOS`
/// - Without `poToken`: `ANDROID_VR`, `WEB_EMBEDDED_PLAYER`, `IOS`
///
/// Auto-refreshes a 30-minute cached `X-Goog-Visitor-Id` via `/youtubei/v1/visitor_id` whenever
/// `visitorData` is empty. `ANDROID_VR` (Oculus Quest 3, `1.71.26` / Android 14 SDK 34) and
/// `WEB_EMBEDDED_PLAYER` run strictly unauthenticated (no browser `Cookie` or `poToken`), while
/// cookie/PO-token-aware clients attach captured WebView `visitorData`, `poToken`, and `Cookie`.
///
/// Returns immediately on the **first** profile passing the 1 MiB (`1048576-1048703&rn=3`)
/// preflight gate (HTTP `200`/`206` with `>= 1` body byte) and aborts remaining in-flight tasks.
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

    let has_pot = session.po_token.as_ref().is_some_and(|p| !p.trim().is_empty());
    let profile_order: &[&'static InnerTubeClientProfile] = if has_pot {
        &CLIENT_ORDER_WITH_POT
    } else {
        &CLIENT_ORDER_NO_POT
    };

    let mut join_set = JoinSet::new();
    for &profile in profile_order {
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
            )
            .await
        });
    }

    let mut last_err = InnerTubeError::NoDirectFormats {
        client: ANDROID_VR_PROFILE.client_name,
    };

    while let Some(join_res) = join_set.join_next().await {
        match join_res {
            Ok(Ok(resolved)) => {
                let winner = resolved.client_name;
                let total_ms = race_started.elapsed().as_millis() as u64;
                join_set.abort_all();
                info!(
                    "Rust InnerTube race WON by {} in {}ms (vid='{}', formats={}, pot={})",
                    winner, total_ms, clean_vid, resolved.direct_format_count, has_pot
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
        "Rust InnerTube race exhausted all {} clients for {} in {}ms: {}",
        profile_order.len(),
        clean_vid,
        race_started.elapsed().as_millis(),
        last_err
    );
    Err(last_err)
}
