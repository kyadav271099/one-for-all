use std::collections::HashMap;
use std::ffi::{c_char, CString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use log::{debug, info};
use parking_lot::Mutex;
use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

use crate::integrity_engine::ED2K_AICH_BLOCK_BYTES;
use crate::models::{
    now_epoch_secs, AppSettings, ChecksumAlgorithm, DownloadProtocol, DownloadStatus, DownloadTask,
    IntegrityTelemetry, PieceHashManifest, TaskFileEntry,
};
use crate::network::NetworkManager;
use crate::storage::bytes_to_lower_hex;

pub const ED2K_CHUNK_SIZE_BYTES: u64 = 9_728_000; // Standard eD2k 9.28 MiB chunk size
pub const DEFAULT_ARIA2_RPC_PORT: u16 = 6800;

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("HTTP/RPC error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Invalid URI or payload: {0}")]
    InvalidUri(String),
    #[error("RPC error: {0}")]
    RpcError(String),
    #[error("Native tool supervisor error: {0}")]
    ToolError(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

// ============================================================================
// Direct C-ABI Binding to liboneforall_cpp.so ToolSupervisor (Zero JVM Trip)
// ============================================================================

type FnSpawnTool = unsafe extern "C" fn(
    executable: *const c_char,
    argv: *const *const c_char,
    argc: usize,
    working_dir: *const c_char,
    use_orbot_proxy: i32,
    orbot_socks_port: u16,
    orbot_http_port: u16,
) -> i64;
type FnPollToolOutput =
    unsafe extern "C" fn(proc_id: i64, out_buf: *mut c_char, out_cap: usize) -> i32;
type FnGetToolStatus =
    unsafe extern "C" fn(proc_id: i64, out_running: *mut i32, out_exit_code: *mut i32) -> i32;
type FnCancelTool = unsafe extern "C" fn(proc_id: i64, grace_timeout_ms: i32) -> i32;
type FnReapTool = unsafe extern "C" fn(proc_id: i64) -> i32;
type FnCancelAllTools = unsafe extern "C" fn();

struct CppToolFfi {
    spawn_tool: FnSpawnTool,
    poll_output: FnPollToolOutput,
    get_status: FnGetToolStatus,
    cancel_tool: FnCancelTool,
    reap_tool: FnReapTool,
    cancel_all: FnCancelAllTools,
}

unsafe impl Send for CppToolFfi {}
unsafe impl Sync for CppToolFfi {}

static CPP_TOOL_FFI: OnceLock<Option<CppToolFfi>> = OnceLock::new();

fn resolve_tool_ffi() -> Option<&'static CppToolFfi> {
    CPP_TOOL_FFI
        .get_or_init(|| unsafe {
            let lib_name = CString::new("liboneforall_cpp.so").ok()?;
            let mut handle = libc::dlopen(lib_name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_NOLOAD);
            if handle.is_null() {
                handle = libc::dlopen(lib_name.as_ptr(), libc::RTLD_LAZY);
            }
            if handle.is_null() {
                handle = libc::RTLD_DEFAULT;
            }

            macro_rules! load_sym {
                ($name:literal, $ty:ty) => {{
                    let sym = CString::new($name).ok()?;
                    let ptr = libc::dlsym(handle, sym.as_ptr());
                    if ptr.is_null() {
                        return None;
                    }
                    std::mem::transmute::<*mut libc::c_void, $ty>(ptr)
                }};
            }

            Some(CppToolFfi {
                spawn_tool: load_sym!("ofa_spawn_tool", FnSpawnTool),
                poll_output: load_sym!("ofa_poll_tool_output", FnPollToolOutput),
                get_status: load_sym!("ofa_get_tool_status", FnGetToolStatus),
                cancel_tool: load_sym!("ofa_cancel_tool", FnCancelTool),
                reap_tool: load_sym!("ofa_reap_tool", FnReapTool),
                cancel_all: load_sym!("ofa_cancel_all_tools", FnCancelAllTools),
            })
        })
        .as_ref()
}

pub fn cancel_all_native_tools() {
    if let Some(ffi) = resolve_tool_ffi() {
        unsafe { (ffi.cancel_all)() };
    }
}

pub fn spawn_background_tool(
    executable: &Path,
    args: &[String],
    working_dir: Option<&Path>,
    settings: &AppSettings,
) -> Result<i64, ProtocolError> {
    let exe_str = executable.to_string_lossy();
    let ffi = resolve_tool_ffi().ok_or_else(|| {
        ProtocolError::ToolError("C++20 ToolSupervisor symbols not loaded".into())
    })?;

    let c_exe = CString::new(exe_str.as_ref())
        .map_err(|_| ProtocolError::ToolError("Invalid executable path".into()))?;
    let c_args: Vec<CString> = args
        .iter()
        .filter_map(|a| CString::new(a.as_str()).ok())
        .collect();
    let c_arg_ptrs: Vec<*const c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
    let c_workdir = working_dir.and_then(|d| CString::new(d.to_string_lossy().as_ref()).ok());
    let workdir_ptr = c_workdir.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());

    let proc_id = unsafe {
        (ffi.spawn_tool)(
            c_exe.as_ptr(),
            c_arg_ptrs.as_ptr(),
            c_arg_ptrs.len(),
            workdir_ptr,
            if settings.orbot_enabled { 1 } else { 0 },
            settings.orbot_socks_port,
            settings.orbot_http_port,
        )
    };

    if proc_id <= 0 {
        return Err(ProtocolError::ToolError(format!(
            "Failed to spawn {} (errno={})",
            exe_str, proc_id
        )));
    }
    Ok(proc_id)
}

/// Runs a short-lived native tool (`yt-dlp`, `ffmpeg`) via C++20 `ToolSupervisor`,
/// streaming stdout/stderr non-blockingly and enforcing a hard timeout + clean reaping.
pub async fn run_supervised_tool(
    executable: &Path,
    args: &[String],
    working_dir: Option<&Path>,
    settings: &AppSettings,
    timeout_secs: u64,
) -> Result<(i32, String), ProtocolError> {
    if !executable.exists() {
        return Err(ProtocolError::ToolError(format!(
            "Tool binary not found: {}",
            executable.display()
        )));
    }

    if let Some(ffi) = resolve_tool_ffi() {
        let proc_id = spawn_background_tool(executable, args, working_dir, settings)?;
        let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(5));
        let mut combined_output = String::new();
        let mut buf = vec![0u8; 32 * 1024];

        loop {
            let n = unsafe {
                (ffi.poll_output)(proc_id, buf.as_mut_ptr() as *mut c_char, buf.len())
            };
            if n > 0 {
                if let Ok(chunk) = std::str::from_utf8(&buf[..n as usize]) {
                    combined_output.push_str(chunk);
                }
            }

            let mut running: i32 = 0;
            let mut exit_code: i32 = -1;
            let st_rc = unsafe { (ffi.get_status)(proc_id, &mut running, &mut exit_code) };
            if st_rc < 0 {
                return Err(ProtocolError::ToolError(format!(
                    "Lost supervised process {proc_id}"
                )));
            }
            if running == 0 {
                // Drain final bytes after exit
                let tail = unsafe {
                    (ffi.poll_output)(proc_id, buf.as_mut_ptr() as *mut c_char, buf.len())
                };
                if tail > 0 {
                    if let Ok(chunk) = std::str::from_utf8(&buf[..tail as usize]) {
                        combined_output.push_str(chunk);
                    }
                }
                unsafe { (ffi.reap_tool)(proc_id) };
                return Ok((exit_code, combined_output));
            }

            if Instant::now() >= deadline {
                unsafe { (ffi.cancel_tool)(proc_id, 500) };
                return Err(ProtocolError::ToolError(format!(
                    "Supervised tool timed out after {timeout_secs}s"
                )));
            }

            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    // Host/fallback tokio::process::Command execution
    let mut cmd = tokio::process::Command::new(executable);
    cmd.args(args);
    if let Some(dir) = working_dir {
        cmd.current_dir(dir);
    }
    if settings.orbot_enabled {
        let socks = format!(
            "socks5h://{}:{}",
            settings.orbot_socks_host, settings.orbot_socks_port
        );
        let http = format!(
            "http://{}:{}",
            settings.orbot_socks_host, settings.orbot_http_port
        );
        cmd.env("ALL_PROXY", &socks)
            .env("all_proxy", &socks)
            .env("HTTP_PROXY", &http)
            .env("HTTPS_PROXY", &http);
    }
    let output = tokio::time::timeout(Duration::from_secs(timeout_secs.max(5)), cmd.output())
        .await
        .map_err(|_| ProtocolError::ToolError("Tool execution timed out".into()))??;

    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    let err_txt = String::from_utf8_lossy(&output.stderr);
    if !err_txt.is_empty() {
        text.push('\n');
        text.push_str(&err_txt);
    }
    Ok((output.status.code().unwrap_or(-1), text))
}

// ============================================================================
// aria2 JSON-RPC 2.0 Client (Loopback 127.0.0.1 + Auto-Tracker Injection)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Aria2FileInfo {
    pub index: usize,
    pub path: String,
    pub length: u64,
    pub completed_length: u64,
    pub selected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Aria2TaskStatus {
    pub gid: String,
    pub status: String,
    pub total_length: u64,
    pub completed_length: u64,
    pub download_speed: u64,
    pub connections: u32,
    pub num_seeders: u32,
    pub info_hash: Option<String>,
    pub files: Vec<Aria2FileInfo>,
    pub error_message: Option<String>,
}

pub struct Aria2RpcClient {
    rpc_url: String,
    rpc_port: u16,
    rpc_secret: Option<String>,
    local_client: Client,
    daemon_proc_id: AtomicI64,
    rpc_seq: AtomicU64,
    gid_to_task: Mutex<HashMap<String, String>>,
}

impl Aria2RpcClient {
    pub fn new(rpc_port: u16, rpc_secret: Option<String>) -> Self {
        let port = if rpc_port == 0 {
            DEFAULT_ARIA2_RPC_PORT
        } else {
            rpc_port
        };
        let local_client = Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| Client::new());

        Self {
            rpc_url: format!("http://127.0.0.1:{port}/jsonrpc"),
            rpc_port: port,
            rpc_secret,
            local_client,
            daemon_proc_id: AtomicI64::new(-1),
            rpc_seq: AtomicU64::new(1),
            gid_to_task: Mutex::new(HashMap::new()),
        }
    }

    pub fn ensure_daemon_running(
        &self,
        tools_dir: &Path,
        download_dir: &str,
        settings: &AppSettings,
        bt_trackers_csv: &str,
    ) -> Result<(), ProtocolError> {
        if !settings.aria2_enabled {
            return Err(ProtocolError::ToolError("aria2 engine is disabled in settings".into()));
        }

        let existing = self.daemon_proc_id.load(Ordering::Acquire);
        if existing > 0 {
            if let Some(ffi) = resolve_tool_ffi() {
                let mut running = 0;
                let mut exit_code = 0;
                if unsafe { (ffi.get_status)(existing, &mut running, &mut exit_code) } == 0
                    && running == 1
                {
                    return Ok(());
                }
            }
        }

        let aria2_bin = tools_dir.join("aria2c");
        if !aria2_bin.exists() {
            debug!(
                "aria2c binary not bundled at {}; assuming external RPC daemon on {}",
                aria2_bin.display(),
                self.rpc_url
            );
            return Ok(());
        }

        let mut args = vec![
            "--enable-rpc=true".to_string(),
            "--rpc-listen-all=false".to_string(),
            format!("--rpc-listen-port={}", self.rpc_port),
            "--file-allocation=falloc".to_string(),
            "--continue=true".to_string(),
            "--enable-dht=true".to_string(),
            "--bt-enable-lpd=true".to_string(),
            "--enable-peer-exchange=true".to_string(),
            "--max-connection-per-server=16".to_string(),
            "--split=16".to_string(),
            "--seed-time=0".to_string(),
            format!("--dir={download_dir}"),
        ];
        if let Some(ref secret) = self.rpc_secret {
            args.push(format!("--rpc-secret={secret}"));
        }
        if !bt_trackers_csv.is_empty() {
            args.push(format!("--bt-tracker={bt_trackers_csv}"));
        }

        let proc_id = spawn_background_tool(&aria2_bin, &args, None, settings)?;
        self.daemon_proc_id.store(proc_id, Ordering::Release);
        info!("Started native aria2c RPC daemon (proc_id={proc_id}, port={})", self.rpc_port);
        Ok(())
    }

    async fn call_rpc(&self, method: &str, mut params: Vec<Value>) -> Result<Value, ProtocolError> {
        if let Some(ref secret) = self.rpc_secret {
            params.insert(0, json!(format!("token:{secret}")));
        }
        let id = self.rpc_seq.fetch_add(1, Ordering::Relaxed).to_string();
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let resp = self.local_client.post(&self.rpc_url).json(&body).send().await?;
        let parsed: Value = resp.json().await?;
        if let Some(err) = parsed.get("error") {
            return Err(ProtocolError::RpcError(err.to_string()));
        }
        parsed
            .get("result")
            .cloned()
            .ok_or_else(|| ProtocolError::RpcError("Missing JSON-RPC result".into()))
    }

    /// Enqueues a magnet/HTTP/Metalink URI into aria2, automatically injecting merged
    /// subscribed + custom BitTorrent trackers into `bt-tracker`.
    pub async fn add_uri(
        &self,
        task_id: &str,
        uris: &[String],
        download_dir: &str,
        bt_trackers_csv: &str,
        max_connections: u8,
    ) -> Result<String, ProtocolError> {
        let mut opts = serde_json::Map::new();
        opts.insert("dir".into(), json!(download_dir));
        opts.insert("file-allocation".into(), json!("falloc"));
        opts.insert("continue".into(), json!("true"));
        opts.insert(
            "max-connection-per-server".into(),
            json!(max_connections.clamp(1, 16).to_string()),
        );
        opts.insert("split".into(), json!(max_connections.clamp(1, 32).to_string()));
        if !bt_trackers_csv.is_empty() {
            opts.insert("bt-tracker".into(), json!(bt_trackers_csv));
        }

        let result = self
            .call_rpc("aria2.addUri", vec![json!(uris), Value::Object(opts)])
            .await?;
        let gid = result
            .as_str()
            .ok_or_else(|| ProtocolError::RpcError("Invalid GID returned by aria2.addUri".into()))?
            .to_string();
        self.gid_to_task
            .lock()
            .insert(gid.clone(), task_id.to_string());
        Ok(gid)
    }

    /// Enqueues a `.torrent` payload (base64 encoded) into aria2 with merged BitTorrent trackers.
    pub async fn add_torrent_base64(
        &self,
        task_id: &str,
        torrent_b64: &str,
        download_dir: &str,
        bt_trackers_csv: &str,
    ) -> Result<String, ProtocolError> {
        let mut opts = serde_json::Map::new();
        opts.insert("dir".into(), json!(download_dir));
        opts.insert("file-allocation".into(), json!("falloc"));
        opts.insert("continue".into(), json!("true"));
        if !bt_trackers_csv.is_empty() {
            opts.insert("bt-tracker".into(), json!(bt_trackers_csv));
        }

        let result = self
            .call_rpc(
                "aria2.addTorrent",
                vec![json!(torrent_b64), json!([]), Value::Object(opts)],
            )
            .await?;
        let gid = result
            .as_str()
            .ok_or_else(|| {
                ProtocolError::RpcError("Invalid GID returned by aria2.addTorrent".into())
            })?
            .to_string();
        self.gid_to_task
            .lock()
            .insert(gid.clone(), task_id.to_string());
        Ok(gid)
    }

    pub async fn update_global_trackers(&self, bt_trackers_csv: &str) -> Result<(), ProtocolError> {
        if bt_trackers_csv.is_empty() {
            return Ok(());
        }
        let mut opts = serde_json::Map::new();
        opts.insert("bt-tracker".into(), json!(bt_trackers_csv));
        let _ = self
            .call_rpc("aria2.changeGlobalOption", vec![Value::Object(opts)])
            .await?;
        Ok(())
    }

    pub async fn tell_status(&self, gid: &str) -> Result<Aria2TaskStatus, ProtocolError> {
        let val = self.call_rpc("aria2.tellStatus", vec![json!(gid)]).await?;

        let parse_u64 = |key: &str| -> u64 {
            val.get(key)
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0)
        };

        let files = val
            .get("files")
            .and_then(|f| f.as_array())
            .map(|arr| {
                arr.iter()
                    .enumerate()
                    .map(|(i, item)| Aria2FileInfo {
                        index: item
                            .get("index")
                            .and_then(|v| v.as_str())
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(i + 1),
                        path: item
                            .get("path")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        length: item
                            .get("length")
                            .and_then(|v| v.as_str())
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(0),
                        completed_length: item
                            .get("completedLength")
                            .and_then(|v| v.as_str())
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(0),
                        selected: item
                            .get("selected")
                            .and_then(|v| v.as_str())
                            .map(|s| s == "true")
                            .unwrap_or(true),
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(Aria2TaskStatus {
            gid: gid.to_string(),
            status: val
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("waiting")
                .to_string(),
            total_length: parse_u64("totalLength"),
            completed_length: parse_u64("completedLength"),
            download_speed: parse_u64("downloadSpeed"),
            connections: parse_u64("connections") as u32,
            num_seeders: parse_u64("numSeeders") as u32,
            info_hash: val
                .get("infoHash")
                .and_then(|v| v.as_str())
                .map(ToString::to_string),
            files,
            error_message: val
                .get("errorMessage")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
        })
    }

    pub fn sync_status_into_task(status: &Aria2TaskStatus, task: &mut DownloadTask) {
        task.total_bytes = status.total_length;
        task.downloaded_bytes = status.completed_length;
        task.speed_bps = status.download_speed;
        task.status = match status.status.as_str() {
            "active" | "waiting" => DownloadStatus::Downloading,
            "paused" => DownloadStatus::Paused,
            "complete" => {
                if task.completed_at_epoch.is_none() {
                    task.completed_at_epoch = Some(now_epoch_secs());
                }
                DownloadStatus::Completed
            }
            "error" | "removed" => DownloadStatus::Failed,
            _ => task.status,
        };
        if let Some(ref err) = status.error_message {
            task.error_message = Some(err.clone());
        }
        if !status.files.is_empty() {
            task.files = status
                .files
                .iter()
                .map(|f| TaskFileEntry {
                    index: f.index,
                    relative_path: f.path.clone(),
                    size_bytes: f.length,
                    downloaded_bytes: f.completed_length,
                    selected: f.selected,
                })
                .collect();
        }
    }

    pub async fn pause(&self, gid: &str) -> Result<(), ProtocolError> {
        let _ = self.call_rpc("aria2.pause", vec![json!(gid)]).await?;
        Ok(())
    }

    pub async fn unpause(&self, gid: &str) -> Result<(), ProtocolError> {
        let _ = self.call_rpc("aria2.unpause", vec![json!(gid)]).await?;
        Ok(())
    }

    pub async fn remove(&self, gid: &str) -> Result<(), ProtocolError> {
        let _ = self.call_rpc("aria2.forceRemove", vec![json!(gid)]).await?;
        self.gid_to_task.lock().remove(gid);
        Ok(())
    }

    pub fn shutdown_daemon(&self) {
        let proc_id = self.daemon_proc_id.swap(-1, Ordering::AcqRel);
        if proc_id > 0 {
            if let Some(ffi) = resolve_tool_ffi() {
                unsafe { (ffi.cancel_tool)(proc_id, 1000) };
            }
        }
    }
}

// ============================================================================
// eD2k URI Parser & Chunk-Hash Validator (`ed2k://|file|<name>|<size>|<md4>|/`)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ed2kUri {
    pub raw_uri: String,
    pub file_name: String,
    pub file_size: u64,
    pub md4_hash: String,
    pub chunk_hashes: Vec<String>,
    pub aich_root_hash: Option<String>,
    pub sources: Vec<String>,
    pub http_mirrors: Vec<String>,
}

pub fn parse_ed2k_uri(raw: &str) -> Result<Ed2kUri, ProtocolError> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("ed2k://|file|") {
        return Err(ProtocolError::InvalidUri(
            "eD2k URI must begin with ed2k://|file|".into(),
        ));
    }

    let parts: Vec<&str> = trimmed.split('|').collect();
    if parts.len() < 6 {
        return Err(ProtocolError::InvalidUri(
            "Malformed eD2k URI: expected |file|<name>|<size>|<md4hash>|/".into(),
        ));
    }

    let file_name = percent_decode_basic(parts[2]);
    if file_name.is_empty() {
        return Err(ProtocolError::InvalidUri("Empty eD2k filename".into()));
    }

    let file_size = parts[3]
        .trim()
        .parse::<u64>()
        .map_err(|_| ProtocolError::InvalidUri("Invalid eD2k file size".into()))?;
    if file_size == 0 {
        return Err(ProtocolError::InvalidUri("eD2k file size must be > 0".into()));
    }

    let md4_hash = parts[4].trim().to_ascii_lowercase();
    if !is_valid_hex(&md4_hash, 32) {
        return Err(ProtocolError::InvalidUri(
            "Invalid eD2k MD4 hash (expected 32 hex chars)".into(),
        ));
    }

    let mut chunk_hashes = Vec::new();
    let mut aich_root_hash = None;
    let mut sources = Vec::new();
    let mut http_mirrors = Vec::new();

    for segment in &parts[5..] {
        let seg = segment.trim();
        if seg.is_empty() || seg == "/" {
            continue;
        }
        if let Some(hash_list) = seg.strip_prefix("p=").or_else(|| seg.strip_prefix("P=")) {
            for h in hash_list.split(':') {
                let norm = h.trim().to_ascii_lowercase();
                if is_valid_hex(&norm, 32) {
                    chunk_hashes.push(norm);
                }
            }
        } else if let Some(aich) = seg.strip_prefix("h=").or_else(|| seg.strip_prefix("H=")) {
            if !aich.is_empty() {
                aich_root_hash = Some(aich.to_string());
            }
        } else if let Some(url_src) = seg.strip_prefix("s=").or_else(|| seg.strip_prefix("S=")) {
            if url_src.starts_with("http://") || url_src.starts_with("https://") {
                http_mirrors.push(url_src.to_string());
            }
        } else if let Some(src_list) = seg
            .strip_prefix("sources,")
            .or_else(|| seg.strip_prefix("SOURCES,"))
        {
            for peer in src_list.split(',') {
                let p = peer.trim();
                if !p.is_empty() {
                    sources.push(p.to_string());
                }
            }
        }
    }

    // Validate chunk hash count when |p=...| hashset is provided
    if !chunk_hashes.is_empty() {
        let expected_chunks = file_size.div_ceil(ED2K_CHUNK_SIZE_BYTES) as usize;
        if chunk_hashes.len() != expected_chunks {
            return Err(ProtocolError::InvalidUri(format!(
                "eD2k chunk hash count mismatch: expected {expected_chunks}, got {}",
                chunk_hashes.len()
            )));
        }
    }

    Ok(Ed2kUri {
        raw_uri: trimmed.to_string(),
        file_name,
        file_size,
        md4_hash,
        chunk_hashes,
        aich_root_hash,
        sources,
        http_mirrors,
    })
}

pub fn build_ed2k_task(uri: &Ed2kUri, download_dir: &str, max_connections: u8) -> DownloadTask {
    let trimmed_dir = download_dir.trim_end_matches('/');
    let final_path = format!("{trimmed_dir}/{}", uri.file_name);
    let piece_manifest = if !uri.chunk_hashes.is_empty() {
        Some(PieceHashManifest {
            piece_size_bytes: ED2K_CHUNK_SIZE_BYTES,
            algorithm: ChecksumAlgorithm::Md5,
            piece_hashes: uri.chunk_hashes.clone(),
        })
    } else {
        None
    };

    DownloadTask {
        id: format!("ed2k_{}_{}", now_epoch_secs(), &uri.md4_hash[..8]),
        name: uri.file_name.clone(),
        url: uri.raw_uri.clone(),
        final_path,
        protocol: DownloadProtocol::Ed2k,
        status: DownloadStatus::Paused,
        total_bytes: uri.file_size,
        downloaded_bytes: 0,
        speed_bps: 0,
        eta_seconds: None,
        duration_secs: 0,
        created_at_epoch: now_epoch_secs(),
        completed_at_epoch: None,
        max_connections: max_connections.clamp(1, 32),
        supports_range: !uri.http_mirrors.is_empty(),
        custom_headers: HashMap::new(),
        expected_checksum: Some(uri.md4_hash.clone()),
        expected_checksum_algo: ChecksumAlgorithm::None,
        computed_checksums: Default::default(),
        piece_manifest,
        integrity: if uri.aich_root_hash.is_some() {
            IntegrityTelemetry {
                tier_id: "tier2_ed2k_aich".to_string(),
                active_protocol_name: "Tier 2 · eD2k AICH 180 KiB Tree".to_string(),
                repair_unit_bytes: ED2K_AICH_BLOCK_BYTES as u64,
                ..IntegrityTelemetry::default()
            }
        } else {
            IntegrityTelemetry::default()
        },
        post_checksum_report: None,
        pending_mux: None,
        files: vec![TaskFileEntry {
            index: 0,
            relative_path: uri.file_name.clone(),
            size_bytes: uri.file_size,
            downloaded_bytes: 0,
            selected: true,
        }],
        segments: Vec::new(),
        error_message: None,
        internal_hidden: false,
        parent_task_id: None,
        child_task_id: None,
        storage_path: None,
        youtube_video_id: None,
        active_connections: 0,
        target_connections: max_connections.clamp(1, 32) as u16,
        avg_speed_bps: 0,
        speed_history_bps: Vec::new(),
    }
}

// ============================================================================
// Browser Favicon Fetcher (Honors Orbot SOCKS5h + Disk Cache)
// ============================================================================

pub async fn fetch_and_cache_favicon(
    site_url: &str,
    cache_dir: &Path,
    network: &NetworkManager,
    settings: &AppSettings,
) -> Option<String> {
    let parsed = Url::parse(site_url.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return None;
    }

    let favicons_dir = cache_dir.join("favicons");
    let _ = std::fs::create_dir_all(&favicons_dir);

    let mut hasher = Sha256::new();
    hasher.update(host.as_bytes());
    let host_hash = bytes_to_lower_hex(&hasher.finalize());
    let out_path: PathBuf = favicons_dir.join(format!("{}.ico", &host_hash[..24]));

    if let Ok(meta) = std::fs::metadata(&out_path) {
        if meta.len() > 0 {
            return Some(out_path.to_string_lossy().into_owned());
        }
    }

    let client = network.client_for_url(site_url).ok()?;
    let default_ico_url = format!("{scheme}://{host}/favicon.ico");
    let headers =
        network.build_request_headers(&default_ico_url, settings, &Default::default(), None);

    if let Ok(resp) = client.get(&default_ico_url).headers(headers).send().await {
        if resp.status().is_success() {
            if let Ok(bytes) = resp.bytes().await {
                if !bytes.is_empty() && bytes.len() <= 512 * 1024 {
                    if std::fs::write(&out_path, &bytes).is_ok() {
                        return Some(out_path.to_string_lossy().into_owned());
                    }
                }
            }
        }
    }

    // Fallback: parse `<link rel="icon" href="...">` from page HTML head
    let page_headers = network.build_request_headers(site_url, settings, &Default::default(), None);
    let html = client
        .get(site_url)
        .headers(page_headers)
        .send()
        .await
        .ok()?
        .text()
        .await
        .ok()?;

    let icon_href = extract_html_icon_href(&html)?;
    let resolved = parsed.join(&icon_href).ok()?;
    let ico_headers =
        network.build_request_headers(resolved.as_str(), settings, &Default::default(), None);
    let bytes = client
        .get(resolved.as_str())
        .headers(ico_headers)
        .send()
        .await
        .ok()?
        .bytes()
        .await
        .ok()?;

    if !bytes.is_empty() && bytes.len() <= 512 * 1024 && std::fs::write(&out_path, &bytes).is_ok() {
        return Some(out_path.to_string_lossy().into_owned());
    }
    None
}

fn extract_html_icon_href(html: &str) -> Option<String> {
    let re = Regex::new(
        r#"(?i)<link[^>]+rel=["'][^"']*(?:shortcut\s+icon|apple-touch-icon|icon)[^"']*["'][^>]*href=["']([^"']+)["']"#,
    )
    .ok()?;
    if let Some(cap) = re.captures(html) {
        return cap.get(1).map(|m| m.as_str().to_string());
    }
    let re_rev = Regex::new(
        r#"(?i)<link[^>]+href=["']([^"']+)["'][^>]*rel=["'][^"']*(?:shortcut\s+icon|apple-touch-icon|icon)[^"']*["']"#,
    )
    .ok()?;
    re_rev
        .captures(html)
        .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
}

fn is_valid_hex(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn percent_decode_basic(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
