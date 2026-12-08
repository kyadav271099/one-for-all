use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use futures_util::StreamExt;
use log::{error, info, warn};
use parking_lot::{Mutex, RwLock};
use reqwest::header::{
    HeaderName, HeaderValue, ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_TYPE,
};
use reqwest::{Response, StatusCode};
use thiserror::Error;
use tokio::sync::{watch, Semaphore};
use url::Url;

use crate::hls_downloader::{
    is_hls_mime, is_hls_url, run_hls_download, HlsProgressSink,
};
use crate::integrity_engine::{
    parse_metalink4_xml, parse_probe_integrity_headers, FinalVerificationOutcome, IntegrityEngine,
    IntegrityHints, ParsedMetalink4, ProbeIntegrityHeaders, RepairOrder,
};
use crate::media_fetcher::{
    is_googlevideo_url, sanitize_youtube_stream_headers, MediaFetcher,
};
use crate::models::{
    now_epoch_secs, sanitize_download_filename, AppSettings, ChecksumAlgorithm, DownloadProtocol,
    DownloadStatus, DownloadTask, IntegrityTelemetry, PendingMux, PendingMuxStatus,
    PieceHashManifest, PostChecksumStatus, SegmentProgress, SegmentStatus, TaskFileEntry,
    DEFAULT_MAX_FILENAME_STEM_CHARS, MAX_CONNECTIONS, MIN_CONNECTIONS,
};
use crate::network::{NetworkError, NetworkManager};
use crate::post_checksum_repair::{
    parse_expected_checksum_input, ChecksumAlgo, PostChecksumContext, PostChecksumRepairEngine,
    SegmentRiskProfile, SegmentRiskSnapshot,
};
use crate::storage::{
    crc32c_buffer_fast, resolve_writable_download_dir, NativeFileHandle, StorageDb, StorageError,
};

/// Minimum uncompleted tail size required before a finished worker steals half a donor's range.
const MIN_WORK_STEAL_BYTES: u64 = 512 * 1024; // 512 KB
/// Per-worker reusable write-coalescing buffer reducing pwrite64 syscalls on 4–16 KB TLS frames.
const WRITE_COALESCE_BYTES: usize = 128 * 1024; // 128 KiB
/// Lock-free atomic speed/progress tick interval (ms); SQLite commits batch every 3 ticks (1.5s).
const TELEMETRY_TICK_MS: u64 = 500;
const SQLITE_CHECKPOINT_TICKS: u32 = 3;
const MAX_SEGMENT_RETRIES: u32 = 12;
const MAX_SIDECAR_BAO_BYTES: usize = 16 * 1024 * 1024;
const MAX_SIDECAR_METALINK_BYTES: usize = 4 * 1024 * 1024;
/// YouTube GVS tuning: 64 KiB GET range probe (never HEAD), 4 MiB max per-request range slice,
/// and conservative connection cap to prevent anti-bot 403 throttling.
const GVS_PROBE_RANGE_END: u64 = 65_535;
const GVS_MAX_CHUNK_BYTES: u64 = 4 * 1024 * 1024;
const GVS_MAX_CONNECTIONS: u8 = 4;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("Storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("Network error: {0}")]
    Network(#[from] NetworkError),
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Task not found: {0}")]
    TaskNotFound(String),
    #[error("Invalid task state: {0}")]
    InvalidState(String),
    #[error("Invalid URL: {0}")]
    InvalidUrl(String),
}

#[derive(Debug, Clone)]
pub struct CreateTaskRequest {
    pub id: Option<String>,
    pub url: String,
    pub file_name: Option<String>,
    pub dest_dir: Option<String>,
    pub protocol: DownloadProtocol,
    pub mime_type: Option<String>,
    pub max_connections: Option<u8>,
    pub custom_headers: HashMap<String, String>,
    pub expected_checksum: Option<String>,
    pub expected_checksum_algo: ChecksumAlgorithm,
    pub piece_manifest: Option<PieceHashManifest>,
    pub integrity_hints: IntegrityHints,
    pub source_video_id: Option<String>,
}

/// Defensive protocol normalization: any `.m3u8` URL, HLS playlist URL, or HLS/MPEGURL
/// MIME type ALWAYS routes to `DownloadProtocol::Hls` regardless of what protocol the
/// caller requested (e.g. `"youtube"` or `"http"`).
pub fn normalize_download_protocol(
    requested: DownloadProtocol,
    url: &str,
    mime_type: Option<&str>,
) -> DownloadProtocol {
    let lower_url = url.trim().to_ascii_lowercase();
    let mime_is_hls = mime_type
        .map(|m| {
            let lm = m.trim().to_ascii_lowercase();
            is_hls_mime(&lm) || lm.contains("hls")
        })
        .unwrap_or(false);
    if lower_url.contains(".m3u8") || is_hls_url(url) || mime_is_hls {
        DownloadProtocol::Hls
    } else {
        requested
    }
}

struct WorkerSlot {
    connection_index: u8,
    start_byte: AtomicU64,
    end_byte: AtomicU64,
    cursor_byte: AtomicU64,
    downloaded_bytes: AtomicU64,
    cumulative_written_bytes: AtomicU64,
    speed_bps: AtomicU64,
    last_sample_bytes: AtomicU64,
    status: AtomicU8,
    retry_count: AtomicU32,
    last_error: RwLock<Option<String>>,
    override_url: RwLock<Option<String>>,
    risk_profile: SegmentRiskProfile,
    in_flight_crc32c: AtomicU32,
    crc32c_bytes: AtomicU64,
    crc32c_valid: AtomicBool,
}

impl WorkerSlot {
    fn new(index: u8, start_byte: u64, end_byte: u64) -> Self {
        Self {
            connection_index: index,
            start_byte: AtomicU64::new(start_byte),
            end_byte: AtomicU64::new(end_byte),
            cursor_byte: AtomicU64::new(start_byte),
            downloaded_bytes: AtomicU64::new(0),
            cumulative_written_bytes: AtomicU64::new(0),
            speed_bps: AtomicU64::new(0),
            last_sample_bytes: AtomicU64::new(0),
            status: AtomicU8::new(SegmentStatus::Connecting.as_u8()),
            retry_count: AtomicU32::new(0),
            last_error: RwLock::new(None),
            override_url: RwLock::new(None),
            risk_profile: SegmentRiskProfile::default(),
            in_flight_crc32c: AtomicU32::new(0),
            crc32c_bytes: AtomicU64::new(0),
            crc32c_valid: AtomicBool::new(true),
        }
    }

    fn from_saved(seg: &SegmentProgress) -> Self {
        let cursor = seg.start_byte.saturating_add(seg.downloaded_bytes);
        Self {
            connection_index: seg.connection_index,
            start_byte: AtomicU64::new(seg.start_byte),
            end_byte: AtomicU64::new(seg.end_byte),
            cursor_byte: AtomicU64::new(cursor),
            downloaded_bytes: AtomicU64::new(seg.downloaded_bytes),
            cumulative_written_bytes: AtomicU64::new(seg.downloaded_bytes),
            speed_bps: AtomicU64::new(0),
            last_sample_bytes: AtomicU64::new(seg.downloaded_bytes),
            status: AtomicU8::new(seg.status.as_u8()),
            retry_count: AtomicU32::new(seg.retry_count),
            last_error: RwLock::new(seg.last_error.clone()),
            override_url: RwLock::new(None),
            risk_profile: SegmentRiskProfile::default(),
            in_flight_crc32c: AtomicU32::new(0),
            crc32c_bytes: AtomicU64::new(0),
            crc32c_valid: AtomicBool::new(seg.downloaded_bytes == 0),
        }
    }

    fn reset_crc32c_tracking(&self, valid: bool) {
        self.in_flight_crc32c.store(0, Ordering::Release);
        self.crc32c_bytes.store(0, Ordering::Release);
        self.crc32c_valid.store(valid, Ordering::Release);
    }

    fn set_status(&self, status: SegmentStatus) {
        self.status.store(status.as_u8(), Ordering::Release);
    }

    fn status(&self) -> SegmentStatus {
        SegmentStatus::from_u8(self.status.load(Ordering::Acquire))
    }

    fn snapshot(&self) -> SegmentProgress {
        SegmentProgress {
            connection_index: self.connection_index,
            start_byte: self.start_byte.load(Ordering::Acquire),
            end_byte: self.end_byte.load(Ordering::Acquire),
            downloaded_bytes: self.downloaded_bytes.load(Ordering::Acquire),
            speed_bps: self.speed_bps.load(Ordering::Acquire),
            status: self.status(),
            retry_count: self.retry_count.load(Ordering::Acquire),
            last_error: self.last_error.read().clone(),
        }
    }

    fn risk_snapshot(&self) -> SegmentRiskSnapshot {
        let start = self.start_byte.load(Ordering::Acquire);
        let end = self.end_byte.load(Ordering::Acquire);
        let crc_valid = self.crc32c_valid.load(Ordering::Acquire);
        let crc_bytes = self.crc32c_bytes.load(Ordering::Acquire);
        let crc_opt = if crc_valid && crc_bytes > 0 {
            Some(self.in_flight_crc32c.load(Ordering::Acquire))
        } else {
            None
        };
        self.risk_profile
            .snapshot(self.connection_index, start, end, crc_opt, crc_bytes)
    }
}

struct TaskState {
    task: RwLock<DownloadTask>,
    slots: RwLock<Vec<Arc<WorkerSlot>>>,
    repair_queue: Mutex<VecDeque<RepairOrder>>,
    integrity_hints: RwLock<IntegrityHints>,
    probe_headers: RwLock<Option<ProbeIntegrityHeaders>>,
    integrity_engine: RwLock<Option<Arc<IntegrityEngine>>>,
    source_video_id: RwLock<Option<String>>,
    use_gvs_query_range: AtomicBool,
    total_downloaded: AtomicU64,
    estimated_total_bytes: AtomicU64,
    aggregate_speed_bps: AtomicU64,
    base_duration_secs: AtomicU64,
    started_at: RwLock<Option<Instant>>,
    is_running: AtomicBool,
    cancel_tx: Mutex<Option<watch::Sender<bool>>>,
}

impl TaskState {
    fn new(
        task: DownloadTask,
        hints: IntegrityHints,
        source_video_id: Option<String>,
    ) -> Arc<Self> {
        let downloaded = task.downloaded_bytes;
        let total = task.total_bytes;
        let duration = task.duration_secs;
        let saved_slots: Vec<Arc<WorkerSlot>> = task
            .segments
            .iter()
            .map(|s| Arc::new(WorkerSlot::from_saved(s)))
            .collect();
        Arc::new(Self {
            task: RwLock::new(task),
            slots: RwLock::new(saved_slots),
            repair_queue: Mutex::new(VecDeque::new()),
            integrity_hints: RwLock::new(hints),
            probe_headers: RwLock::new(None),
            integrity_engine: RwLock::new(None),
            source_video_id: RwLock::new(source_video_id),
            use_gvs_query_range: AtomicBool::new(false),
            total_downloaded: AtomicU64::new(downloaded),
            estimated_total_bytes: AtomicU64::new(total),
            aggregate_speed_bps: AtomicU64::new(0),
            base_duration_secs: AtomicU64::new(duration),
            started_at: RwLock::new(None),
            is_running: AtomicBool::new(false),
            cancel_tx: Mutex::new(None),
        })
    }

    fn current_duration_secs(&self) -> u64 {
        let base = self.base_duration_secs.load(Ordering::Acquire);
        let live = self
            .started_at
            .read()
            .map(|inst| inst.elapsed().as_secs())
            .unwrap_or(0);
        base.saturating_add(live)
    }

    fn snapshot(&self) -> DownloadTask {
        let mut t = self.task.read().clone();
        let slots = self.slots.read();
        if !slots.is_empty() {
            t.segments = slots.iter().map(|s| s.snapshot()).collect();
        }
        if let Some(ref integrity) = *self.integrity_engine.read() {
            t.integrity = integrity.telemetry_snapshot();
        }
        let est_total = self.estimated_total_bytes.load(Ordering::Relaxed);
        if est_total > 0 {
            t.total_bytes = est_total;
        }
        t.downloaded_bytes = self.total_downloaded.load(Ordering::Relaxed);
        t.speed_bps = self.aggregate_speed_bps.load(Ordering::Relaxed);
        t.duration_secs = self.current_duration_secs();
        t
    }
}

/// IDM-style dynamic work-stealing multi-segment download engine with permanent in-place
/// pre-allocation and the 4-Tier Adaptive Merkle & Composable Verification Engine.
pub struct SegmentEngine {
    storage: Arc<StorageDb>,
    network: Arc<NetworkManager>,
    media_fetcher: Arc<MediaFetcher>,
    post_repair_engine: Arc<PostChecksumRepairEngine>,
    settings: Arc<RwLock<AppSettings>>,
    fallback_download_dir: PathBuf,
    tasks: DashMap<String, Arc<TaskState>>,
    concurrency_limit: RwLock<Arc<Semaphore>>,
    next_id_seq: AtomicU64,
}

impl SegmentEngine {
    pub fn new(
        storage: Arc<StorageDb>,
        network: Arc<NetworkManager>,
        media_fetcher: Arc<MediaFetcher>,
        settings: Arc<RwLock<AppSettings>>,
        fallback_download_dir: PathBuf,
    ) -> Result<Arc<Self>, EngineError> {
        let max_conc = settings.read().max_concurrent_downloads.clamp(1, 16) as usize;
        let post_repair_engine = PostChecksumRepairEngine::new(Arc::clone(&network));
        let engine = Arc::new(Self {
            storage: Arc::clone(&storage),
            network,
            media_fetcher,
            post_repair_engine,
            settings,
            fallback_download_dir,
            tasks: DashMap::new(),
            concurrency_limit: RwLock::new(Arc::new(Semaphore::new(max_conc))),
            next_id_seq: AtomicU64::new(1),
        });

        let restored = storage.load_all_tasks()?;
        for task in restored {
            let hints = IntegrityHints {
                piece_manifest: task.piece_manifest.clone(),
                expected_checksum: task.expected_checksum.clone(),
                expected_checksum_algo: Some(task.expected_checksum_algo),
                ..IntegrityHints::default()
            };
            engine
                .tasks
                .insert(task.id.clone(), TaskState::new(task, hints, None));
        }
        Ok(engine)
    }

    pub fn resolve_writable_dir(&self, preferred: &str) -> Result<(String, bool), EngineError> {
        Ok(resolve_writable_download_dir(
            preferred,
            &self.fallback_download_dir,
        )?)
    }

    fn settings_snapshot(&self) -> AppSettings {
        self.settings.read().clone()
    }

    pub fn update_concurrency_limit(&self, max_concurrent: u8) {
        let clamped = max_concurrent.clamp(1, 16) as usize;
        *self.concurrency_limit.write() = Arc::new(Semaphore::new(clamped));
    }

    pub fn create_and_start_task(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        req: CreateTaskRequest,
    ) -> Result<DownloadTask, EngineError> {
        let parsed =
            Url::parse(req.url.trim()).map_err(|e| EngineError::InvalidUrl(e.to_string()))?;
        let settings_snap = self.settings.read().clone();

        let id = req.id.unwrap_or_else(|| {
            let seq = self.next_id_seq.fetch_add(1, Ordering::Relaxed);
            format!("dl_{}_{}", now_epoch_secs(), seq)
        });

        let effective_protocol = normalize_download_protocol(
            req.protocol,
            req.url.trim(),
            req.mime_type.as_deref(),
        );

        let url_trimmed = req.url.trim();
        let mut file_name = req
            .file_name
            .filter(|n| !n.trim().is_empty())
            .map(|n| sanitize_filename(&n))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| derive_filename_from_url(&parsed));

        if effective_protocol == DownloadProtocol::Hls {
            file_name = normalize_hls_filename(&file_name);
        }

        let preferred_dir = req
            .dest_dir
            .filter(|d| !d.trim().is_empty())
            .unwrap_or_else(|| settings_snap.default_download_dir.clone());

        let (resolved_dir, used_fallback) = self.resolve_writable_dir(&preferred_dir)?;
        let final_path = join_download_path(&resolved_dir, &file_name);

        let max_conns = req
            .max_connections
            .unwrap_or(settings_snap.default_connections)
            .clamp(MIN_CONNECTIONS, MAX_CONNECTIONS);

        let sanitized_headers = if is_googlevideo_url(url_trimmed) {
            sanitize_youtube_stream_headers(url_trimmed, &req.custom_headers)
        } else {
            req.custom_headers
        };

        let expected_algo = match (&req.expected_checksum, req.expected_checksum_algo) {
            (Some(hex), ChecksumAlgorithm::None) => ChecksumAlgorithm::infer_from_hex(hex),
            (_, explicit) => explicit,
        };

        let mut hints = req.integrity_hints;
        if hints.piece_manifest.is_none() {
            hints.piece_manifest = req.piece_manifest.clone();
        }
        if hints.expected_checksum.is_none() {
            hints.expected_checksum = req.expected_checksum.clone();
        }
        if hints.expected_checksum_algo.is_none() {
            hints.expected_checksum_algo = Some(expected_algo);
        }

        info!(
            "Enqueuing download task_id={} protocol={:?} conns={} fallback_dir={} final_path='{}' url='{}'",
            id,
            effective_protocol,
            max_conns,
            used_fallback,
            final_path,
            url_trimmed
        );

        let task = DownloadTask {
            id: id.clone(),
            name: file_name.clone(),
            url: url_trimmed.to_string(),
            final_path,
            protocol: effective_protocol,
            status: DownloadStatus::Downloading,
            total_bytes: 0,
            downloaded_bytes: 0,
            speed_bps: 0,
            duration_secs: 0,
            created_at_epoch: now_epoch_secs(),
            completed_at_epoch: None,
            max_connections: max_conns,
            supports_range: false,
            custom_headers: sanitized_headers,
            expected_checksum: req.expected_checksum,
            expected_checksum_algo: expected_algo,
            computed_checksums: Default::default(),
            piece_manifest: req.piece_manifest,
            integrity: IntegrityTelemetry::default(),
            post_checksum_report: None,
            pending_mux: None,
            files: vec![TaskFileEntry {
                index: 0,
                relative_path: file_name,
                size_bytes: 0,
                downloaded_bytes: 0,
                selected: true,
            }],
            segments: Vec::new(),
            error_message: None,
        };

        // Persist parent row synchronously BEFORE launching background workers/telemetry ticks
        self.storage.upsert_task(&task)?;
        let state = TaskState::new(task.clone(), hints, req.source_video_id);
        self.tasks.insert(id.clone(), Arc::clone(&state));
        crate::bump_state_version();
        self.spawn_task_runner(rt, state);
        Ok(task)
    }

    pub fn pause_task(&self, task_id: &str) -> Result<(), EngineError> {
        let entry = self
            .tasks
            .get(task_id)
            .ok_or_else(|| EngineError::TaskNotFound(task_id.to_string()))?;
        let state = Arc::clone(entry.value());

        if let Some(tx) = state.cancel_tx.lock().as_ref() {
            let _ = tx.send(true);
        }

        let snap = {
            let mut task = state.task.write();
            if task.status == DownloadStatus::Downloading || task.status == DownloadStatus::Verifying
            {
                task.status = DownloadStatus::Paused;
            }
            state.aggregate_speed_bps.store(0, Ordering::Release);
            let dur = state.current_duration_secs();
            state.base_duration_secs.store(dur, Ordering::Release);
            *state.started_at.write() = None;
            task.duration_secs = dur;
            task.speed_bps = 0;
            task.downloaded_bytes = state.total_downloaded.load(Ordering::Acquire);
            if let Some(ref integrity) = *state.integrity_engine.read() {
                task.integrity = integrity.telemetry_snapshot();
            }
            let slots = state.slots.read();
            if !slots.is_empty() {
                task.segments = slots.iter().map(|s| s.snapshot()).collect();
            }
            task.clone()
        };

        self.storage.upsert_task(&snap)?;
        crate::bump_state_version();
        Ok(())
    }

    pub fn resume_task(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        task_id: &str,
    ) -> Result<(), EngineError> {
        let entry = self
            .tasks
            .get(task_id)
            .ok_or_else(|| EngineError::TaskNotFound(task_id.to_string()))?;
        let state = Arc::clone(entry.value());

        if state.is_running.load(Ordering::Acquire) {
            return Ok(());
        }

        {
            let mut task = state.task.write();
            if task.status == DownloadStatus::Completed {
                return Ok(());
            }
            task.status = DownloadStatus::Downloading;
            task.error_message = None;
            let _ = self.storage.upsert_task(&task);
        }

        crate::bump_state_version();
        self.spawn_task_runner(rt, state);
        Ok(())
    }

    /// Refresh Download Address: replaces expired URL/cookies/headers for a Paused or Failed
    /// task while preserving ALL saved segment byte offsets and already-written bytes on disk.
    pub fn update_task_url(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        task_id: &str,
        new_url: &str,
        new_headers: Option<HashMap<String, String>>,
        auto_resume: bool,
    ) -> Result<DownloadTask, EngineError> {
        let trimmed = new_url.trim();
        Url::parse(trimmed).map_err(|e| EngineError::InvalidUrl(e.to_string()))?;

        let state = {
            let entry = self
                .tasks
                .get(task_id)
                .ok_or_else(|| EngineError::TaskNotFound(task_id.to_string()))?;
            Arc::clone(entry.value())
        };

        if state.is_running.load(Ordering::Acquire) {
            self.pause_task(task_id)?;
        }

        let sanitized_headers = new_headers.map(|h| {
            if is_googlevideo_url(trimmed) {
                sanitize_youtube_stream_headers(trimmed, &h)
            } else {
                h
            }
        });

        let updated = {
            let mut task = state.task.write();
            if task.status == DownloadStatus::Completed {
                return Err(EngineError::InvalidState(
                    "Cannot refresh URL on an already completed task".into(),
                ));
            }
            task.url = trimmed.to_string();
            if let Some(ref headers) = sanitized_headers {
                task.custom_headers = headers.clone();
            }
            task.error_message = None;
            task.status = DownloadStatus::Paused;
            task.clone()
        };

        for slot in state.slots.read().iter() {
            slot.risk_profile.record_url_refresh();
        }

        self.storage
            .update_task_url(task_id, trimmed, sanitized_headers.as_ref())?;
        crate::bump_state_version();

        if auto_resume {
            self.resume_task(rt, task_id)?;
        }
        Ok(updated)
    }

    pub fn delete_task(&self, task_id: &str, remove_file: bool) -> Result<(), EngineError> {
        let _ = self.pause_task(task_id);
        if let Some((_, state)) = self.tasks.remove(task_id) {
            if remove_file {
                let path = state.task.read().final_path.clone();
                let _ = std::fs::remove_file(path);
            }
        }
        self.storage.delete_task(task_id)?;
        crate::bump_state_version();
        Ok(())
    }

    pub fn snapshot_tasks(&self) -> Vec<DownloadTask> {
        let mut list: Vec<DownloadTask> = self.tasks.iter().map(|e| e.value().snapshot()).collect();
        list.sort_by(|a, b| b.created_at_epoch.cmp(&a.created_at_epoch));
        list
    }

    pub fn snapshot_task(&self, task_id: &str) -> Option<DownloadTask> {
        self.tasks.get(task_id).map(|e| e.value().snapshot())
    }

    pub fn active_summary(&self) -> (u32, u64) {
        let mut active = 0u32;
        let mut total_speed = 0u64;
        for entry in self.tasks.iter() {
            let s = entry.value();
            if s.is_running.load(Ordering::Acquire) {
                active += 1;
                total_speed = total_speed.saturating_add(s.aggregate_speed_bps.load(Ordering::Acquire));
            }
        }
        (active, total_speed)
    }

    /// Sets or updates a task's expected checksum (auto-parsing `"sha256:..."`, `"blake3:..."`,
    /// or raw hex lengths `8/32/40/64/128`), persists it to SQLite, and immediately triggers
    /// background verification & 3-stage auto-repair if the task has already finished downloading.
    pub fn set_expected_checksum(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        task_id: &str,
        algo_label: &str,
        expected_hex: &str,
    ) -> Result<bool, EngineError> {
        let entry = self
            .tasks
            .get(task_id)
            .ok_or_else(|| EngineError::TaskNotFound(task_id.to_string()))?;
        let state = Arc::clone(entry.value());

        let parsed = parse_expected_checksum_input(expected_hex, ChecksumAlgo::from_label(algo_label))
            .ok_or_else(|| {
                EngineError::InvalidState(format!(
                    "Unsupported or malformed expected checksum: {expected_hex}"
                ))
            })?;

        let should_verify_now = {
            let mut task = state.task.write();
            task.expected_checksum = Some(parsed.expected_hex.clone());
            task.expected_checksum_algo = parsed.algo.to_model();
            let ready = !state.is_running.load(Ordering::Acquire)
                && matches!(task.status, DownloadStatus::Completed | DownloadStatus::Failed)
                && Path::new(&task.final_path).exists();
            if ready {
                task.status = DownloadStatus::Verifying;
                task.error_message = None;
            }
            self.storage.upsert_task(&task)?;
            ready
        };

        {
            let mut hints = state.integrity_hints.write();
            hints.expected_checksum = Some(parsed.expected_hex);
            hints.expected_checksum_algo = Some(parsed.algo.to_model());
        }

        crate::bump_state_version();
        if should_verify_now {
            let engine = Arc::clone(self);
            rt.spawn(async move {
                engine.run_manual_post_verification(state).await;
            });
        }

        Ok(true)
    }

    /// Manually triggers background post-download checksum verification and 3-stage smart
    /// auto-repair on a Completed or Failed task.
    pub fn trigger_checksum_verify_and_repair(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        task_id: &str,
    ) -> Result<bool, EngineError> {
        let entry = self
            .tasks
            .get(task_id)
            .ok_or_else(|| EngineError::TaskNotFound(task_id.to_string()))?;
        let state = Arc::clone(entry.value());

        if state.is_running.load(Ordering::Acquire) {
            return Ok(false);
        }

        {
            let mut task = state.task.write();
            if !Path::new(&task.final_path).exists() {
                return Err(EngineError::InvalidState(
                    "Target file does not exist on disk".into(),
                ));
            }
            task.status = DownloadStatus::Verifying;
            task.error_message = None;
            self.storage.upsert_task(&task)?;
        }
        crate::bump_state_version();

        let engine = Arc::clone(self);
        rt.spawn(async move {
            engine.run_manual_post_verification(state).await;
        });

        Ok(true)
    }

    /// Persists pending Android `MediaMuxer` handoff metadata on the primary video task when
    /// adaptive video + audio tracks both finish and no bundled `ffmpeg` binary is present.
    pub fn set_pending_mux(
        &self,
        task_id: &str,
        pending_mux: PendingMux,
    ) -> Result<(), EngineError> {
        let entry = self
            .tasks
            .get(task_id)
            .ok_or_else(|| EngineError::TaskNotFound(task_id.to_string()))?;
        let state = Arc::clone(entry.value());
        let mut task = state.task.write();
        task.pending_mux = Some(pending_mux);
        self.storage.upsert_task(&task)?;
        crate::bump_state_version();
        Ok(())
    }

    /// Updates task metadata after Kotlin's `MediaMuxer` (or `ffmpeg`) completes muxing.
    pub fn mark_mux_finished(
        &self,
        task_id: &str,
        final_output_path: Option<&str>,
        ok: bool,
        err_msg: Option<String>,
    ) -> Result<(), EngineError> {
        let entry = self
            .tasks
            .get(task_id)
            .ok_or_else(|| EngineError::TaskNotFound(task_id.to_string()))?;
        let state = Arc::clone(entry.value());
        let mut task = state.task.write();

        if let Some(ref mut mux) = task.pending_mux {
            mux.status = if ok {
                PendingMuxStatus::Completed
            } else {
                PendingMuxStatus::Failed
            };
            mux.error_message = err_msg.clone();
        }
        if ok {
            if let Some(out_path) = final_output_path.filter(|s| !s.trim().is_empty()) {
                task.final_path = out_path.to_string();
                if let Some(file_name) = Path::new(out_path).file_name().and_then(|n| n.to_str()) {
                    task.name = file_name.to_string();
                    if let Some(first_file) = task.files.first_mut() {
                        first_file.relative_path = file_name.to_string();
                    }
                }
                if let Ok(meta) = std::fs::metadata(out_path) {
                    let sz = meta.len();
                    task.total_bytes = sz;
                    task.downloaded_bytes = sz;
                    state.estimated_total_bytes.store(sz, Ordering::Relaxed);
                    state.total_downloaded.store(sz, Ordering::Release);
                    if let Some(first_file) = task.files.first_mut() {
                        first_file.size_bytes = sz;
                        first_file.downloaded_bytes = sz;
                    }
                }
            }
            task.status = DownloadStatus::Completed;
            task.error_message = None;
            info!("Muxing finalized for task {}: '{}'", task.id, task.final_path);
        } else {
            let reason = err_msg.unwrap_or_else(|| "Adaptive stream muxing failed".to_string());
            warn!("Muxing failed for task {}: {}", task.id, reason);
            task.error_message = Some(reason);
        }

        self.storage.upsert_task(&task)?;
        crate::bump_state_version();
        Ok(())
    }

    async fn run_manual_post_verification(self: Arc<Self>, state: Arc<TaskState>) {
        if state
            .is_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let settings = self.settings_snapshot();
        let ctx = self.build_post_checksum_context(&state, None);
        let outcome = self.post_repair_engine.verify_and_repair(ctx, &settings).await;

        {
            let mut task = state.task.write();
            task.computed_checksums = outcome.computed_checksums;
            let report = outcome.report;
            let failed_msg = report.detail_message.clone();
            let status_ok = matches!(
                report.status,
                PostChecksumStatus::Verified
                    | PostChecksumStatus::RepairedAndVerified
                    | PostChecksumStatus::Skipped
            );
            task.post_checksum_report = Some(report);
            if let Some(ref integrity) = *state.integrity_engine.read() {
                task.integrity = integrity.telemetry_snapshot();
            }
            if status_ok {
                task.status = DownloadStatus::Completed;
                if task.completed_at_epoch.is_none() {
                    task.completed_at_epoch = Some(now_epoch_secs());
                }
                task.error_message = None;
            } else {
                task.status = DownloadStatus::Failed;
                task.error_message = failed_msg.or_else(|| {
                    Some("Post-download checksum verification failed".to_string())
                });
            }
            let _ = self.storage.update_existing_task(&task);
        }

        state.is_running.store(false, Ordering::Release);
        crate::bump_state_version();
    }

    fn build_post_checksum_context(
        &self,
        state: &TaskState,
        verified_crc32c_hex: Option<String>,
    ) -> PostChecksumContext {
        let task = state.task.read().clone();
        let probe_headers = state.probe_headers.read().clone();
        let integrity_engine = state.integrity_engine.read().clone();
        let segment_risks: Vec<SegmentRiskSnapshot> = state
            .slots
            .read()
            .iter()
            .map(|s| s.risk_snapshot())
            .collect();
        let extra_mirrors = state.integrity_hints.read().mirrors.clone();
        let mut existing_computed = task.computed_checksums.clone();
        if existing_computed.crc32c.is_none() {
            existing_computed.crc32c = verified_crc32c_hex;
        }
        let disk_len = std::fs::metadata(&task.final_path)
            .map(|m| m.len())
            .unwrap_or(0);
        let total_bytes = if task.total_bytes > 0 {
            task.total_bytes
        } else {
            disk_len.max(state.total_downloaded.load(Ordering::Acquire))
        };

        PostChecksumContext {
            task_id: task.id,
            primary_url: task.url,
            final_path: PathBuf::from(&task.final_path),
            total_bytes,
            supports_range: task.supports_range,
            custom_headers: task.custom_headers,
            user_expected_checksum: task.expected_checksum,
            user_expected_algo: task.expected_checksum_algo,
            probe_headers,
            integrity_engine,
            segment_risks,
            extra_mirrors,
            existing_computed,
        }
    }

    fn spawn_task_runner(self: &Arc<Self>, rt: &tokio::runtime::Handle, state: Arc<TaskState>) {
        if state
            .is_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let (cancel_tx, cancel_rx) = watch::channel(false);
        *state.cancel_tx.lock() = Some(cancel_tx);

        let engine = Arc::clone(self);
        rt.spawn(async move {
            let sem = Arc::clone(&engine.concurrency_limit.read());
            let _permit = match sem.acquire_owned().await {
                Ok(p) => p,
                Err(_) => {
                    state.is_running.store(false, Ordering::Release);
                    return;
                }
            };

            if *cancel_rx.borrow() {
                state.is_running.store(false, Ordering::Release);
                return;
            }

            *state.started_at.write() = Some(Instant::now());
            let outcome = Arc::clone(&engine)
                .run_download_task(Arc::clone(&state), cancel_rx.clone())
                .await;

            // Finalize runtime timing & running flag
            let elapsed_total = state.current_duration_secs();
            state
                .base_duration_secs
                .store(elapsed_total, Ordering::Release);
            *state.started_at.write() = None;
            state.aggregate_speed_bps.store(0, Ordering::Release);
            state.is_running.store(false, Ordering::Release);

            if let Err(err) = outcome {
                if !*cancel_rx.borrow() {
                    let mut task = state.task.write();
                    task.status = DownloadStatus::Failed;
                    task.speed_bps = 0;
                    task.duration_secs = elapsed_total;
                    task.error_message = Some(err.to_string());
                    if let Some(ref integrity) = *state.integrity_engine.read() {
                        task.integrity = integrity.telemetry_snapshot();
                    }
                    let slots = state.slots.read();
                    if !slots.is_empty() {
                        task.segments = slots.iter().map(|s| s.snapshot()).collect();
                    }
                    let _ = engine.storage.update_existing_task(&task);
                    error!("Download task {} failed: {err}", task.id);
                }
            }
            crate::bump_state_version();
        });
    }

    async fn run_download_task(
        self: Arc<Self>,
        state: Arc<TaskState>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<(), EngineError> {
        let initial_task = state.task.read().clone();

        // Dispatch HLS playlists directly to the native Rust parallel HLS downloader
        if initial_task.protocol == DownloadProtocol::Hls
            || initial_task.url.to_ascii_lowercase().contains(".m3u8")
            || is_hls_url(&initial_task.url)
        {
            return self.run_hls_task(state, cancel_rx).await;
        }

        let settings = self.settings.read().clone();
        let mut active_url = initial_task.url.clone();
        let mut active_headers = if is_googlevideo_url(&active_url) {
            sanitize_youtube_stream_headers(&active_url, &initial_task.custom_headers)
        } else {
            initial_task.custom_headers.clone()
        };

        if is_googlevideo_url(&active_url) && active_headers != initial_task.custom_headers {
            let mut task = state.task.write();
            task.custom_headers = active_headers.clone();
            let _ = self.storage.update_existing_task(&task);
        }

        let mut initial_response_for_seg0: Option<Response> = None;
        let mut probe_integrity = ProbeIntegrityHeaders::default();

        // Determine if we are resuming from persisted segment offsets or probing fresh
        let is_resuming = initial_task.total_bytes > 0
            && initial_task.supports_range
            && !state.slots.read().is_empty();

        let (total_bytes, supports_range, final_path, target_connections) = if is_resuming {
            let slot_count = state.slots.read().len().clamp(1, MAX_CONNECTIONS as usize) as u8;
            (
                initial_task.total_bytes,
                true,
                initial_task.final_path.clone(),
                slot_count,
            )
        } else {
            let mut resp = self
                .send_initial_probe(&active_url, &settings, &active_headers, false)
                .await?;
            let mut used_gvs_query_range = false;

            let is_yt_task = is_googlevideo_url(&active_url)
                || initial_task.protocol == DownloadProtocol::YouTube;

            // YouTube GVS 403 / Range self-healing ladder:
            // 1. Clean headers + `&range=0-65535` query range (no HTTP Range header)
            // 2. Fallback to browser-sniffed PO-token stream or fresh IOS `hlsManifestUrl` / multi-client stream
            if is_yt_task && !resp.status().is_success() {
                let first_status = resp.status().as_u16();
                warn!(
                    "Task {} initial YouTube probe HTTP {} for {}; trying clean &range=0-{} fallback",
                    initial_task.id, first_status, active_url, GVS_PROBE_RANGE_END
                );
                if matches!(first_status, 400 | 403 | 416) {
                    if let Ok(q_resp) = self
                        .send_initial_probe(&active_url, &settings, &active_headers, true)
                        .await
                    {
                        if q_resp.status().is_success() {
                            resp = q_resp;
                            used_gvs_query_range = true;
                            state.use_gvs_query_range.store(true, Ordering::Release);
                            info!(
                                "Task {} YouTube GVS &range= query probe succeeded (HTTP {})",
                                initial_task.id,
                                resp.status().as_u16()
                            );
                        }
                    }
                }

                if !resp.status().is_success() {
                    let known_vid = state.source_video_id.read().clone();
                    if let Some(fallback) = self
                        .media_fetcher
                        .resolve_youtube_403_fallback(&active_url, known_vid.as_deref(), &settings)
                        .await
                    {
                        info!(
                            "Task {} YouTube HTTP {} self-healed via {} (hls={})",
                            initial_task.id,
                            resp.status().as_u16(),
                            fallback.description,
                            fallback.is_hls
                        );
                        if fallback.is_hls {
                            {
                                let mut task = state.task.write();
                                task.protocol = DownloadProtocol::Hls;
                                task.url = fallback.url;
                                task.custom_headers = fallback.headers;
                                task.error_message = None;
                                // Strip adaptive `.video.part` suffix so HLS saves a directly playable file
                                let cleaned_base = task
                                    .name
                                    .strip_suffix(".video.part")
                                    .unwrap_or(&task.name)
                                    .to_string();
                                let norm_name = normalize_hls_filename(&cleaned_base);
                                if let Some(parent) = Path::new(&task.final_path).parent() {
                                    task.final_path =
                                        join_download_path(&parent.to_string_lossy(), &norm_name);
                                }
                                task.name = norm_name.clone();
                                if let Some(first_file) = task.files.first_mut() {
                                    first_file.relative_path = norm_name;
                                }
                                let _ = self.storage.update_existing_task(&task);
                            }
                            crate::bump_state_version();
                            drop(resp);
                            return self.run_hls_task(state, cancel_rx).await;
                        } else {
                            active_url = fallback.url;
                            active_headers = if is_googlevideo_url(&active_url) {
                                sanitize_youtube_stream_headers(&active_url, &fallback.headers)
                            } else {
                                fallback.headers
                            };
                            {
                                let mut task = state.task.write();
                                task.url = active_url.clone();
                                task.custom_headers = active_headers.clone();
                                task.error_message = None;
                                let _ = self.storage.update_existing_task(&task);
                            }
                            crate::bump_state_version();
                            state.use_gvs_query_range.store(false, Ordering::Release);
                            used_gvs_query_range = false;
                            resp = self
                                .send_initial_probe(&active_url, &settings, &active_headers, false)
                                .await?;
                            if is_googlevideo_url(&active_url)
                                && matches!(resp.status().as_u16(), 400 | 403 | 416)
                            {
                                if let Ok(q_resp) = self
                                    .send_initial_probe(
                                        &active_url,
                                        &settings,
                                        &active_headers,
                                        true,
                                    )
                                    .await
                                {
                                    if q_resp.status().is_success() {
                                        resp = q_resp;
                                        used_gvs_query_range = true;
                                        state.use_gvs_query_range.store(true, Ordering::Release);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let status = resp.status();
            info!(
                "Task {} initial probe HTTP {} for {}",
                initial_task.id,
                status.as_u16(),
                active_url
            );
            if !status.is_success() {
                error!(
                    "Task {} rejected by server with HTTP {} for {}",
                    initial_task.id,
                    status.as_u16(),
                    active_url
                );
                return Err(EngineError::InvalidState(format!(
                    "Server returned HTTP {}",
                    status.as_u16()
                )));
            }

            // Auto-promote extensionless HLS URLs discovered via Content-Type header
            let resp_ct = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if is_hls_mime(resp_ct) {
                info!(
                    "Task {} detected HLS Content-Type '{}'; switching to native Rust HLS downloader",
                    initial_task.id, resp_ct
                );
                {
                    let mut task = state.task.write();
                    task.protocol = DownloadProtocol::Hls;
                    let norm_name = normalize_hls_filename(&task.name);
                    if let Some(parent) = Path::new(&task.final_path).parent() {
                        task.final_path =
                            join_download_path(&parent.to_string_lossy(), &norm_name);
                    }
                    task.name = norm_name.clone();
                    if let Some(first_file) = task.files.first_mut() {
                        first_file.relative_path = norm_name;
                    }
                    let _ = self.storage.update_existing_task(&task);
                }
                drop(resp);
                return self.run_hls_task(state, cancel_rx).await;
            }

            let mut probe = inspect_probe_response(&resp);
            let is_gvs = is_googlevideo_url(&active_url);
            if is_gvs {
                if let Some(clen) = parse_gvs_clen(&active_url) {
                    if probe.total_bytes == 0 || (used_gvs_query_range && clen > probe.total_bytes) {
                        probe.total_bytes = clen;
                    }
                    probe.supports_range = true;
                }
            }

            probe_integrity = parse_probe_integrity_headers(resp.headers(), &active_url);
            *state.probe_headers.write() = Some(probe_integrity.clone());

            let mut updated_path = initial_task.final_path.clone();
            let mut updated_name = initial_task.name.clone();

            if let Some(disp_name) = probe.suggested_filename {
                if let Some(parent) = Path::new(&updated_path).parent() {
                    updated_name = disp_name.clone();
                    updated_path = join_download_path(&parent.to_string_lossy(), &disp_name);
                }
            }

            let configured = initial_task
                .max_connections
                .clamp(MIN_CONNECTIONS, MAX_CONNECTIONS);
            let effective_conns = if probe.supports_range && probe.total_bytes > 0 {
                let max_by_size = (probe.total_bytes / MIN_WORK_STEAL_BYTES).max(1);
                let mut conns = configured.min(max_by_size.min(MAX_CONNECTIONS as u64) as u8);
                if is_gvs {
                    conns = conns.min(GVS_MAX_CONNECTIONS).max(1);
                }
                conns
            } else {
                1
            };

            {
                let mut task = state.task.write();
                task.name = updated_name.clone();
                task.final_path = updated_path.clone();
                task.total_bytes = probe.total_bytes;
                task.supports_range = probe.supports_range;
                task.max_connections = effective_conns;
                if let Some(first_file) = task.files.first_mut() {
                    first_file.relative_path = updated_name;
                    first_file.size_bytes = probe.total_bytes;
                }
            }
            state
                .estimated_total_bytes
                .store(probe.total_bytes, Ordering::Relaxed);
            crate::bump_state_version();

            if is_gvs && (probe.supports_range || used_gvs_query_range) {
                // Drain the <=64 KiB GVS probe body so the pooled keep-alive socket is recycled
                // cleanly, and let Slot 0 start at byte 0 with 4 MiB GVS chunk slicing.
                let _ = resp.bytes().await;
            } else {
                initial_response_for_seg0 = Some(resp);
            }
            (
                probe.total_bytes,
                probe.supports_range,
                updated_path,
                effective_conns,
            )
        };

        // Optional safe sidecar fetch for Tier 1a (.bao) or Tier 3 (.meta4) discovered via Link headers
        let mut fetched_bao_outboard: Option<Vec<u8>> = None;
        let mut parsed_metalink: Option<ParsedMetalink4> = None;

        if settings.adaptive_integrity_enabled {
            if let Some(ref bao_url) = probe_integrity.bao_outboard_url {
                fetched_bao_outboard = self
                    .fetch_safe_sidecar_bytes(bao_url, &settings, MAX_SIDECAR_BAO_BYTES)
                    .await;
            }
            if fetched_bao_outboard.is_none() {
                if let Some(ref ml_url) = probe_integrity.metalink_url {
                    if let Some(xml_bytes) = self
                        .fetch_safe_sidecar_bytes(ml_url, &settings, MAX_SIDECAR_METALINK_BYTES)
                        .await
                    {
                        if let Ok(xml_str) = std::str::from_utf8(&xml_bytes) {
                            parsed_metalink = parse_metalink4_xml(xml_str);
                        }
                    }
                }
            }
        }

        // Negotiate highest tier of the 4-Tier Adaptive Merkle & Composable Verification Engine
        let integrity_engine = {
            let hints = state.integrity_hints.read().clone();
            Arc::new(IntegrityEngine::negotiate(
                &active_url,
                total_bytes,
                &hints,
                &probe_integrity,
                parsed_metalink,
                fetched_bao_outboard,
                settings.etag_if_range_guard,
            ))
        };
        *state.integrity_engine.write() = Some(Arc::clone(&integrity_engine));
        {
            let mut task = state.task.write();
            task.integrity = integrity_engine.telemetry_snapshot();
        }

        // Permanent in-place pre-allocation via C++20 fallocate/ftruncate (with EACCES fallback)
        let file_handle = Arc::new(self.open_output_file_with_fallback(
            &state,
            &final_path,
            total_bytes,
        )?);

        // Initialize or reuse worker slots
        let slots: Vec<Arc<WorkerSlot>> = if is_resuming {
            state.slots.read().clone()
        } else {
            let built = build_initial_slots(total_bytes, supports_range, target_connections);
            *state.slots.write() = built.clone();
            {
                let mut task = state.task.write();
                task.segments = built.iter().map(|s| s.snapshot()).collect();
                let _ = self.storage.update_existing_task(&task);
            }
            built
        };

        // Spawn 500ms lock-free atomic telemetry loop with 1.5s batched SQLite checkpointing
        let (checkpoint_stop_tx, mut checkpoint_stop_rx) = watch::channel(false);
        let cp_engine = Arc::clone(&self);
        let cp_state = Arc::clone(&state);
        let cp_handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(TELEMETRY_TICK_MS));
            ticker.tick().await;
            let mut last_tick = Instant::now();
            let mut tick_count: u32 = 0;
            loop {
                tokio::select! {
                    _ = checkpoint_stop_rx.changed() => break,
                    _ = ticker.tick() => {
                        let now = Instant::now();
                        let elapsed_ms = now.duration_since(last_tick).as_millis() as u64;
                        last_tick = now;
                        tick_count = tick_count.wrapping_add(1);
                        let persist = (tick_count % SQLITE_CHECKPOINT_TICKS) == 0;
                        cp_engine.record_telemetry_tick(&cp_state, elapsed_ms, persist);
                    }
                }
            }
        });

        // Spawn concurrent segment workers (1..=32) with work-stealing dynamic splitting
        let mut join_handles = Vec::with_capacity(slots.len());
        let mut seg0_response = initial_response_for_seg0;

        for (idx, slot) in slots.iter().enumerate() {
            let worker_engine = Arc::clone(&self);
            let worker_state = Arc::clone(&state);
            let worker_file = Arc::clone(&file_handle);
            let worker_slot = Arc::clone(slot);
            let worker_integrity = Arc::clone(&integrity_engine);
            let worker_cancel = cancel_rx.clone();
            let initial_resp = if idx == 0 { seg0_response.take() } else { None };

            join_handles.push(tokio::spawn(async move {
                worker_engine
                    .run_worker(
                        worker_state,
                        worker_file,
                        worker_slot,
                        worker_integrity,
                        worker_cancel,
                        initial_resp,
                        supports_range,
                    )
                    .await
            }));
        }

        let mut first_error: Option<EngineError> = None;
        for handle in join_handles {
            match handle.await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
                Err(join_err) => {
                    if first_error.is_none() {
                        first_error = Some(EngineError::InvalidState(join_err.to_string()));
                    }
                }
            }
        }

        let _ = checkpoint_stop_tx.send(true);
        let _ = cp_handle.await;

        let _ = file_handle.fsync();
        self.record_telemetry_tick(&state, 1000, true);

        if *cancel_rx.borrow() {
            let _ = file_handle.close();
            return Ok(());
        }

        if let Some(err) = first_error {
            let _ = file_handle.close();
            return Err(err);
        }

        // Transition to Verifying while file handle is still open for zero-re-read & pinpoint checks
        {
            let mut task = state.task.write();
            task.status = DownloadStatus::Verifying;
            task.speed_bps = 0;
            if task.total_bytes == 0 {
                let dl = state.total_downloaded.load(Ordering::Acquire);
                task.total_bytes = dl;
                state.estimated_total_bytes.store(dl, Ordering::Relaxed);
            }
            task.integrity = integrity_engine.telemetry_snapshot();
            let _ = self.storage.update_existing_task(&task);
        }
        crate::bump_state_version();

        // 4-Tier Adaptive Completion Verification (with Tier 4 high-risk pinpoint auto-repair pass)
        let mut final_outcome = integrity_engine.verify_on_completion(&file_handle, supports_range);
        if let FinalVerificationOutcome::NeedsPinpointRepair(repair_orders) = final_outcome {
            warn!(
                "Executing {} Tier-4 high-risk pinpoint repair(s) before final digest re-check",
                repair_orders.len()
            );
            {
                let mut q = state.repair_queue.lock();
                for order in repair_orders {
                    q.push_back(order);
                }
            }
            if let Some(repair_slot) = slots.first() {
                let repair_res = Arc::clone(&self)
                    .run_worker(
                        Arc::clone(&state),
                        Arc::clone(&file_handle),
                        Arc::clone(repair_slot),
                        Arc::clone(&integrity_engine),
                        cancel_rx.clone(),
                        None,
                        supports_range,
                    )
                    .await;
                if let Err(err) = repair_res {
                    let _ = file_handle.close();
                    return Err(err);
                }
                let _ = file_handle.fsync();
            }
            final_outcome = integrity_engine.verify_on_completion(&file_handle, false);
        }

        // Release file descriptor now that all in-place writes and streaming repairs finished
        let _ = file_handle.close();

        let (zero_reread_ok, verified_crc32c_hex, precheck_failure) = match final_outcome {
            FinalVerificationOutcome::Verified {
                zero_reread,
                verified_crc32c_hex,
                ..
            } => (zero_reread, verified_crc32c_hex, None),
            FinalVerificationOutcome::Failed(reason) => (false, None, Some(reason)),
            FinalVerificationOutcome::NeedsPinpointRepair(_) => (false, None, None),
        };

        // Run Ultra-Fast Post-Download Checksum Verification & 3-Stage Smart Auto-Repair Engine:
        // - Zero-re-read O(log N) CRC32C when applicable
        // - Parallel Rayon NEON BLAKE3 over 64 MB sliding windows
        // - C++20 mmap64 + ARMv8 Crypto SHA-256 / SHA-512 / SHA-1 / MD5 / CRC32
        // - Stage 1 (Pinpoint Tree) -> Stage 2 (Risk-Scored Segments) -> Stage 3 (Delta-Probe Bisection)
        let post_ctx = self.build_post_checksum_context(&state, verified_crc32c_hex.clone());
        let post_outcome = self
            .post_repair_engine
            .verify_and_repair(post_ctx, &settings)
            .await;

        let mut task = state.task.write();
        task.computed_checksums = post_outcome.computed_checksums;
        task.downloaded_bytes = state.total_downloaded.load(Ordering::Acquire);
        task.duration_secs = state.current_duration_secs();
        task.speed_bps = 0;
        task.segments = state.slots.read().iter().map(|s| s.snapshot()).collect();
        task.integrity = integrity_engine.telemetry_snapshot();

        let report = post_outcome.report;
        let report_status = report.status;
        let report_detail = report.detail_message.clone();
        let report_zero_reread = report.zero_reread;
        task.post_checksum_report = Some(report);

        let failed_reason = match report_status {
            PostChecksumStatus::Mismatch | PostChecksumStatus::RepairFailed => report_detail
                .or(precheck_failure)
                .or_else(|| Some("Post-download checksum verification failed".to_string())),
            PostChecksumStatus::AutoRepairing => report_detail
                .or(precheck_failure)
                .or_else(|| Some("Post-download auto-repair interrupted before completion".to_string())),
            PostChecksumStatus::Skipped => precheck_failure,
            PostChecksumStatus::Verified | PostChecksumStatus::RepairedAndVerified => None,
        };

        if let Some(reason) = failed_reason {
            task.status = DownloadStatus::Failed;
            task.error_message = Some(reason);
            let _ = self.storage.update_existing_task(&task);
            crate::bump_state_version();
            return Ok(());
        }

        task.status = DownloadStatus::Completed;
        task.completed_at_epoch = Some(now_epoch_secs());
        task.error_message = None;
        let final_total_bytes = task.total_bytes;
        let final_downloaded_bytes = task.downloaded_bytes;
        state
            .estimated_total_bytes
            .store(final_total_bytes, Ordering::Relaxed);
        if let Some(first_file) = task.files.first_mut() {
            first_file.size_bytes = final_total_bytes;
            first_file.downloaded_bytes = final_downloaded_bytes;
        }
        let _ = self.storage.update_existing_task(&task)?;
        crate::bump_state_version();
        info!(
            "Download task {} completed ({} bytes, tier={}, zero_reread={}, post_status={:?})",
            task.id,
            task.downloaded_bytes,
            task.integrity.active_protocol_name,
            zero_reread_ok || report_zero_reread,
            report_status
        );
        Ok(())
    }

    fn open_output_file_with_fallback(
        &self,
        state: &TaskState,
        preferred_path: &str,
        total_bytes: u64,
    ) -> Result<NativeFileHandle, EngineError> {
        match NativeFileHandle::open_and_preallocate(preferred_path, total_bytes) {
            Ok(h) => Ok(h),
            Err(primary_err) => {
                warn!(
                    "Opening '{}' failed ({}); retrying in fallback download dir '{}'",
                    preferred_path,
                    primary_err,
                    self.fallback_download_dir.display()
                );
                let _ = std::fs::create_dir_all(&self.fallback_download_dir);
                let file_name = Path::new(preferred_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("download.bin");
                let fallback_path = join_download_path(
                    &self.fallback_download_dir.to_string_lossy(),
                    file_name,
                );
                let handle = NativeFileHandle::open_and_preallocate(&fallback_path, total_bytes)?;
                {
                    let mut task = state.task.write();
                    task.final_path = fallback_path.clone();
                    let _ = self.storage.update_existing_task(&task);
                }
                info!("Opened output file in fallback storage: '{fallback_path}'");
                Ok(handle)
            }
        }
    }

    async fn run_hls_task(
        self: Arc<Self>,
        state: Arc<TaskState>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<(), EngineError> {
        let initial_task = state.task.read().clone();
        let settings = self.settings.read().clone();

        // Reset live byte counters when starting an HLS download pass
        state.total_downloaded.store(0, Ordering::Release);

        let file_handle = Arc::new(self.open_output_file_with_fallback(
            &state,
            &initial_task.final_path,
            0,
        )?);

        let sink = Arc::new(SegmentHlsSink {
            state: Arc::clone(&state),
            storage: Arc::clone(&self.storage),
        });

        let (checkpoint_stop_tx, mut checkpoint_stop_rx) = watch::channel(false);
        let cp_engine = Arc::clone(&self);
        let cp_state = Arc::clone(&state);
        let cp_handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(TELEMETRY_TICK_MS));
            ticker.tick().await;
            let mut last_tick = Instant::now();
            let mut tick_count: u32 = 0;
            loop {
                tokio::select! {
                    _ = checkpoint_stop_rx.changed() => break,
                    _ = ticker.tick() => {
                        let now = Instant::now();
                        let elapsed_ms = now.duration_since(last_tick).as_millis() as u64;
                        last_tick = now;
                        tick_count = tick_count.wrapping_add(1);
                        let persist = (tick_count % SQLITE_CHECKPOINT_TICKS) == 0;
                        cp_engine.record_telemetry_tick(&cp_state, elapsed_ms, persist);
                    }
                }
            }
        });

        let hls_res = run_hls_download(
            Arc::clone(&self.network),
            settings,
            &initial_task.url,
            initial_task.custom_headers.clone(),
            Arc::clone(&file_handle),
            initial_task.max_connections,
            cancel_rx.clone(),
            sink,
        )
        .await;

        let _ = checkpoint_stop_tx.send(true);
        let _ = cp_handle.await;
        let _ = file_handle.fsync();
        self.record_telemetry_tick(&state, 1000, true);
        let _ = file_handle.close();

        if *cancel_rx.borrow() {
            return Ok(());
        }

        let summary = hls_res.map_err(|err| EngineError::InvalidState(err.to_string()))?;

        // Rename `.ts` -> `.mp4` automatically if stream was fMP4 (init segment + `.m4s`)
        let mut final_path = state.task.read().final_path.clone();
        let mut final_name = state.task.read().name.clone();
        if summary.is_fmp4 && final_path.to_ascii_lowercase().ends_with(".ts") {
            let mp4_path = format!("{}.mp4", &final_path[..final_path.len() - 3]);
            if std::fs::rename(&final_path, &mp4_path).is_ok() {
                final_path = mp4_path;
                if final_name.to_ascii_lowercase().ends_with(".ts") {
                    final_name = format!("{}.mp4", &final_name[..final_name.len() - 3]);
                }
            }
        }

        let mut task = state.task.write();
        task.final_path = final_path;
        task.name = final_name.clone();
        task.total_bytes = summary.total_bytes_written;
        task.downloaded_bytes = summary.total_bytes_written;
        state
            .estimated_total_bytes
            .store(summary.total_bytes_written, Ordering::Relaxed);
        state
            .total_downloaded
            .store(summary.total_bytes_written, Ordering::Release);
        task.duration_secs = state.current_duration_secs();
        task.speed_bps = 0;
        task.segments = state.slots.read().iter().map(|s| s.snapshot()).collect();
        task.status = DownloadStatus::Completed;
        task.completed_at_epoch = Some(now_epoch_secs());
        task.error_message = None;
        let final_total_bytes = task.total_bytes;
        let final_downloaded_bytes = task.downloaded_bytes;
        if let Some(first_file) = task.files.first_mut() {
            first_file.relative_path = final_name;
            first_file.size_bytes = final_total_bytes;
            first_file.downloaded_bytes = final_downloaded_bytes;
        }
        let _ = self.storage.update_existing_task(&task)?;
        crate::bump_state_version();
        info!(
            "HLS task {} completed ({} segments, {} bytes, path='{}')",
            task.id, summary.segments_downloaded, task.downloaded_bytes, task.final_path
        );
        Ok(())
    }

    fn build_effective_headers(
        &self,
        url: &str,
        settings: &AppSettings,
        custom_headers: &HashMap<String, String>,
        range_spec: Option<&str>,
    ) -> reqwest::header::HeaderMap {
        if is_googlevideo_url(url) {
            let sanitized = sanitize_youtube_stream_headers(url, custom_headers);
            let mut headers = reqwest::header::HeaderMap::new();
            for (k, v) in &sanitized {
                let key_lower = k.trim().to_ascii_lowercase();
                let val_trimmed = v.trim();
                if key_lower.is_empty() || val_trimmed.is_empty() {
                    continue;
                }
                if let (Ok(name), Ok(val)) = (
                    HeaderName::from_bytes(key_lower.as_bytes()),
                    HeaderValue::from_str(val_trimmed),
                ) {
                    headers.insert(name, val);
                }
            }
            if let Some(range) = range_spec {
                if let Ok(range_val) = HeaderValue::from_str(range) {
                    headers.insert(reqwest::header::RANGE, range_val);
                }
            }
            headers
        } else {
            self.network
                .build_request_headers(url, settings, custom_headers, range_spec)
        }
    }

    async fn send_initial_probe(
        &self,
        url: &str,
        settings: &AppSettings,
        custom_headers: &HashMap<String, String>,
        use_gvs_query_range: bool,
    ) -> Result<Response, EngineError> {
        let is_gvs = is_googlevideo_url(url);
        let client = self.network.client_for_url(url)?;
        let (target_url, range_header) = if is_gvs && use_gvs_query_range {
            (
                append_gvs_range_query(url, 0, GVS_PROBE_RANGE_END),
                None,
            )
        } else if is_gvs {
            (
                url.to_string(),
                Some(format!("bytes=0-{GVS_PROBE_RANGE_END}")),
            )
        } else {
            (url.to_string(), Some("bytes=0-".to_string()))
        };

        let headers = self.build_effective_headers(
            &target_url,
            settings,
            custom_headers,
            range_header.as_deref(),
        );
        let resp = client.get(&target_url).headers(headers).send().await?;
        Ok(resp)
    }

    async fn fetch_safe_sidecar_bytes(
        &self,
        sidecar_url: &str,
        settings: &AppSettings,
        max_bytes: usize,
    ) -> Option<Vec<u8>> {
        let client = self.network.client_for_url(sidecar_url).ok()?;
        let headers = self
            .network
            .build_request_headers(sidecar_url, settings, &HashMap::new(), None);
        let resp = tokio::time::timeout(
            Duration::from_secs(10),
            client.get(sidecar_url).headers(headers).send(),
        )
        .await
        .ok()?
        .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let bytes = resp.bytes().await.ok()?;
        if bytes.is_empty() || bytes.len() > max_bytes {
            return None;
        }
        Some(bytes.to_vec())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_worker(
        self: Arc<Self>,
        state: Arc<TaskState>,
        file: Arc<NativeFileHandle>,
        slot: Arc<WorkerSlot>,
        integrity: Arc<IntegrityEngine>,
        mut cancel_rx: watch::Receiver<bool>,
        mut initial_response: Option<Response>,
        supports_range: bool,
    ) -> Result<(), EngineError> {
        let mut net_rx = self.network.subscribe_network_changes();
        // Allocated once per worker and reused across slices/retries for zero-allocation hot I/O.
        let mut write_buf: Vec<u8> = Vec::with_capacity(WRITE_COALESCE_BYTES);

        loop {
            if *cancel_rx.borrow() {
                slot.set_status(SegmentStatus::Idle);
                return Ok(());
            }

            let cur_pos = slot.cursor_byte.load(Ordering::Acquire);
            let cur_end = slot.end_byte.load(Ordering::Acquire);
            let is_open_ended = cur_end == u64::MAX;

            // Check whether current slice is already finished
            if !is_open_ended && cur_pos > cur_end {
                // 1. Prioritize pinpoint repair orders (16 KiB / 180 KiB / mirror-rotated piece / flaky block)
                let repair_order = state.repair_queue.lock().pop_front();
                if let Some(order) = repair_order {
                    info!(
                        "Worker {} executing pinpoint repair [{}..{}] ({})",
                        slot.connection_index, order.start_byte, order.end_byte, order.reason
                    );
                    slot.start_byte.store(order.start_byte, Ordering::Release);
                    slot.end_byte.store(order.end_byte, Ordering::Release);
                    slot.cursor_byte.store(order.start_byte, Ordering::Release);
                    slot.downloaded_bytes.store(0, Ordering::Release);
                    slot.reset_crc32c_tracking(true);
                    *slot.override_url.write() = if self.settings_snapshot().cross_mirror_failover_repair {
                        order.override_mirror_url
                    } else {
                        None
                    };
                    slot.set_status(SegmentStatus::Retrying);
                    continue;
                }

                // 2. Work-stealing dynamic splitting: split largest remaining donor range in half
                if supports_range && self.try_steal_work(&state, &slot) {
                    *slot.override_url.write() = None;
                    continue;
                }

                slot.speed_bps.store(0, Ordering::Release);
                slot.set_status(SegmentStatus::Completed);
                return Ok(());
            }

            // Stream current slice with automatic exponential-backoff retry + If-Range ETag guard
            let mut attempt: u32 = 0;
            loop {
                if *cancel_rx.borrow() {
                    slot.set_status(SegmentStatus::Idle);
                    return Ok(());
                }

                let active_url = slot
                    .override_url
                    .read()
                    .clone()
                    .unwrap_or_else(|| integrity.current_download_url());

                let is_gvs = is_googlevideo_url(&active_url);
                let mut expected_req_end = slot.end_byte.load(Ordering::Acquire);

                let response_res: Result<Response, EngineError> =
                    if let Some(resp) = initial_response.take() {
                        Ok(resp)
                    } else {
                        let req_start = slot.cursor_byte.load(Ordering::Acquire);
                        let req_end = slot.end_byte.load(Ordering::Acquire);
                        if req_end != u64::MAX && req_start > req_end {
                            break;
                        }
                        if slot.status() != SegmentStatus::Stolen {
                            slot.set_status(SegmentStatus::Connecting);
                        }

                        // Cap YouTube GVS requests to 4 MiB slices to avoid server throttling & 403s
                        let req_chunk_end = if is_gvs && supports_range && req_end != u64::MAX {
                            req_end.min(
                                req_start
                                    .saturating_add(GVS_MAX_CHUNK_BYTES)
                                    .saturating_sub(1),
                            )
                        } else {
                            req_end
                        };
                        expected_req_end = req_chunk_end;

                        let custom_headers = state.task.read().custom_headers.clone();
                        let settings = self.settings.read().clone();
                        let client = self.network.client_for_url(&active_url)?;

                        let use_query_range = is_gvs
                            && supports_range
                            && req_chunk_end != u64::MAX
                            && state.use_gvs_query_range.load(Ordering::Acquire);

                        let (request_url, range_header) = if use_query_range {
                            (
                                append_gvs_range_query(&active_url, req_start, req_chunk_end),
                                None,
                            )
                        } else if supports_range && req_chunk_end != u64::MAX {
                            (
                                active_url.clone(),
                                Some(format!("bytes={req_start}-{req_chunk_end}")),
                            )
                        } else if supports_range && req_start > 0 {
                            (active_url.clone(), Some(format!("bytes={req_start}-")))
                        } else {
                            (active_url.clone(), None)
                        };

                        let mut headers = self.build_effective_headers(
                            &request_url,
                            &settings,
                            &custom_headers,
                            range_header.as_deref(),
                        );

                        // Tier 4 / Tier 3 ETag Guard: attach `If-Range: <ETag>` on non-GVS Range requests
                        let sent_if_range = if !is_gvs && range_header.is_some() {
                            if let Some(etag) = integrity.if_range_etag() {
                                if let Ok(val) = HeaderValue::from_str(&etag) {
                                    headers.insert(HeaderName::from_static("if-range"), val);
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        } else {
                            false
                        };

                        match client.get(&request_url).headers(headers).send().await {
                            Ok(resp) => {
                                let code = resp.status();
                                // Detect remote file mutation: If-Range sent for offset > 0 but server replied 200 OK
                                if sent_if_range && req_start > 0 && code == StatusCode::OK {
                                    integrity.mark_version_change_detected();
                                    return Err(EngineError::InvalidState(
                                        "Remote file changed on server (If-Range ETag mismatch: 200 OK instead of 206 Partial Content)".into(),
                                    ));
                                }
                                if code.is_success() {
                                    Ok(resp)
                                } else if is_gvs
                                    && supports_range
                                    && !use_query_range
                                    && matches!(code.as_u16(), 400 | 403 | 416)
                                {
                                    // Switch GVS worker to `&range=start-end` query parameter fallback
                                    state.use_gvs_query_range.store(true, Ordering::Release);
                                    Err(EngineError::InvalidState(format!(
                                        "GVS HTTP {} on Range header; switching to &range= query param",
                                        code.as_u16()
                                    )))
                                } else if code.is_server_error()
                                    || code == StatusCode::TOO_MANY_REQUESTS
                                    || code == StatusCode::REQUEST_TIMEOUT
                                {
                                    Err(EngineError::InvalidState(format!(
                                        "Transient HTTP {}",
                                        code.as_u16()
                                    )))
                                } else {
                                    return Err(EngineError::InvalidState(format!(
                                        "Fatal HTTP {} on segment {}",
                                        code.as_u16(),
                                        slot.connection_index
                                    )));
                                }
                            }
                            Err(err) => Err(EngineError::Http(err)),
                        }
                    };

                match response_res {
                    Ok(resp) => {
                        slot.set_status(SegmentStatus::Active);
                        *slot.last_error.write() = None;

                        let stream_res = self
                            .pump_response_stream(
                                &state,
                                &file,
                                &slot,
                                &integrity,
                                &active_url,
                                resp,
                                expected_req_end,
                                &mut write_buf,
                                &mut cancel_rx,
                            )
                            .await;

                        match stream_res {
                            Ok(()) => break,
                            Err(err) => {
                                if *cancel_rx.borrow() {
                                    slot.set_status(SegmentStatus::Idle);
                                    return Ok(());
                                }
                                let flaky_start = slot.cursor_byte.load(Ordering::Acquire);
                                let flaky_end = slot.end_byte.load(Ordering::Acquire);
                                if flaky_end != u64::MAX && flaky_start <= flaky_end {
                                    integrity.record_flaky_range(flaky_start, flaky_end);
                                }
                                attempt += 1;
                                slot.retry_count.fetch_add(1, Ordering::AcqRel);
                                slot.risk_profile.record_retry();
                                slot.risk_profile.record_socket_reset();
                                slot.crc32c_valid.store(false, Ordering::Release);
                                *slot.last_error.write() = Some(err.to_string());
                                slot.set_status(SegmentStatus::Retrying);

                                // Rotate healthy mirror on repeated transient failure in Tier 3
                                if attempt >= 2 {
                                    if let Some(next_mirror) =
                                        integrity.rotate_mirror(Some(&active_url))
                                    {
                                        *slot.override_url.write() = Some(next_mirror);
                                    }
                                }

                                if attempt > MAX_SEGMENT_RETRIES {
                                    return Err(err);
                                }
                                let backoff_ms = (250u64 << attempt.min(6)).min(15_000);
                                tokio::select! {
                                    _ = cancel_rx.changed() => {
                                        slot.set_status(SegmentStatus::Idle);
                                        return Ok(());
                                    }
                                    _ = net_rx.changed() => {
                                        slot.risk_profile.record_quic_migration();
                                    }
                                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                                }
                            }
                        }
                    }
                    Err(err) => {
                        if integrity.is_version_change_detected() {
                            return Err(err);
                        }
                        let flaky_start = slot.cursor_byte.load(Ordering::Acquire);
                        let flaky_end = slot.end_byte.load(Ordering::Acquire);
                        if flaky_end != u64::MAX && flaky_start <= flaky_end {
                            integrity.record_flaky_range(flaky_start, flaky_end);
                        }
                        attempt += 1;
                        slot.retry_count.fetch_add(1, Ordering::AcqRel);
                        slot.risk_profile.record_retry();
                        match &err {
                            EngineError::Http(http_err) if http_err.is_timeout() => {
                                slot.risk_profile.record_stalled_read();
                            }
                            _ => {
                                slot.risk_profile.record_socket_reset();
                            }
                        }
                        slot.crc32c_valid.store(false, Ordering::Release);
                        *slot.last_error.write() = Some(err.to_string());
                        slot.set_status(SegmentStatus::Retrying);

                        if attempt >= 2 {
                            if let Some(next_mirror) = integrity.rotate_mirror(Some(&active_url)) {
                                *slot.override_url.write() = Some(next_mirror);
                            }
                        }

                        if attempt > MAX_SEGMENT_RETRIES {
                            return Err(err);
                        }
                        let backoff_ms = (250u64 << attempt.min(6)).min(15_000);
                        tokio::select! {
                            _ = cancel_rx.changed() => {
                                slot.set_status(SegmentStatus::Idle);
                                return Ok(());
                            }
                            _ = net_rx.changed() => {
                                slot.risk_profile.record_quic_migration();
                            }
                            _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                        }
                    }
                }
            }

            if is_open_ended {
                slot.speed_bps.store(0, Ordering::Release);
                slot.set_status(SegmentStatus::Completed);
                return Ok(());
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn pump_response_stream(
        &self,
        state: &TaskState,
        file: &NativeFileHandle,
        slot: &WorkerSlot,
        integrity: &IntegrityEngine,
        active_url: &str,
        response: Response,
        expected_req_end: u64,
        write_buf: &mut Vec<u8>,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), EngineError> {
        let mut stream = response.bytes_stream();
        let mut writer = CoalescedSegmentWriter::new(
            state,
            file,
            slot,
            integrity,
            active_url,
            write_buf,
        );

        loop {
            let next_item = tokio::select! {
                _ = cancel_rx.changed() => {
                    let end = slot.end_byte.load(Ordering::Acquire).min(expected_req_end);
                    writer.truncate_to_end(end);
                    let _ = writer.flush();
                    writer.commit_span();
                    return Ok(());
                }
                timed = tokio::time::timeout(Duration::from_secs(45), stream.next()) => {
                    match timed {
                        Ok(item) => item,
                        Err(_) => {
                            let end = slot.end_byte.load(Ordering::Acquire).min(expected_req_end);
                            writer.truncate_to_end(end);
                            let _ = writer.flush();
                            writer.commit_span();
                            slot.risk_profile.record_stalled_read();
                            return Err(EngineError::InvalidState(format!(
                                "Stalled read timeout on segment {}",
                                slot.connection_index
                            )));
                        }
                    }
                }
            };

            let Some(chunk_res) = next_item else {
                let end = slot.end_byte.load(Ordering::Acquire).min(expected_req_end);
                writer.truncate_to_end(end);
                if let Err(err) = writer.flush() {
                    writer.commit_span();
                    return Err(err);
                }
                writer.commit_span();
                let cur = slot.cursor_byte.load(Ordering::Acquire);
                if end != u64::MAX && cur <= end {
                    return Err(EngineError::InvalidState(format!(
                        "Stream ended early at offset {cur} (expected through {end})"
                    )));
                }
                return Ok(());
            };

            let chunk = match chunk_res {
                Ok(c) => c,
                Err(e) => {
                    let end = slot.end_byte.load(Ordering::Acquire).min(expected_req_end);
                    writer.truncate_to_end(end);
                    let _ = writer.flush();
                    writer.commit_span();
                    return Err(EngineError::Http(e));
                }
            };
            if chunk.is_empty() {
                continue;
            }

            let end = slot.end_byte.load(Ordering::Acquire).min(expected_req_end);
            let logical_cur = writer.logical_cursor();

            let write_slice: &[u8] = if end == u64::MAX {
                &chunk
            } else {
                if logical_cur > end {
                    writer.truncate_to_end(end);
                    if let Err(err) = writer.flush() {
                        writer.commit_span();
                        return Err(err);
                    }
                    writer.commit_span();
                    return Ok(());
                }
                let max_needed = (end - logical_cur + 1).min(chunk.len() as u64) as usize;
                &chunk[..max_needed]
            };

            if !write_slice.is_empty() {
                if let Err(err) = writer.push(write_slice) {
                    writer.commit_span();
                    return Err(err);
                }
            }

            if end != u64::MAX && writer.logical_cursor() > end {
                writer.truncate_to_end(end);
                if let Err(err) = writer.flush() {
                    writer.commit_span();
                    return Err(err);
                }
                writer.commit_span();
                return Ok(());
            }
        }
    }

    /// Work-stealing dynamic splitter: finds the active worker with the largest remaining byte
    /// range (> 512 KB), atomically splits its tail in half, and assigns the upper half to `thief`.
    fn try_steal_work(&self, state: &TaskState, thief: &WorkerSlot) -> bool {
        let slots = state.slots.read();

        let mut best_donor: Option<(Arc<WorkerSlot>, u64)> = None;
        for candidate in slots.iter() {
            if candidate.connection_index == thief.connection_index {
                continue;
            }
            let st = candidate.status();
            if st != SegmentStatus::Active && st != SegmentStatus::Connecting {
                continue;
            }
            let cur = candidate.cursor_byte.load(Ordering::Acquire);
            let end = candidate.end_byte.load(Ordering::Acquire);
            if end == u64::MAX || end <= cur {
                continue;
            }
            let remaining = end - cur + 1;
            if remaining > MIN_WORK_STEAL_BYTES {
                let is_better = best_donor
                    .as_ref()
                    .map(|(_, best_rem)| remaining > *best_rem)
                    .unwrap_or(true);
                if is_better {
                    best_donor = Some((Arc::clone(candidate), remaining));
                }
            }
        }

        let Some((donor, _)) = best_donor else {
            return false;
        };

        // Atomic CAS shrink on donor.end_byte guarantees zero overlapping writes
        loop {
            let cur = donor.cursor_byte.load(Ordering::Acquire);
            let old_end = donor.end_byte.load(Ordering::Acquire);
            if old_end == u64::MAX || old_end <= cur {
                return false;
            }
            let remaining = old_end - cur + 1;
            if remaining <= MIN_WORK_STEAL_BYTES {
                return false;
            }

            let mid = cur + (remaining / 2);
            if mid >= old_end {
                return false;
            }

            if donor
                .end_byte
                .compare_exchange(old_end, mid, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let stolen_start = mid + 1;
                thief.start_byte.store(stolen_start, Ordering::Release);
                thief.end_byte.store(old_end, Ordering::Release);
                thief.cursor_byte.store(stolen_start, Ordering::Release);
                thief.downloaded_bytes.store(0, Ordering::Release);
                thief.reset_crc32c_tracking(true);
                thief.set_status(SegmentStatus::Stolen);
                info!(
                    "Worker {} stole range [{stolen_start}..{old_end}] from worker {} (new donor end={mid})",
                    thief.connection_index, donor.connection_index
                );
                return true;
            }
        }
    }

    fn record_telemetry_tick(&self, state: &TaskState, elapsed_ms: u64, persist_to_sqlite: bool) {
        let clamped_ms = elapsed_ms.max(1);
        let slots = state.slots.read();
        let mut total_speed = 0u64;
        let mut any_delta = false;
        let mut snapshots = if persist_to_sqlite {
            Vec::with_capacity(slots.len())
        } else {
            Vec::new()
        };

        for slot in slots.iter() {
            let now_written = slot.cumulative_written_bytes.load(Ordering::Relaxed);
            let prev = slot.last_sample_bytes.swap(now_written, Ordering::Relaxed);
            let delta = now_written.saturating_sub(prev);
            if delta > 0 {
                any_delta = true;
            }
            let seg_bps = delta.saturating_mul(1000) / clamped_ms;
            slot.speed_bps.store(seg_bps, Ordering::Relaxed);
            total_speed = total_speed.saturating_add(seg_bps);
            if persist_to_sqlite {
                snapshots.push(slot.snapshot());
            }
        }
        drop(slots);

        let prev_agg = state
            .aggregate_speed_bps
            .swap(total_speed, Ordering::Relaxed);
        if any_delta || total_speed != prev_agg {
            crate::bump_state_version();
        }

        if persist_to_sqlite {
            let downloaded = state.total_downloaded.load(Ordering::Relaxed);
            let duration = state.current_duration_secs();
            let task_id = state.task.read().id.clone();

            match self.storage.save_segments_checkpoint(
                &task_id,
                downloaded,
                total_speed,
                duration,
                &snapshots,
            ) {
                Ok(true) => {}
                Ok(false) => {
                    // Parent task row was deleted by user: stop workers cleanly without FK noise
                    if let Some(tx) = state.cancel_tx.lock().as_ref() {
                        let _ = tx.send(true);
                    }
                }
                Err(err) => {
                    warn!("SQLite segment checkpoint warning for {task_id}: {err}");
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn write_and_account_slice(
    state: &TaskState,
    file: &NativeFileHandle,
    slot: &WorkerSlot,
    integrity: &IntegrityEngine,
    active_url: &str,
    offset: u64,
    data: &[u8],
    span_len: &mut u64,
    span_crc32c: &mut u32,
) -> Result<(), EngineError> {
    if data.is_empty() {
        return Ok(());
    }
    file.pwrite_all(offset, data)?;

    // Hardware-accelerated CRC32C on the exact written bytes in RAM (zero disk re-read)
    *span_crc32c = crc32c_buffer_fast(data, *span_crc32c);
    let written_len = data.len() as u64;
    *span_len = span_len.saturating_add(written_len);

    // cursor_byte uses AcqRel for atomic work-stealing; telemetry counters use Relaxed atomics
    slot.cursor_byte.fetch_add(written_len, Ordering::AcqRel);
    slot.downloaded_bytes
        .fetch_add(written_len, Ordering::Relaxed);
    slot.cumulative_written_bytes
        .fetch_add(written_len, Ordering::Relaxed);
    state
        .total_downloaded
        .fetch_add(written_len, Ordering::Relaxed);
    crate::bump_state_version();

    // Out-of-order block verification & pinpoint repair dispatcher
    let repair_orders = integrity.on_bytes_written(file, offset, written_len, active_url);
    if !repair_orders.is_empty() {
        let mut q = state.repair_queue.lock();
        for order in repair_orders {
            q.push_back(order);
        }
    }
    Ok(())
}

struct CoalescedSegmentWriter<'a> {
    state: &'a TaskState,
    file: &'a NativeFileHandle,
    slot: &'a WorkerSlot,
    integrity: &'a IntegrityEngine,
    active_url: &'a str,
    buf: &'a mut Vec<u8>,
    buf_start_offset: u64,
    span_start: u64,
    span_len: u64,
    span_crc32c: u32,
}

impl<'a> CoalescedSegmentWriter<'a> {
    fn new(
        state: &'a TaskState,
        file: &'a NativeFileHandle,
        slot: &'a WorkerSlot,
        integrity: &'a IntegrityEngine,
        active_url: &'a str,
        buf: &'a mut Vec<u8>,
    ) -> Self {
        buf.clear();
        let start = slot.cursor_byte.load(Ordering::Acquire);
        Self {
            state,
            file,
            slot,
            integrity,
            active_url,
            buf,
            buf_start_offset: start,
            span_start: start,
            span_len: 0,
            span_crc32c: 0,
        }
    }

    #[inline]
    fn logical_cursor(&self) -> u64 {
        self.buf_start_offset.saturating_add(self.buf.len() as u64)
    }

    fn truncate_to_end(&mut self, end_inclusive: u64) {
        if end_inclusive == u64::MAX {
            return;
        }
        if self.buf_start_offset > end_inclusive {
            self.buf.clear();
            return;
        }
        let max_allowed = end_inclusive - self.buf_start_offset + 1;
        if (self.buf.len() as u64) > max_allowed {
            self.buf.truncate(max_allowed as usize);
        }
    }

    fn flush(&mut self) -> Result<(), EngineError> {
        self.truncate_to_end(self.slot.end_byte.load(Ordering::Acquire));
        if self.buf.is_empty() {
            return Ok(());
        }
        let offset = self.buf_start_offset;
        let res = write_and_account_slice(
            self.state,
            self.file,
            self.slot,
            self.integrity,
            self.active_url,
            offset,
            self.buf,
            &mut self.span_len,
            &mut self.span_crc32c,
        );
        if res.is_ok() {
            self.buf_start_offset = offset.saturating_add(self.buf.len() as u64);
            self.buf.clear();
        }
        res
    }

    fn push(&mut self, mut data: &[u8]) -> Result<(), EngineError> {
        while !data.is_empty() {
            if self.buf.is_empty() && data.len() >= WRITE_COALESCE_BYTES {
                let offset = self.buf_start_offset;
                write_and_account_slice(
                    self.state,
                    self.file,
                    self.slot,
                    self.integrity,
                    self.active_url,
                    offset,
                    data,
                    &mut self.span_len,
                    &mut self.span_crc32c,
                )?;
                self.buf_start_offset = offset.saturating_add(data.len() as u64);
                return Ok(());
            }
            let space = WRITE_COALESCE_BYTES.saturating_sub(self.buf.len());
            let take = data.len().min(space);
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() >= WRITE_COALESCE_BYTES {
                self.flush()?;
            }
        }
        Ok(())
    }

    fn commit_span(&self) {
        if self.span_len > 0 {
            self.integrity
                .record_segment_crc32c(self.span_start, self.span_len, self.span_crc32c);
            if self.span_start == self.slot.start_byte.load(Ordering::Acquire)
                && self.slot.crc32c_valid.load(Ordering::Acquire)
            {
                self.slot
                    .in_flight_crc32c
                    .store(self.span_crc32c, Ordering::Release);
                self.slot
                    .crc32c_bytes
                    .store(self.span_len, Ordering::Release);
            }
        }
    }
}

struct ProbeMetadata {
    total_bytes: u64,
    supports_range: bool,
    suggested_filename: Option<String>,
}

fn inspect_probe_response(resp: &Response) -> ProbeMetadata {
    let status = resp.status();
    let headers = resp.headers();

    let mut total_bytes = 0u64;
    let mut supports_range = false;

    if status == StatusCode::PARTIAL_CONTENT {
        supports_range = true;
        if let Some(cr) = headers
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range_total)
        {
            total_bytes = cr;
        }
    }

    if total_bytes == 0 {
        if let Some(cl) = headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            total_bytes = cl;
        }
    }

    if !supports_range {
        if let Some(ar) = headers.get(ACCEPT_RANGES).and_then(|v| v.to_str().ok()) {
            if ar.trim().eq_ignore_ascii_case("bytes") && total_bytes > 0 {
                supports_range = true;
            }
        }
    }

    let suggested_filename = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_disposition_filename);

    ProbeMetadata {
        total_bytes,
        supports_range,
        suggested_filename,
    }
}

fn parse_content_range_total(header_value: &str) -> Option<u64> {
    let slash_idx = header_value.rfind('/')?;
    let total_part = header_value[slash_idx + 1..].trim();
    if total_part == "*" {
        return None;
    }
    total_part.parse::<u64>().ok()
}

fn parse_content_disposition_filename(header_value: &str) -> Option<String> {
    for part in header_value.split(';') {
        let trimmed = part.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("filename*=") {
            let offset = trimmed.len() - rest.len();
            let raw = trimmed[offset..].trim().trim_matches('"');
            let value = raw.split("''").nth(1).unwrap_or(raw);
            let clean = sanitize_filename(value);
            if !clean.is_empty() {
                return Some(clean);
            }
        } else if let Some(rest) = lower.strip_prefix("filename=") {
            let offset = trimmed.len() - rest.len();
            let raw = trimmed[offset..].trim().trim_matches('"');
            let clean = sanitize_filename(raw);
            if !clean.is_empty() {
                return Some(clean);
            }
        }
    }
    None
}

fn derive_filename_from_url(url: &Url) -> String {
    if let Some(segments) = url.path_segments() {
        if let Some(last) = segments.filter(|s| !s.is_empty()).next_back() {
            let clean = sanitize_filename(last);
            if !clean.is_empty() {
                return clean;
            }
        }
    }
    format!("download_{}.bin", now_epoch_secs())
}

fn sanitize_filename(raw: &str) -> String {
    sanitize_download_filename(raw, DEFAULT_MAX_FILENAME_STEM_CHARS)
}

fn parse_gvs_clen(url_str: &str) -> Option<u64> {
    let parsed = Url::parse(url_str).ok()?;
    for (k, v) in parsed.query_pairs() {
        if k == "clen" {
            if let Ok(len) = v.parse::<u64>() {
                if len > 0 {
                    return Some(len);
                }
            }
        }
    }
    None
}

fn append_gvs_range_query(url_str: &str, start: u64, end_inclusive: u64) -> String {
    let Ok(mut parsed) = Url::parse(url_str) else {
        let sep = if url_str.contains('?') { '&' } else { '?' };
        return format!("{url_str}{sep}range={start}-{end_inclusive}");
    };
    let existing: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| k != "range")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut qp = parsed.query_pairs_mut();
        qp.clear();
        for (k, v) in existing {
            qp.append_pair(&k, &v);
        }
        qp.append_pair("range", &format!("{start}-{end_inclusive}"));
    }
    parsed.to_string()
}

fn join_download_path(dir: &str, filename: &str) -> String {
    let trimmed_dir = dir.trim_end_matches('/');
    format!("{trimmed_dir}/{filename}")
}

fn build_initial_slots(
    total_bytes: u64,
    supports_range: bool,
    connections: u8,
) -> Vec<Arc<WorkerSlot>> {
    if !supports_range || total_bytes == 0 || connections <= 1 {
        let end = if total_bytes > 0 {
            total_bytes - 1
        } else {
            u64::MAX
        };
        return vec![Arc::new(WorkerSlot::new(0, 0, end))];
    }

    let count = u64::from(connections.clamp(MIN_CONNECTIONS, MAX_CONNECTIONS));
    let chunk = total_bytes / count;
    let mut slots = Vec::with_capacity(count as usize);

    for idx in 0..count {
        let start = idx * chunk;
        let end = if idx == count - 1 {
            total_bytes - 1
        } else {
            (idx + 1) * chunk - 1
        };
        slots.push(Arc::new(WorkerSlot::new(idx as u8, start, end)));
    }
    slots
}

fn normalize_hls_filename(raw: &str) -> String {
    let clean = sanitize_filename(raw);
    let lower = clean.to_ascii_lowercase();
    if lower.ends_with(".m3u8") {
        let stem = &clean[..clean.len() - 5];
        return format!("{}.ts", if stem.is_empty() { "hls_video" } else { stem });
    }
    if lower.ends_with(".m3u") {
        let stem = &clean[..clean.len() - 4];
        return format!("{}.ts", if stem.is_empty() { "hls_video" } else { stem });
    }
    if lower.ends_with(".ts") || lower.ends_with(".mp4") || lower.ends_with(".mkv") {
        return clean;
    }
    if clean.is_empty() {
        format!("hls_{}.ts", now_epoch_secs())
    } else {
        format!("{clean}.ts")
    }
}

struct SegmentHlsSink {
    state: Arc<TaskState>,
    storage: Arc<StorageDb>,
}

impl HlsProgressSink for SegmentHlsSink {
    fn on_playlist_ready(&self, total_segments: usize, estimated_bytes: u64, worker_count: u8) {
        let count = worker_count.clamp(1, MAX_CONNECTIONS);
        let segs_per_slot =
            ((total_segments as u64).max(1) + u64::from(count) - 1) / u64::from(count);
        let mut built = Vec::with_capacity(count as usize);
        for idx in 0..count {
            let start = u64::from(idx) * segs_per_slot;
            let end = start.saturating_add(segs_per_slot).saturating_sub(1);
            built.push(Arc::new(WorkerSlot::new(idx, start, end)));
        }
        *self.state.slots.write() = built.clone();

        let mut task = self.state.task.write();
        task.max_connections = count;
        task.supports_range = false;
        if estimated_bytes > 0 {
            task.total_bytes = estimated_bytes;
            self.state
                .estimated_total_bytes
                .store(estimated_bytes, Ordering::Relaxed);
            if let Some(first_file) = task.files.first_mut() {
                first_file.size_bytes = estimated_bytes;
            }
        }
        task.segments = built.iter().map(|s| s.snapshot()).collect();
        let _ = self.storage.update_existing_task(&task);
        crate::bump_state_version();
    }

    fn on_worker_status(&self, worker_idx: u8, status: SegmentStatus, last_error: Option<String>) {
        let slots = self.state.slots.read();
        if let Some(slot) = slots.get(worker_idx as usize) {
            slot.set_status(status);
            if status == SegmentStatus::Completed || status == SegmentStatus::Idle {
                slot.speed_bps.store(0, Ordering::Relaxed);
            }
            if last_error.is_some() {
                *slot.last_error.write() = last_error;
            } else if status == SegmentStatus::Active {
                *slot.last_error.write() = None;
            }
        }
    }

    fn on_worker_bytes(&self, worker_idx: u8, delta_bytes: u64) {
        if delta_bytes == 0 {
            return;
        }
        // Strictly lock-free Relaxed atomic updates on the hot HLS packet path (zero task.write() lock)
        let slots = self.state.slots.read();
        if let Some(slot) = slots.get(worker_idx as usize) {
            slot.cumulative_written_bytes
                .fetch_add(delta_bytes, Ordering::Relaxed);
        }
        drop(slots);
        let new_total = self
            .state
            .total_downloaded
            .fetch_add(delta_bytes, Ordering::Relaxed)
            .saturating_add(delta_bytes);
        let current_est = self.state.estimated_total_bytes.load(Ordering::Relaxed);
        if current_est > 0 && new_total > current_est {
            self.state
                .estimated_total_bytes
                .fetch_max(new_total, Ordering::Relaxed);
        }
    }

    fn on_worker_bytes_rollback(&self, worker_idx: u8, rollback_bytes: u64) {
        if rollback_bytes == 0 {
            return;
        }
        let slots = self.state.slots.read();
        if let Some(slot) = slots.get(worker_idx as usize) {
            let mut new_val = 0u64;
            let _ = slot.cumulative_written_bytes.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |cur| {
                    new_val = cur.saturating_sub(rollback_bytes);
                    Some(new_val)
                },
            );
            slot.last_sample_bytes
                .fetch_min(new_val, Ordering::Relaxed);
        }
        drop(slots);
        let _ = self.state.total_downloaded.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |cur| Some(cur.saturating_sub(rollback_bytes)),
        );
    }

    fn on_worker_retry(&self, worker_idx: u8, err: &str) {
        let slots = self.state.slots.read();
        if let Some(slot) = slots.get(worker_idx as usize) {
            slot.retry_count.fetch_add(1, Ordering::Relaxed);
            slot.set_status(SegmentStatus::Retrying);
            *slot.last_error.write() = Some(err.to_string());
        }
    }

    fn on_segment_fetched(&self, worker_idx: u8, fetched_segments: usize, total_segments: usize) {
        // Advance live progress immediately as out-of-order segments complete (zero UI stall behind #7)
        let slots = self.state.slots.read();
        if let Some(slot) = slots.get(worker_idx as usize) {
            let max_span = slot
                .end_byte
                .load(Ordering::Relaxed)
                .saturating_sub(slot.start_byte.load(Ordering::Relaxed))
                .saturating_add(1);
            let prev = slot.downloaded_bytes.load(Ordering::Relaxed);
            let next = prev.saturating_add(1).min(max_span);
            slot.downloaded_bytes.store(next, Ordering::Relaxed);
            slot.cursor_byte.store(
                slot.start_byte.load(Ordering::Relaxed).saturating_add(next),
                Ordering::Relaxed,
            );
        }
        drop(slots);

        let live_downloaded = self.state.total_downloaded.load(Ordering::Relaxed);
        if total_segments > 0 && fetched_segments > 0 && live_downloaded > 0 {
            let avg_seg_bytes = live_downloaded / (fetched_segments as u64);
            let projected_total = avg_seg_bytes
                .saturating_mul(total_segments as u64)
                .max(live_downloaded);
            self.state
                .estimated_total_bytes
                .store(projected_total, Ordering::Relaxed);
        }
        crate::bump_state_version();
    }

    fn on_segment_committed(
        &self,
        _worker_idx: u8,
        committed_segments: usize,
        total_segments: usize,
        total_written_bytes: u64,
    ) {
        if total_segments > 0 && committed_segments > 0 {
            let avg_seg_bytes = total_written_bytes / (committed_segments as u64);
            let projected_total = avg_seg_bytes
                .saturating_mul(total_segments as u64)
                .max(total_written_bytes);
            self.state
                .estimated_total_bytes
                .store(projected_total, Ordering::Relaxed);
            let mut task = self.state.task.write();
            task.total_bytes = projected_total;
            if let Some(first_file) = task.files.first_mut() {
                first_file.size_bytes = projected_total;
                first_file.downloaded_bytes = total_written_bytes;
            }
        }
        crate::bump_state_version();
    }
}

