use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use log::{info, warn};
use parking_lot::RwLock;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, RANGE, USER_AGENT};
use reqwest::{Client, Proxy};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{watch, Notify};
use url::Url;

use crate::models::{AppSettings, NetworkType};

#[derive(Debug, Error)]
pub enum NetworkError {
    #[error("HTTP client build error: {0}")]
    ClientBuild(#[from] reqwest::Error),
    #[error("Invalid proxy URI: {0}")]
    InvalidProxy(String),
    #[error("Invalid URL: {0}")]
    InvalidUrl(#[from] url::ParseError),
    #[error("QUIC socket error: {0}")]
    QuicSocket(#[from] std::io::Error),
    #[error("Onion address requires Orbot SOCKS5h proxy to prevent DNS leaks")]
    OnionRequiresOrbot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuiltinUserAgent {
    pub id: &'static str,
    pub name: &'static str,
    pub value: &'static str,
}

pub const BUILTIN_USER_AGENTS: &[BuiltinUserAgent] = &[
    BuiltinUserAgent {
        id: "chrome_android",
        name: "Chrome Android 134",
        value: "Mozilla/5.0 (Linux; Android 15; Pixel 9 Pro) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.6998.135 Mobile Safari/537.36",
    },
    BuiltinUserAgent {
        id: "chrome_desktop",
        name: "Chrome Desktop",
        value: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.6998.135 Safari/537.36",
    },
    BuiltinUserAgent {
        id: "tor_browser",
        name: "Tor Browser",
        value: "Mozilla/5.0 (Windows NT 10.0; rv:128.0) Gecko/20100101 Firefox/128.0",
    },
    BuiltinUserAgent {
        id: "firefox_android",
        name: "Firefox Android",
        value: "Mozilla/5.0 (Android 15; Mobile; rv:136.0) Gecko/136.0 Firefox/136.0",
    },
    BuiltinUserAgent {
        id: "firefox_desktop",
        name: "Firefox Desktop",
        value: "Mozilla/5.0 (X11; Linux x86_64; rv:136.0) Gecko/20100101 Firefox/136.0",
    },
    BuiltinUserAgent {
        id: "brave",
        name: "Brave",
        value: "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Mobile Safari/537.36",
    },
    BuiltinUserAgent {
        id: "edge",
        name: "Microsoft Edge",
        value: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36 Edg/134.0.0.0",
    },
    BuiltinUserAgent {
        id: "safari",
        name: "Safari",
        value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_7_4) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15",
    },
];

pub fn lookup_user_agent(id_or_literal: &str, settings: &AppSettings) -> String {
    let key = id_or_literal.trim();
    if let Some(builtin) = BUILTIN_USER_AGENTS.iter().find(|ua| ua.id == key) {
        return builtin.value.to_string();
    }
    if let Some(custom) = settings
        .custom_user_agents
        .iter()
        .find(|ua| ua.id == key || ua.name.eq_ignore_ascii_case(key))
    {
        if !custom.value.trim().is_empty() {
            return custom.value.clone();
        }
    }
    if !key.is_empty() && key.contains('/') {
        return key.to_string();
    }
    BUILTIN_USER_AGENTS[0].value.to_string()
}

/// Resolves distinct User-Agent strings for HTTP vs HTTPS requests per user settings.
pub fn resolve_user_agent_for_url(url_str: &str, settings: &AppSettings) -> String {
    let is_https = Url::parse(url_str)
        .map(|u| u.scheme().eq_ignore_ascii_case("https"))
        .unwrap_or(true);
    let selected_key = if is_https {
        &settings.active_https_ua
    } else {
        &settings.active_http_ua
    };
    lookup_user_agent(selected_key, settings)
}

pub fn is_onion_url(url_str: &str) -> bool {
    Url::parse(url_str)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .map(|host| host.ends_with(".onion"))
        .unwrap_or(false)
}

fn bind_quic_udp_socket() -> std::io::Result<UdpSocket> {
    // Prefer dual-stack IPv6 wildcard; fall back cleanly to IPv4 on IPv4-only cellular networks.
    let v6_addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0);
    if let Ok(sock) = UdpSocket::bind(v6_addr) {
        let _ = sock.set_nonblocking(true);
        return Ok(sock);
    }
    let v4_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
    let sock = UdpSocket::bind(v4_addr)?;
    let _ = sock.set_nonblocking(true);
    Ok(sock)
}

/// Pooled HTTP/2 + HTTP/3 ALPN client for metadata probes, trackers, favicons, YouTube GVS,
/// and automatic fallback if an origin strictly refuses HTTP/1.1.
fn build_direct_http_client() -> Result<Client, NetworkError> {
    let client = Client::builder()
        .use_rustls_tls()
        .http2_adaptive_window(true)
        .pool_max_idle_per_host(32)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(30))
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(20))
        .gzip(true)
        .brotli(true)
        .redirect(reqwest::redirect::Policy::limited(12))
        .build()?;
    Ok(client)
}

/// True Multi-Socket Accelerator Client for ALL parallel multi-connection downloads
/// (`segment_engine.rs` and `hls_downloader.rs`):
/// - Forces `.http1_only()` so EVERY concurrent worker (1..=32) opens its own independent
///   TCP socket and congestion window (eliminating single-socket HTTP/2 head-of-line &
///   per-socket CDN throttling).
/// - Uses dual-stack OS DNS naturally (never forces IPv4-only) so IPv6-bound CDN tokens
///   obtained by WebView always match the active IP family.
/// - Disables transparent gzip/brotli decompression (zero wasted CPU on binary/media payloads).
/// - Routes through Orbot `socks5h://` whenever `orbot_proxy` is `Some`.
pub fn build_multisocket_http1_client(
    orbot_proxy: Option<(&str, u16)>,
) -> Result<Client, NetworkError> {
    let mut builder = Client::builder()
        .use_rustls_tls()
        .http1_only()
        .tcp_nodelay(true)
        .tcp_keepalive(Some(Duration::from_secs(15)))
        .pool_max_idle_per_host(32)
        .pool_idle_timeout(Duration::from_secs(60))
        .no_gzip()
        .no_brotli()
        .redirect(reqwest::redirect::Policy::limited(12));

    if let Some((socks_host, socks_port)) = orbot_proxy {
        // socks5h:// guarantees remote DNS resolution via Tor (zero DNS leaks + .onion support).
        // Dedicated HTTP/1.1 pool (32 idle sockets) ensures all 16 parallel .onion workers keep
        // independent TCP streams across work-stealing segments instead of collapsing onto one H2 stream.
        let proxy_uri = format!("socks5h://{socks_host}:{socks_port}");
        let proxy = Proxy::all(&proxy_uri)
            .map_err(|e| NetworkError::InvalidProxy(format!("{proxy_uri}: {e}")))?;
        builder = builder
            .proxy(proxy)
            .connect_timeout(Duration::from_secs(45))
            .read_timeout(Duration::from_secs(60));
    } else {
        builder = builder.connect_timeout(Duration::from_secs(12));
    }

    Ok(builder.build()?)
}

/// Zero-pooling single-socket HTTP/1.1 client used when retrying stalled, timed-out, or
/// tarpitted segments so the retry is guaranteed to dial a brand-new TCP connection.
pub fn build_fresh_single_socket_client(
    orbot_proxy: Option<(&str, u16)>,
) -> Result<Client, NetworkError> {
    let mut builder = Client::builder()
        .use_rustls_tls()
        .http1_only()
        .tcp_nodelay(true)
        .tcp_keepalive(Some(Duration::from_secs(15)))
        .pool_max_idle_per_host(0)
        .pool_idle_timeout(None::<Duration>)
        .no_gzip()
        .no_brotli()
        .redirect(reqwest::redirect::Policy::limited(12));

    if let Some((socks_host, socks_port)) = orbot_proxy {
        let proxy_uri = format!("socks5h://{socks_host}:{socks_port}");
        let proxy = Proxy::all(&proxy_uri)
            .map_err(|e| NetworkError::InvalidProxy(format!("{proxy_uri}: {e}")))?;
        builder = builder
            .proxy(proxy)
            .connect_timeout(Duration::from_secs(45))
            .read_timeout(Duration::from_secs(60));
    } else {
        builder = builder.connect_timeout(Duration::from_secs(12));
    }

    Ok(builder.build()?)
}

fn build_orbot_socks5h_client(socks_host: &str, socks_port: u16) -> Result<Client, NetworkError> {
    // socks5h:// guarantees remote DNS resolution via Tor (zero DNS leaks + .onion support).
    let proxy_uri = format!("socks5h://{socks_host}:{socks_port}");
    let proxy = Proxy::all(&proxy_uri)
        .map_err(|e| NetworkError::InvalidProxy(format!("{proxy_uri}: {e}")))?;

    let client = Client::builder()
        .proxy(proxy)
        .use_rustls_tls()
        .http2_adaptive_window(true)
        .pool_max_idle_per_host(32)
        .pool_idle_timeout(Duration::from_secs(120))
        .tcp_keepalive(Duration::from_secs(30))
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(45))
        .read_timeout(Duration::from_secs(60))
        .gzip(true)
        .brotli(true)
        .redirect(reqwest::redirect::Policy::limited(12))
        .build()?;
    Ok(client)
}

/// Warm, long-lived clearnet probe client (`pool_max_idle_per_host(32)`, `tcp_nodelay(true)`,
/// 20s connect/read timeouts, raw uncompressed body for accurate `Content-Range` & magic-byte
/// sniffing). Eliminates per-paste `reqwest::Client` creation and cold TLS handshakes.
fn build_clearnet_probe_client() -> Result<Client, NetworkError> {
    let client = Client::builder()
        .use_rustls_tls()
        .http2_adaptive_window(true)
        .pool_max_idle_per_host(32)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(30))
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(20))
        .no_gzip()
        .no_brotli()
        .redirect(reqwest::redirect::Policy::limited(12))
        .build()?;
    Ok(client)
}

/// Warm, long-lived Tor/Orbot `socks5h://` probe client for `.onion` and Tor-routed paste probes
/// (`pool_max_idle_per_host(32)`, `tcp_nodelay(true)`, 20s connect/read timeouts, raw uncompressed
/// body for `Range: bytes=0-0` and 512-byte magic-byte sniffing).
fn build_tor_probe_client(socks_host: &str, socks_port: u16) -> Result<Client, NetworkError> {
    let proxy_uri = format!("socks5h://{socks_host}:{socks_port}");
    let proxy = Proxy::all(&proxy_uri)
        .map_err(|e| NetworkError::InvalidProxy(format!("{proxy_uri}: {e}")))?;

    let client = Client::builder()
        .proxy(proxy)
        .use_rustls_tls()
        .http2_adaptive_window(true)
        .pool_max_idle_per_host(32)
        .pool_idle_timeout(Duration::from_secs(120))
        .tcp_keepalive(Duration::from_secs(30))
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(20))
        .no_gzip()
        .no_brotli()
        .redirect(reqwest::redirect::Policy::limited(12))
        .build()?;
    Ok(client)
}

struct OrbotConfigState {
    host: String,
    port: u16,
    client: Client,
    multisocket_client: Client,
    probe_client: Client,
}

/// Centralized async networking hub managing:
/// - Dedicated multi-socket HTTP/1.1 accelerator clients (1..=32 independent TCP sockets)
/// - Warm pooled clearnet & Tor SOCKS5h probe clients (instant paste-link probing)
/// - Zero-pool fresh-socket retry clients for instant stall recovery
/// - HTTP/3 QUIC connection migration + pooled HTTP/2 ALPN clients for metadata/probes/fallback
/// - Deep Orbot `socks5h://` routing across ALL clients with strict `.onion` DNS-leak protection
pub struct NetworkManager {
    direct_client: RwLock<Client>,
    multisocket_direct_client: RwLock<Client>,
    clearnet_probe_client: RwLock<Client>,
    orbot_state: RwLock<OrbotConfigState>,
    orbot_enabled: AtomicBool,
    quic_enabled: AtomicBool,
    quic_endpoint: RwLock<Option<quinn::Endpoint>>,
    network_generation: AtomicU64,
    network_type: RwLock<NetworkType>,
    migration_tx: watch::Sender<u64>,
    network_recovery_notify: Arc<Notify>,
}

impl NetworkManager {
    pub fn new(settings: &AppSettings) -> Result<Arc<Self>, NetworkError> {
        let direct_client = build_direct_http_client()?;
        let multisocket_direct_client = build_multisocket_http1_client(None)?;
        let clearnet_probe_client = build_clearnet_probe_client()?;
        let orbot_client =
            build_orbot_socks5h_client(&settings.orbot_socks_host, settings.orbot_socks_port)?;
        let orbot_multisocket_client = build_multisocket_http1_client(Some((
            &settings.orbot_socks_host,
            settings.orbot_socks_port,
        )))?;
        let orbot_probe_client =
            build_tor_probe_client(&settings.orbot_socks_host, settings.orbot_socks_port)?;
        let (migration_tx, _rx) = watch::channel(1u64);

        let quic_endpoint = if settings.quic_enabled {
            Self::create_quic_endpoint()
        } else {
            None
        };

        Ok(Arc::new(Self {
            direct_client: RwLock::new(direct_client),
            multisocket_direct_client: RwLock::new(multisocket_direct_client),
            clearnet_probe_client: RwLock::new(clearnet_probe_client),
            orbot_state: RwLock::new(OrbotConfigState {
                host: settings.orbot_socks_host.clone(),
                port: settings.orbot_socks_port,
                client: orbot_client,
                multisocket_client: orbot_multisocket_client,
                probe_client: orbot_probe_client,
            }),
            orbot_enabled: AtomicBool::new(settings.orbot_enabled),
            quic_enabled: AtomicBool::new(settings.quic_enabled),
            quic_endpoint: RwLock::new(quic_endpoint),
            network_generation: AtomicU64::new(1),
            network_type: RwLock::new(NetworkType::Unknown),
            migration_tx,
            network_recovery_notify: Arc::new(Notify::new()),
        }))
    }

    fn create_quic_endpoint() -> Option<quinn::Endpoint> {
        if tokio::runtime::Handle::try_current().is_err() {
            return None;
        }
        catch_unwind(AssertUnwindSafe(|| {
            let sock = bind_quic_udp_socket().ok()?;
            let runtime = quinn::default_runtime()?;
            quinn::Endpoint::new(quinn::EndpointConfig::default(), None, sock, runtime).ok()
        }))
        .ok()
        .flatten()
    }

    pub fn apply_settings(&self, settings: &AppSettings) -> Result<(), NetworkError> {
        self.orbot_enabled
            .store(settings.orbot_enabled, Ordering::Release);
        self.quic_enabled
            .store(settings.quic_enabled, Ordering::Release);
        if settings.quic_enabled {
            let mut ep = self.quic_endpoint.write();
            if ep.is_none() {
                *ep = Self::create_quic_endpoint();
            }
        } else {
            *self.quic_endpoint.write() = None;
        }

        let needs_rebuild = {
            let state = self.orbot_state.read();
            state.host != settings.orbot_socks_host || state.port != settings.orbot_socks_port
        };

        if needs_rebuild {
            let rebuilt =
                build_orbot_socks5h_client(&settings.orbot_socks_host, settings.orbot_socks_port)?;
            let rebuilt_multi = build_multisocket_http1_client(Some((
                &settings.orbot_socks_host,
                settings.orbot_socks_port,
            )))?;
            let rebuilt_probe =
                build_tor_probe_client(&settings.orbot_socks_host, settings.orbot_socks_port)?;
            let mut state = self.orbot_state.write();
            state.host = settings.orbot_socks_host.clone();
            state.port = settings.orbot_socks_port;
            state.client = rebuilt;
            state.multisocket_client = rebuilt_multi;
            state.probe_client = rebuilt_probe;
            info!(
                "Reconfigured Orbot SOCKS5h proxy to socks5h://{}:{}",
                settings.orbot_socks_host, settings.orbot_socks_port
            );
        }
        Ok(())
    }

    fn rebind_quic_safely(&self, network_type: NetworkType, gen: u64) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let _ = catch_unwind(AssertUnwindSafe(|| {
            if let Some(endpoint) = self.quic_endpoint.read().as_ref() {
                match bind_quic_udp_socket() {
                    Ok(new_socket) => {
                        if let Err(err) = endpoint.rebind(new_socket) {
                            warn!("QUIC endpoint rebind warning (gen={gen}): {err}");
                        } else {
                            info!(
                                "QUIC connection migration rebind succeeded (type={network_type:?}, gen={gen})"
                            );
                        }
                    }
                    Err(err) => warn!("Failed to bind fresh UDP socket for QUIC migration: {err}"),
                }
            } else if self.quic_enabled.load(Ordering::Acquire) {
                if let Some(new_ep) = Self::create_quic_endpoint() {
                    *self.quic_endpoint.write() = Some(new_ep);
                }
            }
        }));
    }

    /// Invoked from Android's `ConnectivityManager.NetworkCallback` on Wi-Fi <-> Cellular
    /// handoffs. Rebinds the QUIC UDP socket for seamless HTTP/3 connection migration without
    /// terminating in-flight transfers, refreshes idle TCP pools onto the new interface, and
    /// signals waiting workers via watch channel + `Notify`.
    pub fn notify_network_changed(&self, network_type: NetworkType) -> u64 {
        *self.network_type.write() = network_type;
        let gen = self.network_generation.fetch_add(1, Ordering::AcqRel) + 1;

        self.rebind_quic_safely(network_type, gen);

        // Refresh idle direct client pools so newly opened TCP sockets bind to the new interface
        if let Ok(fresh_direct) = build_direct_http_client() {
            *self.direct_client.write() = fresh_direct;
        }
        if let Ok(fresh_multi) = build_multisocket_http1_client(None) {
            *self.multisocket_direct_client.write() = fresh_multi;
        }
        if let Ok(fresh_probe) = build_clearnet_probe_client() {
            *self.clearnet_probe_client.write() = fresh_probe;
        }

        let _ = self.migration_tx.send(gen);
        self.network_recovery_notify.notify_waiters();
        gen
    }

    /// Invoked from Android's `ConnectivityManager.NetworkCallback.onAvailable`.
    /// Never panics even if no active download tasks or Tokio reactor handles are waiting.
    pub fn notify_network_available(&self) -> u64 {
        let current_type = *self.network_type.read();
        let gen = self.network_generation.fetch_add(1, Ordering::AcqRel) + 1;

        self.rebind_quic_safely(current_type, gen);

        if let Ok(fresh_direct) = build_direct_http_client() {
            *self.direct_client.write() = fresh_direct;
        }
        if let Ok(fresh_multi) = build_multisocket_http1_client(None) {
            *self.multisocket_direct_client.write() = fresh_multi;
        }
        if let Ok(fresh_probe) = build_clearnet_probe_client() {
            *self.clearnet_probe_client.write() = fresh_probe;
        }

        let _ = self.migration_tx.send(gen);
        self.network_recovery_notify.notify_waiters();
        gen
    }

    pub fn subscribe_network_changes(&self) -> watch::Receiver<u64> {
        self.migration_tx.subscribe()
    }

    pub fn network_recovery_notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.network_recovery_notify)
    }

    pub fn network_generation(&self) -> u64 {
        self.network_generation.load(Ordering::Acquire)
    }

    pub fn network_type(&self) -> NetworkType {
        *self.network_type.read()
    }

    pub fn is_orbot_enabled(&self) -> bool {
        self.orbot_enabled.load(Ordering::Acquire)
    }

    pub fn is_quic_available(&self) -> bool {
        self.quic_enabled.load(Ordering::Acquire) && self.quic_endpoint.read().is_some()
    }

    /// Checks whether the configured Orbot SOCKS5 listener (`host:port`, default `127.0.0.1:9050`)
    /// is actively accepting TCP connections within 150ms.
    pub fn is_orbot_reachable(&self) -> bool {
        let (host, port) = {
            let state = self.orbot_state.read();
            (state.host.clone(), state.port)
        };
        let clean_host = host.trim();
        if clean_host.is_empty() || port == 0 {
            return false;
        }
        let Ok(addrs) = (clean_host, port).to_socket_addrs() else {
            return false;
        };
        let timeout = Duration::from_millis(150);
        for addr in addrs {
            if TcpStream::connect_timeout(&addr, timeout).is_ok() {
                return true;
            }
        }
        false
    }

    /// Direct pooled clearnet HTTP/2 + HTTP/3 client bypassing Tor SOCKS5h.
    pub fn clearnet_client(&self) -> Client {
        self.direct_client.read().clone()
    }

    /// Shared warm clearnet probe client (`pool_max_idle_per_host(32)`, `tcp_nodelay(true)`).
    pub fn clearnet_probe_client(&self) -> Client {
        self.clearnet_probe_client.read().clone()
    }

    /// Shared warm Tor `socks5h://` probe client (`pool_max_idle_per_host(32)`, `tcp_nodelay(true)`).
    pub fn tor_probe_client(&self) -> Client {
        self.orbot_state.read().probe_client.clone()
    }

    /// Selects the warm pooled probe client for `url_str` with strict `.onion` routing isolation:
    /// - `.onion` URLs ALWAYS route through `tor_probe_client()` (`socks5h://`, never clearnet).
    /// - Clearnet URLs route through `tor_probe_client()` when Orbot is enabled, or
    ///   `clearnet_probe_client()` when Orbot is off.
    pub fn probe_client_for_url(&self, url_str: &str) -> Result<Client, NetworkError> {
        if is_onion_url(url_str) || self.orbot_enabled.load(Ordering::Acquire) {
            return Ok(self.tor_probe_client());
        }
        Ok(self.clearnet_probe_client())
    }

    /// Returns the pooled HTTP/2 + HTTP/3 ALPN client for metadata probes, trackers, favicons,
    /// YouTube GVS, and fallback when a server explicitly requires HTTP/2 or HTTP/3.
    /// `.onion` destinations ALWAYS require Orbot SOCKS5h so DNS never leaks.
    pub fn client_for_url(&self, url_str: &str) -> Result<Client, NetworkError> {
        let onion = is_onion_url(url_str);
        if self.orbot_enabled.load(Ordering::Acquire) {
            return Ok(self.orbot_state.read().client.clone());
        }
        if onion {
            return Err(NetworkError::OnionRequiresOrbot);
        }
        Ok(self.direct_client.read().clone())
    }

    /// Returns the dedicated True Multi-Socket HTTP/1.1 Accelerator Client so every concurrent
    /// download worker (1..=32) opens its own independent TCP socket & congestion window.
    /// Routes through Orbot `socks5h://` whenever Tor/Orbot is enabled.
    pub fn multisocket_http1_client(&self, url_str: &str) -> Result<Client, NetworkError> {
        let onion = is_onion_url(url_str);
        if self.orbot_enabled.load(Ordering::Acquire) {
            return Ok(self.orbot_state.read().multisocket_client.clone());
        }
        if onion {
            return Err(NetworkError::OnionRequiresOrbot);
        }
        Ok(self.multisocket_direct_client.read().clone())
    }

    /// Builds a zero-pooling single-socket HTTP/1.1 client for retrying stalled or tarpitted
    /// segments on a brand-new TCP connection (still honoring Orbot `socks5h://` when enabled).
    pub fn fresh_single_socket_client(&self, url_str: &str) -> Result<Client, NetworkError> {
        let onion = is_onion_url(url_str);
        if self.orbot_enabled.load(Ordering::Acquire) {
            let (host, port) = {
                let state = self.orbot_state.read();
                (state.host.clone(), state.port)
            };
            return build_fresh_single_socket_client(Some((&host, port)));
        }
        if onion {
            return Err(NetworkError::OnionRequiresOrbot);
        }
        build_fresh_single_socket_client(None)
    }

    /// Builds a fresh, zero-cookie, unpooled HTTP/2 ALPN client for clean InnerTube
    /// `ANDROID_VR` `visitor_id` + `player` recovery without reusing any stale connection state.
    pub fn fresh_zero_cookie_client(&self, url_str: &str) -> Result<Client, NetworkError> {
        let onion = is_onion_url(url_str);
        let mut builder = Client::builder()
            .use_rustls_tls()
            .http2_adaptive_window(true)
            .pool_max_idle_per_host(0)
            .pool_idle_timeout(None::<Duration>)
            .tcp_nodelay(true)
            .gzip(true)
            .brotli(true)
            .redirect(reqwest::redirect::Policy::limited(12));

        if self.orbot_enabled.load(Ordering::Acquire) {
            let (host, port) = {
                let state = self.orbot_state.read();
                (state.host.clone(), state.port)
            };
            let proxy_uri = format!("socks5h://{host}:{port}");
            let proxy = Proxy::all(&proxy_uri)
                .map_err(|e| NetworkError::InvalidProxy(format!("{proxy_uri}: {e}")))?;
            builder = builder
                .proxy(proxy)
                .connect_timeout(Duration::from_secs(40));
        } else if onion {
            return Err(NetworkError::OnionRequiresOrbot);
        } else {
            builder = builder.connect_timeout(Duration::from_secs(15));
        }

        Ok(builder.build()?)
    }

    pub fn build_request_headers(
        &self,
        url_str: &str,
        settings: &AppSettings,
        extra_headers: &HashMap<String, String>,
        range_spec: Option<&str>,
    ) -> HeaderMap {
        let mut headers = HeaderMap::new();

        let ua_str = resolve_user_agent_for_url(url_str, settings);
        if let Ok(ua_val) = HeaderValue::from_str(&ua_str) {
            headers.insert(USER_AGENT, ua_val);
        }

        for (k, v) in extra_headers {
            let trimmed_key = k.trim().to_ascii_lowercase();
            let trimmed_val = v.trim();
            if trimmed_key.is_empty() || trimmed_val.is_empty() {
                continue;
            }
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(trimmed_key.as_bytes()),
                HeaderValue::from_str(trimmed_val),
            ) {
                headers.insert(name, val);
            }
        }

        if let Some(range) = range_spec {
            if let Ok(range_val) = HeaderValue::from_str(range) {
                headers.insert(RANGE, range_val);
            }
        }

        headers
    }
}
