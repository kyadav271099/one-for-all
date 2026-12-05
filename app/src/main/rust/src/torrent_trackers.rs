use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::join_all;
use log::{info, warn};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::models::{now_epoch_secs, AppSettings, TrackerSubscription};
use crate::network::NetworkManager;
use crate::storage::{StorageDb, StorageError};

/// Default pre-subscribed GitHub tracker feeds ported from Gopeed's `Subscribe Tracker`
/// feature using `ngosang/trackerslist` (GPL-2.0) + CDN mirror.
pub const DEFAULT_TRACKER_SUBSCRIPTIONS: &[(&str, &str, &str)] = &[
    (
        "ngosang_all",
        "Trackerslist All",
        "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all.txt",
    ),
    (
        "ngosang_best",
        "Trackerslist Best",
        "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_best.txt",
    ),
    (
        "ngosang_all_udp",
        "Trackerslist All UDP",
        "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all_udp.txt",
    ),
    (
        "ngosang_all_http",
        "Trackerslist All HTTP",
        "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all_http.txt",
    ),
    (
        "ngosang_all_https",
        "Trackerslist All HTTPS",
        "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all_https.txt",
    ),
    (
        "ngosang_all_ip",
        "Trackerslist All IP",
        "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all_ip.txt",
    ),
    (
        "ngosang_best_ip",
        "Trackerslist Best IP",
        "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_best_ip.txt",
    ),
    (
        "ngosang_all_ws",
        "Trackerslist All WebSocket",
        "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all_ws.txt",
    ),
    (
        "cf_trackerslist_all",
        "Trackerslist CDN Mirror (All)",
        "https://cf.trackerslist.com/all.txt",
    ),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerRefreshSummary {
    pub subscriptions: Vec<TrackerSubscription>,
    pub custom_trackers: Vec<String>,
    pub total_unique_trackers: usize,
    pub updated_at_epoch: u64,
}

/// Native Rust port of Gopeed's BitTorrent `Subscribe Tracker` engine.
pub struct TrackerManager {
    storage: Arc<StorageDb>,
    settings: Arc<RwLock<AppSettings>>,
    cache_file: PathBuf,
    subscribed_trackers: RwLock<Vec<String>>,
}

impl TrackerManager {
    pub fn new(
        storage: Arc<StorageDb>,
        settings: Arc<RwLock<AppSettings>>,
        cache_dir: &Path,
    ) -> Arc<Self> {
        let _ = std::fs::create_dir_all(cache_dir);
        let cache_file = cache_dir.join("subscribed_trackers_cache.txt");

        // Ensure default 9 tracker subscriptions exist on first launch
        {
            let mut s = settings.write();
            if s.torrent_tracker_subscriptions.is_empty() {
                s.torrent_tracker_subscriptions = default_subscriptions();
                let _ = storage.save_settings(&s);
            }
        }

        let cached_list = std::fs::read_to_string(&cache_file)
            .map(|raw| parse_tracker_lines(&raw))
            .unwrap_or_default();

        Arc::new(Self {
            storage,
            settings,
            cache_file,
            subscribed_trackers: RwLock::new(cached_list),
        })
    }

    /// Returns deduplicated merged list of all active subscribed trackers + user custom trackers.
    pub fn merged_trackers(&self) -> Vec<String> {
        let mut unique = BTreeSet::new();
        for t in self.subscribed_trackers.read().iter() {
            unique.insert(t.clone());
        }
        for t in self.settings.read().custom_trackers.iter() {
            if let Some(valid) = validate_tracker_url(t) {
                unique.insert(valid);
            }
        }
        unique.into_iter().collect()
    }

    /// Formats merged trackers as a comma-separated list for `aria2c --bt-tracker`.
    pub fn merged_bt_tracker_csv(&self) -> String {
        self.merged_trackers().join(",")
    }

    pub fn add_subscription(&self, url_raw: &str) -> Result<Vec<TrackerSubscription>, StorageError> {
        let trimmed = url_raw.trim();
        let parsed = Url::parse(trimmed)
            .map_err(|e| StorageError::InvalidArgument(format!("Invalid subscription URL: {e}")))?;
        let scheme = parsed.scheme();
        if scheme != "http" && scheme != "https" {
            return Err(StorageError::InvalidArgument(
                "Tracker subscription URL must use http:// or https://".into(),
            ));
        }

        let mut settings = self.settings.write();
        if !settings
            .torrent_tracker_subscriptions
            .iter()
            .any(|s| s.url.eq_ignore_ascii_case(trimmed))
        {
            let name = derive_sub_name(&parsed);
            let id = format!("sub_{}_{}", now_epoch_secs(), settings.torrent_tracker_subscriptions.len() + 1);
            settings
                .torrent_tracker_subscriptions
                .push(TrackerSubscription {
                    id,
                    name,
                    url: trimmed.to_string(),
                    enabled: true,
                    last_updated_epoch: 0,
                    tracker_count: 0,
                });
            self.storage.save_settings(&settings)?;
        }
        Ok(settings.torrent_tracker_subscriptions.clone())
    }

    pub fn remove_subscription(&self, url_raw: &str) -> Result<Vec<TrackerSubscription>, StorageError> {
        let trimmed = url_raw.trim();
        let mut settings = self.settings.write();
        settings
            .torrent_tracker_subscriptions
            .retain(|s| !s.url.eq_ignore_ascii_case(trimmed) && s.id != trimmed);
        self.storage.save_settings(&settings)?;
        Ok(settings.torrent_tracker_subscriptions.clone())
    }

    pub fn edit_subscription_url(
        &self,
        old_url_or_id: &str,
        new_url_raw: &str,
    ) -> Result<Vec<TrackerSubscription>, StorageError> {
        let new_trimmed = new_url_raw.trim();
        let parsed = Url::parse(new_trimmed)
            .map_err(|e| StorageError::InvalidArgument(format!("Invalid subscription URL: {e}")))?;

        let mut settings = self.settings.write();
        if let Some(sub) = settings
            .torrent_tracker_subscriptions
            .iter_mut()
            .find(|s| s.url.eq_ignore_ascii_case(old_url_or_id.trim()) || s.id == old_url_or_id)
        {
            sub.url = new_trimmed.to_string();
            sub.name = derive_sub_name(&parsed);
            self.storage.save_settings(&settings)?;
        }
        Ok(settings.torrent_tracker_subscriptions.clone())
    }

    pub fn toggle_subscription(
        &self,
        url_or_id: &str,
        enabled: bool,
    ) -> Result<Vec<TrackerSubscription>, StorageError> {
        let key = url_or_id.trim();
        let mut settings = self.settings.write();
        if let Some(sub) = settings
            .torrent_tracker_subscriptions
            .iter_mut()
            .find(|s| s.url.eq_ignore_ascii_case(key) || s.id == key)
        {
            sub.enabled = enabled;
            self.storage.save_settings(&settings)?;
        }
        Ok(settings.torrent_tracker_subscriptions.clone())
    }

    pub fn save_custom_trackers(&self, raw_text: &str) -> Result<Vec<String>, StorageError> {
        let parsed = parse_tracker_lines(raw_text);
        let mut settings = self.settings.write();
        settings.custom_trackers = parsed.clone();
        self.storage.save_settings(&settings)?;
        Ok(parsed)
    }

    /// Fetches all enabled tracker subscriptions concurrently (routing through Orbot `socks5h://`
    /// when Tor is enabled), deduplicates tracker URLs, caches to disk, and persists counts.
    pub async fn refresh_all_enabled(
        &self,
        network: &NetworkManager,
    ) -> Result<TrackerRefreshSummary, StorageError> {
        let (subs_snapshot, settings_snapshot) = {
            let s = self.settings.read();
            (s.torrent_tracker_subscriptions.clone(), s.clone())
        };

        let fetch_futs = subs_snapshot.into_iter().map(|mut sub| {
            let settings_ref = settings_snapshot.clone();
            async move {
                if !sub.enabled {
                    return (sub, Vec::<String>::new());
                }
                let Ok(client) = network.client_for_url(&sub.url) else {
                    return (sub, Vec::new());
                };
                let headers =
                    network.build_request_headers(&sub.url, &settings_ref, &Default::default(), None);
                match client.get(&sub.url).headers(headers).send().await {
                    Ok(resp) if resp.status().is_success() => {
                        if let Ok(text) = resp.text().await {
                            let parsed = parse_tracker_lines(&text);
                            sub.tracker_count = parsed.len() as u32;
                            sub.last_updated_epoch = now_epoch_secs();
                            return (sub, parsed);
                        }
                    }
                    Ok(resp) => {
                        warn!(
                            "Tracker subscription {} returned HTTP {}",
                            sub.url,
                            resp.status().as_u16()
                        );
                    }
                    Err(err) => {
                        warn!("Tracker subscription {} fetch failed: {err}", sub.url);
                    }
                }
                (sub, Vec::new())
            }
        });

        let results = join_all(fetch_futs).await;
        let mut updated_subs = Vec::with_capacity(results.len());
        let mut merged_set = BTreeSet::new();

        for (sub, list) in results {
            for tracker in list {
                merged_set.insert(tracker);
            }
            updated_subs.push(sub);
        }

        let subscribed_vec: Vec<String> = merged_set.iter().cloned().collect();
        if !subscribed_vec.is_empty() {
            let cache_text = subscribed_vec.join("\n");
            let _ = std::fs::write(&self.cache_file, cache_text.as_bytes());
            *self.subscribed_trackers.write() = subscribed_vec;
        }

        let custom_trackers = {
            let mut s = self.settings.write();
            s.torrent_tracker_subscriptions = updated_subs.clone();
            self.storage.save_settings(&s)?;
            s.custom_trackers.clone()
        };

        let all_merged = self.merged_trackers();
        let now = now_epoch_secs();
        info!(
            "Refreshed BitTorrent tracker subscriptions: {} unique trackers ready",
            all_merged.len()
        );

        Ok(TrackerRefreshSummary {
            subscriptions: updated_subs,
            custom_trackers,
            total_unique_trackers: all_merged.len(),
            updated_at_epoch: now,
        })
    }
}

pub fn default_subscriptions() -> Vec<TrackerSubscription> {
    DEFAULT_TRACKER_SUBSCRIPTIONS
        .iter()
        .map(|(id, name, url)| TrackerSubscription {
            id: (*id).to_string(),
            name: (*name).to_string(),
            url: (*url).to_string(),
            enabled: true,
            last_updated_epoch: 0,
            tracker_count: 0,
        })
        .collect()
}

pub fn parse_tracker_lines(raw: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    for line in raw.lines() {
        for token in line.split(',') {
            if let Some(valid) = validate_tracker_url(token) {
                set.insert(valid);
            }
        }
    }
    set.into_iter().collect()
}

fn validate_tracker_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    match parsed.scheme() {
        "udp" | "http" | "https" | "ws" | "wss" => Some(trimmed.to_string()),
        _ => None,
    }
}

fn derive_sub_name(url: &Url) -> String {
    if let Some(last) = url
        .path_segments()
        .and_then(|mut segs| segs.rfind(|s| !s.is_empty()))
    {
        return last.to_string();
    }
    url.host_str().unwrap_or("Custom Trackers").to_string()
}
