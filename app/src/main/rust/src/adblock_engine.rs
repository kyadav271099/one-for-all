use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use adblock::lists::ParseOptions;
use adblock::request::Request;
use adblock::Engine as BraveAdblockEngine;
use dashmap::DashSet;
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

/// Baseline filter rules bundled directly in binary so AdBlock protects immediately on
/// cold start before any remote list update completes.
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
/// persistent whitelist and updatable EasyList/EasyPrivacy/uBlock lists.
pub struct AdblockManager {
    engine: RwLock<BraveAdblockEngine>,
    whitelisted_domains: DashSet<String>,
    rules_count: AtomicU32,
    cache_dir: PathBuf,
    storage: Arc<StorageDb>,
}

impl AdblockManager {
    pub fn new(
        storage: Arc<StorageDb>,
        cache_dir: &Path,
        initial_disabled_domains: &[String],
    ) -> Arc<Self> {
        let lists_dir = cache_dir.join("adblock_lists");
        let _ = std::fs::create_dir_all(&lists_dir);

        let (compiled, count) = Self::compile_from_cache_and_bundled(&lists_dir);

        let whitelisted = DashSet::new();
        for domain in initial_disabled_domains {
            let norm = normalize_domain(domain);
            if !norm.is_empty() {
                whitelisted.insert(norm);
            }
        }

        info!(
            "Brave AdBlock engine compiled with {count} rules ({} whitelisted domains)",
            whitelisted.len()
        );

        Arc::new(Self {
            engine: RwLock::new(compiled),
            whitelisted_domains: whitelisted,
            rules_count: AtomicU32::new(count),
            cache_dir: lists_dir,
            storage,
        })
    }

    fn compile_from_cache_and_bundled(lists_dir: &Path) -> (BraveAdblockEngine, u32) {
        let mut all_rules: Vec<String> = Vec::with_capacity(2048);

        for line in BUNDLED_DEFAULT_RULES.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('!') {
                all_rules.push(trimmed.to_string());
            }
        }

        for (id, _) in DEFAULT_FILTER_LIST_URLS {
            let path = lists_dir.join(format!("{id}.txt"));
            if let Ok(content) = std::fs::read_to_string(&path) {
                for line in content.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() && !trimmed.starts_with('!') && !trimmed.starts_with('[')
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

    pub fn sync_whitelist_from_settings(&self, disabled_domains: &[String]) {
        self.whitelisted_domains.clear();
        for d in disabled_domains {
            let norm = normalize_domain(d);
            if !norm.is_empty() {
                self.whitelisted_domains.insert(norm);
            }
        }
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
        if !global_enabled {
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

    /// Downloads fresh EasyList / EasyPrivacy / uBlock filter lists via `NetworkManager`
    /// (honoring Orbot `socks5h://` when Tor is active) and hot-swaps the compiled engine.
    pub async fn refresh_filter_lists(
        &self,
        network: &NetworkManager,
        settings: &AppSettings,
    ) -> Result<u32, String> {
        let mut fetched_any = false;
        for (id, url) in DEFAULT_FILTER_LIST_URLS {
            let client = match network.client_for_url(url) {
                Ok(c) => c,
                Err(err) => {
                    warn!("Skipping filter list {id}: {err}");
                    continue;
                }
            };
            let headers = network.build_request_headers(url, settings, &Default::default(), None);
            match client.get(*url).headers(headers).send().await {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(body) = resp.text().await {
                        if body.len() > 256 {
                            let target = self.cache_dir.join(format!("{id}.txt"));
                            if std::fs::write(&target, body.as_bytes()).is_ok() {
                                fetched_any = true;
                            }
                        }
                    }
                }
                Ok(resp) => warn!("Filter list {id} HTTP {}", resp.status().as_u16()),
                Err(err) => warn!("Filter list {id} fetch error: {err}"),
            }
        }

        if fetched_any {
            let (compiled, count) = Self::compile_from_cache_and_bundled(&self.cache_dir);
            *self.engine.write() = compiled;
            self.rules_count.store(count, Ordering::Release);
            info!("Refreshed Brave AdBlock engine ({count} rules)");
            Ok(count)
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
