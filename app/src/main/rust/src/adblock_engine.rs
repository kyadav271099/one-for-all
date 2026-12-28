use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use adblock::lists::ParseOptions;
use adblock::request::Request;
use adblock::Engine as BraveAdblockEngine;
use dashmap::DashSet;
use futures_util::future::join_all;
use log::{info, warn};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::models::AppSettings;
use crate::network::NetworkManager;
use crate::storage::{StorageDb, StorageError};

/// Standard filter list subscriptions (EasyList, EasyPrivacy, uBlock Origin).
pub const DEFAULT_FILTER_LIST_URLS: &[(&str, &str)] = &[
    ("easylist", "https://easylist.to/easylist/easylist.txt"),
    ("easyprivacy", "https://easylist.to/easylist/easyprivacy.txt"),
    (
        "ublock_filters",
        "https://ublockorigin.github.io/uAssets/filters/filters.txt",
    ),
    (
        "ublock_privacy",
        "https://ublockorigin.github.io/uAssets/filters/privacy.txt",
    ),
];

/// Automatically re-fetch EasyList / EasyPrivacy / uBlock filter lists when cache is missing
/// or older than 24 hours.
const CACHE_MAX_AGE_SECS: u64 = 24 * 60 * 60;
const FILTER_FETCH_TIMEOUT_SECS: u64 = 30;

/// Baseline filter rules bundled directly in binary so AdBlock protects immediately on
/// cold start (~1 ms compile) before background EasyList/EasyPrivacy loading completes.
const BUNDLED_DEFAULT_RULES: &str = r#"
! EasyList / EasyPrivacy / uBlock Core Baseline Rules
||doubleclick.net^
||googlesyndication.com^
||googleadservices.com^
||google-analytics.com^
||googletagmanager.com^
||adservice.google.com^
||pagead2.googlesyndication.com^
||youtube.com/api/stats/ads$xmlhttprequest
||youtube.com/pagead/
||youtube.com/ptracking
||youtube.com/get_midroll_info
||ads.youtube.com^
||adnxs.com^
||adsrvr.org^
||amazon-adsystem.com^
||criteo.com^
||criteo.net^
||facebook.net/en_US/fbevents.js
||connect.facebook.net/*/fbevents.js
||graph.facebook.com/logging_client_events
||hotjar.com^
||mixpanel.com^
||moatads.com^
||outbrain.com^
||popads.net^
||popcash.net^
||pubmatic.com^
||quantserve.com^
||rubiconproject.com^
||scorecardresearch.com^
||segment.io^
||segment.com^
||taboola.com^
||tapad.com^
||teads.tv^
||unityads.unity3d.com^
||yandex.ru/metrika/
||mc.yandex.ru^
||sentry.io/api/*/envelope/$third-party
||bat.bing.com^
||pixel.advertising.com^
||ad.doubleclick.net^
||tpc.googlesyndication.com^
||fundingchoicesmessages.google.com^
||propellerads.com^
||exoclick.com^
||juicyads.com^
||trafficjunky.net^
||mgid.com^
||revcontent.com^
||zedo.com^
||adform.net^
||casalemedia.com^
||openx.net^
||smartadserver.com^
||yieldmo.com^
||33across.com^
||sharethrough.com^
||indexww.com^
||bidswitch.net^
||mathtag.com^
||spotxchange.com^
||branch.io^
||appsflyer.com^
||adjust.com^
||kochava.com^
||flurry.com^
||crashlytics.com^
##.ad-banner
##.ad-container
##.ad-wrapper
##.adsbox
##.adsbygoogle
##.sponsored-content
##.taboola-widget
##.outbrain-widget
##[id^="google_ads_iframe"]
##div[data-ad-slot]
##iframe[src*="doubleclick.net"]
##iframe[src*="googlesyndication.com"]
youtube.com##.ytp-ad-module
youtube.com##.ytp-ad-overlay-container
youtube.com##ytd-ad-slot-renderer
youtube.com##ytd-promoted-sparkles-web-renderer
youtube.com##ytm-promoted-sparkles-web-renderer
"#;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CosmeticPayload {
    pub enabled: bool,
    pub hide_selectors: Vec<String>,
    pub injected_script: String,
    pub exceptions: Vec<String>,
    pub generichide: bool,
}

/// Native Brave `adblock-rust` (MPL-2.0) filter engine with SQLite-backed per-site
/// persistent whitelist, instant cold-start baseline rules, and automatic non-blocking
/// background EasyList/EasyPrivacy/uBlock loading & hot-swap.
pub struct AdblockManager {
    engine: RwLock<BraveAdblockEngine>,
    whitelisted_domains: DashSet<String>,
    whitelisted_snapshot: RwLock<Vec<String>>,
    global_enabled: AtomicBool,
    rules_count: AtomicU32,
    cache_dir: PathBuf,
    legacy_cache_dir: PathBuf,
    storage: Arc<StorageDb>,
    refresh_in_progress: AtomicBool,
}

impl AdblockManager {
    /// Initializes instantly with bundled baseline rules (~1 ms, zero cold-start disk/network I/O).
    /// Call `spawn_background_bootstrap` immediately afterward to load cached EasyList/EasyPrivacy
    /// lists and auto-download fresh lists in the background without blocking startup.
    pub fn new(
        storage: Arc<StorageDb>,
        cache_dir: &Path,
        initial_disabled_domains: &[String],
    ) -> Arc<Self> {
        let primary_dir = cache_dir.join("adblock");
        let legacy_dir = cache_dir.join("adblock_lists");
        let _ = std::fs::create_dir_all(&primary_dir);

        let (compiled, count) = Self::compile_bundled_only();

        let whitelisted = DashSet::new();
        let mut whitelisted_vec = Vec::with_capacity(initial_disabled_domains.len());
        for domain in initial_disabled_domains {
            let norm = normalize_domain(domain);
            if !norm.is_empty() && whitelisted.insert(norm.clone()) {
                whitelisted_vec.push(norm);
            }
        }

        info!(
            "Brave AdBlock baseline engine ready with {count} rules ({} whitelisted domains); scheduling background EasyList/EasyPrivacy bootstrap",
            whitelisted.len()
        );

        Arc::new(Self {
            engine: RwLock::new(compiled),
            whitelisted_domains: whitelisted,
            whitelisted_snapshot: RwLock::new(whitelisted_vec),
            global_enabled: AtomicBool::new(true),
            rules_count: AtomicU32::new(count),
            cache_dir: primary_dir,
            legacy_cache_dir: legacy_dir,
            storage,
            refresh_in_progress: AtomicBool::new(false),
        })
    }

    /// Spawns a non-blocking background task that:
    /// 1. Loads any existing cached EasyList/EasyPrivacy/uBlock lists off-thread and hot-swaps.
    /// 2. If EasyList/EasyPrivacy cache is absent or older than 24h, downloads fresh filter lists
    ///    via `NetworkManager` (honoring Orbot `socks5h://`), caches them under `cacheDir/adblock/`,
    ///    compiles on a blocking pool thread, and atomically hot-swaps the active engine.
    pub fn spawn_background_bootstrap(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        network: Arc<NetworkManager>,
        settings: Arc<RwLock<AppSettings>>,
    ) {
        let manager = Arc::clone(self);
        rt.spawn(async move {
            // Step 1: Load already-cached lists from disk off the main thread
            let primary = manager.cache_dir.clone();
            let legacy = manager.legacy_cache_dir.clone();
            let has_cached = Self::has_any_cached_list(&primary, &legacy);
            if has_cached {
                let p_clone = primary.clone();
                let l_clone = legacy.clone();
                if let Ok((compiled, count)) = tokio::task::spawn_blocking(move || {
                    Self::compile_from_cache_and_bundled(&p_clone, &l_clone)
                })
                .await
                {
                    if count > manager.rules_count() {
                        *manager.engine.write() = compiled;
                        manager.rules_count.store(count, Ordering::Release);
                        crate::bump_state_version();
                        info!(
                            "Brave AdBlock loaded cached filter lists in background ({count} rules)"
                        );
                    }
                }
            }

            // Step 2: Fetch fresh EasyList/EasyPrivacy/uBlock lists if missing or stale (> 24h)
            if Self::cache_needs_refresh(&primary, &legacy) {
                let settings_snap = settings.read().clone();
                info!(
                    "Brave AdBlock cache missing or stale; downloading EasyList/EasyPrivacy/uBlock in background"
                );
                match manager.refresh_filter_lists(&network, &settings_snap).await {
                    Ok(count) => {
                        crate::bump_state_version();
                        info!("Brave AdBlock background bootstrap active with {count} rules");
                    }
                    Err(err) => {
                        warn!("Brave AdBlock background bootstrap warning: {err}");
                    }
                }
            }
        });
    }

    fn has_any_cached_list(primary_dir: &Path, legacy_dir: &Path) -> bool {
        DEFAULT_FILTER_LIST_URLS.iter().any(|(id, _)| {
            let fname = format!("{id}.txt");
            primary_dir.join(&fname).is_file() || legacy_dir.join(&fname).is_file()
        })
    }

    fn cache_needs_refresh(primary_dir: &Path, legacy_dir: &Path) -> bool {
        let now = SystemTime::now();
        for required_id in ["easylist", "easyprivacy"] {
            let fname = format!("{required_id}.txt");
            let candidate = if primary_dir.join(&fname).is_file() {
                primary_dir.join(&fname)
            } else if legacy_dir.join(&fname).is_file() {
                legacy_dir.join(&fname)
            } else {
                return true;
            };

            let Ok(meta) = std::fs::metadata(&candidate) else {
                return true;
            };
            if meta.len() < 1024 {
                return true;
            }
            let age_secs = meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .map(|d| d.as_secs())
                .unwrap_or(CACHE_MAX_AGE_SECS + 1);
            if age_secs > CACHE_MAX_AGE_SECS {
                return true;
            }
        }
        false
    }

    fn compile_bundled_only() -> (BraveAdblockEngine, u32) {
        let mut rules = Vec::with_capacity(128);
        for line in BUNDLED_DEFAULT_RULES.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('!') {
                rules.push(trimmed.to_string());
            }
        }
        let count = rules.len().min(u32::MAX as usize) as u32;
        let engine = BraveAdblockEngine::from_rules(rules, ParseOptions::default());
        (engine, count)
    }

    fn compile_from_cache_and_bundled(
        primary_dir: &Path,
        legacy_dir: &Path,
    ) -> (BraveAdblockEngine, u32) {
        let mut all_rules: Vec<String> = Vec::with_capacity(120_000);

        for line in BUNDLED_DEFAULT_RULES.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('!') {
                all_rules.push(trimmed.to_string());
            }
        }

        for (id, _) in DEFAULT_FILTER_LIST_URLS {
            let fname = format!("{id}.txt");
            let primary_path = primary_dir.join(&fname);
            let legacy_path = legacy_dir.join(&fname);
            let chosen = if primary_path.is_file() {
                primary_path
            } else if legacy_path.is_file() {
                legacy_path
            } else {
                continue;
            };

            if let Ok(content) = std::fs::read_to_string(&chosen) {
                for line in content.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty()
                        && !trimmed.starts_with('!')
                        && !trimmed.starts_with('[')
                    {
                        all_rules.push(trimmed.to_string());
                    }
                }
            }
        }

        let count = all_rules.len().min(u32::MAX as usize) as u32;
        let engine = BraveAdblockEngine::from_rules(all_rules, ParseOptions::default());
        (engine, count)
    }

    pub fn rules_count(&self) -> u32 {
        self.rules_count.load(Ordering::Acquire)
    }

    #[inline]
    pub fn set_global_enabled(&self, enabled: bool) {
        self.global_enabled.store(enabled, Ordering::Release);
    }

    #[inline]
    pub fn is_global_enabled(&self) -> bool {
        self.global_enabled.load(Ordering::Acquire)
    }

    pub fn sync_whitelist_from_settings(&self, disabled_domains: &[String]) {
        let mut snap = Vec::with_capacity(disabled_domains.len());
        for d in disabled_domains {
            let norm = normalize_domain(d);
            if !norm.is_empty() && !snap.iter().any(|existing| existing == &norm) {
                snap.push(norm);
            }
        }
        // Insert new entries before pruning removed ones so concurrent checks never observe
        // a transient empty whitelist window during settings updates.
        for norm in &snap {
            self.whitelisted_domains.insert(norm.clone());
        }
        self.whitelisted_domains
            .retain(|existing| snap.iter().any(|d| d == existing));
        *self.whitelisted_snapshot.write() = snap;
    }

    /// Checks whether AdBlock is currently disabled for `host_or_url` (matching exact host
    /// or any parent domain suffix persisted in `adblock_disabled_domains`).
    pub fn is_domain_whitelisted(&self, host_or_url: &str) -> bool {
        let host = extract_host(host_or_url);
        if host.is_empty() {
            return false;
        }
        if self.whitelisted_domains.contains(&host) {
            return true;
        }
        let mut remainder = host.as_str();
        while let Some(dot_idx) = remainder.find('.') {
            remainder = &remainder[dot_idx + 1..];
            if !remainder.contains('.') {
                break;
            }
            if self.whitelisted_domains.contains(remainder) {
                return true;
            }
        }
        false
    }

    /// Permanently enables or disables AdBlock for `domain` in SQLite and in memory.
    pub fn set_site_adblock_enabled(
        &self,
        domain: &str,
        enabled: bool,
    ) -> Result<Vec<String>, StorageError> {
        let host = extract_host(domain);
        if host.is_empty() {
            return Err(StorageError::InvalidArgument("Invalid domain".into()));
        }
        let updated = self.storage.set_adblock_domain_disabled(&host, !enabled)?;
        self.sync_whitelist_from_settings(&updated);
        info!("Site AdBlock for '{host}' set to enabled={enabled}");
        Ok(updated)
    }

    /// Fast network request check invoked from WebView `shouldInterceptRequest`.
    pub fn should_block_request(
        &self,
        global_enabled: bool,
        url: &str,
        source_url: &str,
        resource_type: &str,
    ) -> bool {
        if !global_enabled || !is_network_scheme(url) {
            return false;
        }
        if !source_url.is_empty() && self.is_domain_whitelisted(source_url) {
            return false;
        }
        if self.is_domain_whitelisted(url) {
            return false;
        }

        let mapped_type = map_resource_type(resource_type);
        let Ok(request) = Request::new(url, source_url, mapped_type) else {
            return false;
        };
        self.engine.read().check_network_request(&request).matched
    }

    /// Strictly non-blocking, zero-allocation fast path safe under `@FastNative`.
    /// Uses `try_read()` on both the whitelist snapshot and Brave engine so it never stalls
    /// ART GC safepoints during background EasyList hot-swaps.
    pub fn try_should_block_request_fast(
        &self,
        url: &str,
        source_url: &str,
        resource_type_code: i32,
    ) -> bool {
        if !self.global_enabled.load(Ordering::Acquire) || !is_network_scheme(url) {
            return false;
        }
        let Some(wl_guard) = self.whitelisted_snapshot.try_read() else {
            return false;
        };
        if !wl_guard.is_empty() {
            if !source_url.is_empty()
                && is_host_slice_whitelisted(extract_host_slice(source_url), &wl_guard)
            {
                return false;
            }
            if is_host_slice_whitelisted(extract_host_slice(url), &wl_guard) {
                return false;
            }
        }
        drop(wl_guard);

        let mapped_type = map_resource_type_code(resource_type_code);
        let Ok(request) = Request::new(url, source_url, mapped_type) else {
            return false;
        };
        let Some(engine_guard) = self.engine.try_read() else {
            return false;
        };
        engine_guard.check_network_request(&request).matched
    }

    /// Returns CSS element-hiding selectors and scriptlets to inject into the page.
    pub fn get_cosmetic_resources(&self, global_enabled: bool, page_url: &str) -> CosmeticPayload {
        if !global_enabled || self.is_domain_whitelisted(page_url) {
            return CosmeticPayload {
                enabled: false,
                ..Default::default()
            };
        }

        let resources = self.engine.read().url_cosmetic_resources(page_url);
        CosmeticPayload {
            enabled: true,
            hide_selectors: resources.hide_selectors.into_iter().collect(),
            injected_script: resources.injected_script,
            exceptions: resources.exceptions.into_iter().collect(),
            generichide: resources.generichide,
        }
    }

    /// Downloads fresh EasyList / EasyPrivacy / uBlock filter lists concurrently via
    /// `NetworkManager` (honoring Orbot `socks5h://` when Tor is active), writes them
    /// atomically to `cacheDir/adblock/`, compiles off-thread, and hot-swaps the engine.
    pub async fn refresh_filter_lists(
        &self,
        network: &NetworkManager,
        settings: &AppSettings,
    ) -> Result<u32, String> {
        if self
            .refresh_in_progress
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(self.rules_count());
        }
        struct ResetFlagGuard<'a>(&'a AtomicBool);
        impl Drop for ResetFlagGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _reset_guard = ResetFlagGuard(&self.refresh_in_progress);

        let _ = std::fs::create_dir_all(&self.cache_dir);

        let orbot_reachable = network.is_orbot_enabled() && network.is_orbot_reachable();
        let fetch_futs = DEFAULT_FILTER_LIST_URLS.iter().map(|&(id, url)| {
            let cache_dir = self.cache_dir.clone();
            let settings_clone = settings.clone();
            async move {
                let is_onion = crate::network::is_onion_url(url);
                let primary_client = if !is_onion && !orbot_reachable {
                    network.clearnet_client()
                } else {
                    match network.client_for_url(url) {
                        Ok(c) => c,
                        Err(err) => {
                            warn!("Skipping filter list {id}: {err}");
                            return false;
                        }
                    }
                };
                let headers =
                    network.build_request_headers(url, &settings_clone, &Default::default(), None);

                let mut resp_res = tokio::time::timeout(
                    Duration::from_secs(FILTER_FETCH_TIMEOUT_SECS),
                    primary_client.get(url).headers(headers.clone()).send(),
                )
                .await;

                // If Tor proxy transport failed on a public clearnet filter list URL, fall back to direct clearnet
                if !is_onion && orbot_reachable && !matches!(resp_res, Ok(Ok(ref r)) if r.status().is_success()) {
                    let clearnet = network.clearnet_client();
                    resp_res = tokio::time::timeout(
                        Duration::from_secs(FILTER_FETCH_TIMEOUT_SECS),
                        clearnet.get(url).headers(headers).send(),
                    )
                    .await;
                }

                match resp_res {
                    Ok(Ok(resp)) if resp.status().is_success() => {
                        if let Ok(body) = resp.text().await {
                            if body.len() > 256 {
                                let tmp_path = cache_dir.join(format!("{id}.txt.tmp"));
                                let final_path = cache_dir.join(format!("{id}.txt"));
                                if std::fs::write(&tmp_path, body.as_bytes()).is_ok()
                                    && std::fs::rename(&tmp_path, &final_path).is_ok()
                                {
                                    info!(
                                        "Cached AdBlock filter list '{id}' ({} bytes)",
                                        body.len()
                                    );
                                    return true;
                                }
                                let _ = std::fs::remove_file(&tmp_path);
                            }
                        }
                        false
                    }
                    Ok(Ok(resp)) => {
                        warn!("Filter list {id} HTTP {}", resp.status().as_u16());
                        false
                    }
                    Ok(Err(err)) => {
                        warn!("Filter list {id} fetch error: {err}");
                        false
                    }
                    Err(_) => {
                        warn!("Filter list {id} timed out after {FILTER_FETCH_TIMEOUT_SECS}s");
                        false
                    }
                }
            }
        });

        let results = join_all(fetch_futs).await;
        let fetched_any = results.into_iter().any(|ok| ok);

        if fetched_any {
            let primary = self.cache_dir.clone();
            let legacy = self.legacy_cache_dir.clone();
            match tokio::task::spawn_blocking(move || {
                Self::compile_from_cache_and_bundled(&primary, &legacy)
            })
            .await
            {
                Ok((compiled, count)) => {
                    *self.engine.write() = compiled;
                    self.rules_count.store(count, Ordering::Release);
                    info!("Refreshed Brave AdBlock engine ({count} rules)");
                    Ok(count)
                }
                Err(err) => Err(format!("AdBlock compile join error: {err}")),
            }
        } else {
            Ok(self.rules_count())
        }
    }
}

fn normalize_domain(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

pub fn extract_host(host_or_url: &str) -> String {
    let trimmed = host_or_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = Url::parse(trimmed) {
        if let Some(h) = parsed.host_str() {
            return normalize_domain(h);
        }
    }
    if let Ok(parsed) = Url::parse(&format!("https://{trimmed}")) {
        if let Some(h) = parsed.host_str() {
            return normalize_domain(h);
        }
    }
    normalize_domain(trimmed)
}

fn map_resource_type(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "document" | "main_frame" => "document",
        "subdocument" | "sub_frame" | "iframe" => "subdocument",
        "script" => "script",
        "stylesheet" | "css" => "stylesheet",
        "image" | "img" => "image",
        "font" => "font",
        "media" | "video" | "audio" => "media",
        "xmlhttprequest" | "xhr" | "fetch" => "xmlhttprequest",
        "websocket" => "websocket",
        "ping" | "beacon" => "ping",
        "object" => "object",
        _ => "other",
    }
}

#[inline]
fn map_resource_type_code(code: i32) -> &'static str {
    match code {
        0 => "document",
        1 => "subdocument",
        2 => "script",
        3 => "stylesheet",
        4 => "image",
        5 => "font",
        6 => "media",
        7 => "xmlhttprequest",
        8 => "websocket",
        9 => "ping",
        10 => "object",
        _ => "other",
    }
}

/// O(1), zero-allocation network scheme gate for WebView `shouldInterceptRequest`.
/// Immediately rejects `data:`, `blob:`, `about:`, `chrome:`, `javascript:`, `file:`, and
/// `content:` requests before touching locks, whitelist snapshots, or `adblock::Request::new`.
#[inline]
pub fn is_network_scheme(url: &str) -> bool {
    let bytes = url.trim_start().as_bytes();
    if bytes.len() >= 8 {
        if bytes[..8].eq_ignore_ascii_case(b"https://") {
            return true;
        }
    }
    if bytes.len() >= 7 {
        if bytes[..7].eq_ignore_ascii_case(b"http://") {
            return true;
        }
    }
    if bytes.len() >= 6 {
        if bytes[..6].eq_ignore_ascii_case(b"wss://") {
            return true;
        }
    }
    if bytes.len() >= 5 {
        if bytes[..5].eq_ignore_ascii_case(b"ws://") {
            return true;
        }
    }
    false
}

/// Zero-allocation host slice extractor for the `@FastNative` AdBlock fast path.
#[inline]
fn extract_host_slice(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "";
    }
    let after_scheme = match trimmed.find("://") {
        Some(idx) => &trimmed[idx + 3..],
        None => trimmed,
    };
    let authority = after_scheme
        .split(&['/', '?', '#'][..])
        .next()
        .unwrap_or(after_scheme);
    let after_userinfo = match authority.rsplit_once('@') {
        Some((_, host_port)) => host_port,
        None => authority,
    };
    let host_no_port = if let Some(bracketed) = after_userinfo.strip_prefix('[') {
        match bracketed.find(']') {
            Some(end) => &bracketed[..end],
            None => bracketed,
        }
    } else {
        match after_userinfo.rfind(':') {
            Some(colon) => &after_userinfo[..colon],
            None => after_userinfo,
        }
    };
    host_no_port.trim_matches('.')
}

#[inline]
fn is_host_slice_whitelisted(host: &str, whitelist: &[String]) -> bool {
    if host.is_empty() {
        return false;
    }
    if whitelist.iter().any(|d| d.eq_ignore_ascii_case(host)) {
        return true;
    }
    let mut remainder = host;
    while let Some(dot_idx) = remainder.find('.') {
        remainder = &remainder[dot_idx + 1..];
        if !remainder.contains('.') {
            break;
        }
        if whitelist.iter().any(|d| d.eq_ignore_ascii_case(remainder)) {
            return true;
        }
    }
    false
}
