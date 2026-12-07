use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use log::{info, warn};
use reqwest::header::{HeaderName, HeaderValue, CACHE_CONTROL};
use tokio::sync::Semaphore;

use crate::integrity_engine::{
    constant_time_hex_eq, HashAlgo, IntegrityEngine, ProbeIntegrityHeaders, RepairOrder,
};
use crate::models::{
    AppSettings, ChecksumAlgorithm, ComputedChecksums, PostChecksumReport, PostChecksumStatus,
};
use crate::network::NetworkManager;
use crate::storage::{
    crc32c_buffer_fast, crc32c_combine_fast, mmap_stream_hash_file, NativeFileHandle, StorageError,
};

/// 64 MB bounded sliding window for parallel Rayon BLAKE3 hashing (flat RAM < 64 MB, safe on 32-bit).
const BLAKE3_SLIDING_WINDOW_BYTES: usize = 64 * 1024 * 1024;
/// Maximum concurrent post-download background verification jobs so active downloads never lose throughput.
const MAX_CONCURRENT_POST_VERIFICATIONS: usize = 2;
/// Maximum parallel segment re-fetch workers during Stage 2 risk-scored repair.
const MAX_STAGE2_PARALLEL_REPAIRS: usize = 4;
/// Default Stage 3 delta-probe slice size when no explicit segment boundaries exist (2 MiB).
const DEFAULT_STAGE3_PROBE_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum Stage 3 delta-probe slices per pass to bound network overhead.
const MAX_STAGE3_PROBE_SLICES: usize = 256;

// ============================================================================
// Multi-Algorithm Enum & Auto-Detection Parser
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChecksumAlgo {
    Auto,
    Blake3,
    Crc32c,
    Sha256,
    Sha512,
    Sha1,
    Md5,
    Crc32,
}

impl ChecksumAlgo {
    pub fn as_str(self) -> &'static str {
        match self {
            ChecksumAlgo::Auto => "auto",
            ChecksumAlgo::Blake3 => "blake3",
            ChecksumAlgo::Crc32c => "crc32c",
            ChecksumAlgo::Sha256 => "sha256",
            ChecksumAlgo::Sha512 => "sha512",
            ChecksumAlgo::Sha1 => "sha1",
            ChecksumAlgo::Md5 => "md5",
            ChecksumAlgo::Crc32 => "crc32",
        }
    }

    pub fn from_label(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(ChecksumAlgo::Auto),
            "blake3" | "b3" => Some(ChecksumAlgo::Blake3),
            "crc32c" | "crc-32c" | "castagnoli" => Some(ChecksumAlgo::Crc32c),
            "sha256" | "sha-256" => Some(ChecksumAlgo::Sha256),
            "sha512" | "sha-512" => Some(ChecksumAlgo::Sha512),
            "sha1" | "sha-1" | "sha" => Some(ChecksumAlgo::Sha1),
            "md5" => Some(ChecksumAlgo::Md5),
            "crc32" | "crc-32" => Some(ChecksumAlgo::Crc32),
            _ => None,
        }
    }

    pub fn from_model(algo: ChecksumAlgorithm) -> Option<Self> {
        match algo {
            ChecksumAlgorithm::Auto => Some(ChecksumAlgo::Auto),
            ChecksumAlgorithm::Blake3 => Some(ChecksumAlgo::Blake3),
            ChecksumAlgorithm::Crc32c => Some(ChecksumAlgo::Crc32c),
            ChecksumAlgorithm::Sha256 => Some(ChecksumAlgo::Sha256),
            ChecksumAlgorithm::Sha512 => Some(ChecksumAlgo::Sha512),
            ChecksumAlgorithm::Sha1 => Some(ChecksumAlgo::Sha1),
            ChecksumAlgorithm::Md5 => Some(ChecksumAlgo::Md5),
            ChecksumAlgorithm::Crc32 => Some(ChecksumAlgo::Crc32),
            ChecksumAlgorithm::None => None,
        }
    }

    pub fn to_model(self) -> ChecksumAlgorithm {
        match self {
            ChecksumAlgo::Auto => ChecksumAlgorithm::Auto,
            ChecksumAlgo::Blake3 => ChecksumAlgorithm::Blake3,
            ChecksumAlgo::Crc32c => ChecksumAlgorithm::Crc32c,
            ChecksumAlgo::Sha256 => ChecksumAlgorithm::Sha256,
            ChecksumAlgo::Sha512 => ChecksumAlgorithm::Sha512,
            ChecksumAlgo::Sha1 => ChecksumAlgorithm::Sha1,
            ChecksumAlgo::Md5 => ChecksumAlgorithm::Md5,
            ChecksumAlgo::Crc32 => ChecksumAlgorithm::Crc32,
        }
    }

    pub fn from_hash_algo(algo: HashAlgo) -> Self {
        match algo {
            HashAlgo::Blake3 => ChecksumAlgo::Blake3,
            HashAlgo::Crc32c => ChecksumAlgo::Crc32c,
            HashAlgo::Sha256 => ChecksumAlgo::Sha256,
            HashAlgo::Sha512 => ChecksumAlgo::Sha512,
            HashAlgo::Sha1 => ChecksumAlgo::Sha1,
            HashAlgo::Md5 => ChecksumAlgo::Md5,
            HashAlgo::Crc32 => ChecksumAlgo::Crc32,
        }
    }

    pub fn priority_rank(self) -> u8 {
        match self {
            ChecksumAlgo::Blake3 => 7,
            ChecksumAlgo::Sha256 => 6,
            ChecksumAlgo::Sha512 => 5,
            ChecksumAlgo::Crc32c => 4,
            ChecksumAlgo::Sha1 => 3,
            ChecksumAlgo::Md5 => 2,
            ChecksumAlgo::Crc32 => 1,
            ChecksumAlgo::Auto => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedChecksumSpec {
    pub algo: ChecksumAlgo,
    pub expected_hex: String,
    pub source: String,
}

/// Auto-parses a user-supplied expected checksum string:
/// - Prefixed formats: `"sha256:..."`, `"blake3:..."`, `"crc32c=..."`, `"md5:..."`
/// - Raw hex length inference: `8 -> Crc32/Crc32c`, `32 -> Md5`, `40 -> Sha1`,
///   `64 -> Sha256/Blake3`, `128 -> Sha512`.
pub fn parse_expected_checksum_input(
    raw_input: &str,
    algo_hint: Option<ChecksumAlgo>,
) -> Option<ExpectedChecksumSpec> {
    let trimmed = raw_input.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (explicit_algo, value_part) = if let Some((prefix, rest)) = trimmed.split_once(':') {
        if let Some(parsed) = ChecksumAlgo::from_label(prefix) {
            (Some(parsed), rest.trim())
        } else {
            (None, trimmed)
        }
    } else if let Some((prefix, rest)) = trimmed.split_once('=') {
        if let Some(parsed) = ChecksumAlgo::from_label(prefix) {
            (Some(parsed), rest.trim())
        } else {
            (None, trimmed)
        }
    } else {
        (None, trimmed)
    };

    let clean_hex: String = value_part
        .trim_matches('"')
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();

    if clean_hex.is_empty() || !clean_hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }

    let chosen_hint = explicit_algo
        .filter(|a| *a != ChecksumAlgo::Auto)
        .or_else(|| algo_hint.filter(|a| *a != ChecksumAlgo::Auto));

    let inferred = match clean_hex.len() {
        8 => match chosen_hint {
            Some(ChecksumAlgo::Crc32c) => ChecksumAlgo::Crc32c,
            _ => ChecksumAlgo::Crc32,
        },
        32 => ChecksumAlgo::Md5,
        40 => ChecksumAlgo::Sha1,
        64 => match chosen_hint {
            Some(ChecksumAlgo::Blake3) => ChecksumAlgo::Blake3,
            _ => ChecksumAlgo::Sha256,
        },
        128 => ChecksumAlgo::Sha512,
        _ => return None,
    };

    Some(ExpectedChecksumSpec {
        algo: inferred,
        expected_hex: clean_hex,
        source: "user_supplied".to_string(),
    })
}

/// Extracts all candidate expected digests from HTTP headers captured during Segment 0
/// (`Repr-Digest`, `Content-Digest`, `x-goog-hash`, `x-amz-checksum-*`, `Content-MD5`, single-part `ETag`).
pub fn extract_expected_from_probe_headers(
    probe: &ProbeIntegrityHeaders,
) -> Vec<ExpectedChecksumSpec> {
    let mut out = Vec::new();

    for digest in &probe.digests {
        let algo = ChecksumAlgo::from_hash_algo(digest.algo);
        let expected_hex = hex::encode(&digest.digest_bytes);
        out.push(ExpectedChecksumSpec {
            algo,
            expected_hex,
            source: digest.raw_header_source.clone(),
        });
    }

    if let Some(crc) = probe.cloud_crc32c {
        let hex_crc = format!("{crc:08x}");
        if !out
            .iter()
            .any(|s| s.algo == ChecksumAlgo::Crc32c && s.expected_hex == hex_crc)
        {
            out.push(ExpectedChecksumSpec {
                algo: ChecksumAlgo::Crc32c,
                expected_hex: hex_crc,
                source: "cloud-crc32c".to_string(),
            });
        }
    }

    if let Some(md5_bytes) = probe.cloud_md5 {
        let hex_md5 = hex::encode(md5_bytes);
        if !out
            .iter()
            .any(|s| s.algo == ChecksumAlgo::Md5 && s.expected_hex == hex_md5)
        {
            out.push(ExpectedChecksumSpec {
                algo: ChecksumAlgo::Md5,
                expected_hex: hex_md5,
                source: "Content-MD5/x-goog-hash".to_string(),
            });
        }
    }

    // Single-part 32-hex strong ETag (strictly ignore weak `W/` or multipart `...-N` ETags)
    if let Some(ref raw_etag) = probe.etag {
        let etag_trimmed = raw_etag.trim();
        if !etag_trimmed.starts_with("W/") && !etag_trimmed.starts_with("w/") {
            let unquoted = etag_trimmed.trim_matches('"');
            if unquoted.len() == 32
                && !unquoted.contains('-')
                && unquoted.chars().all(|c| c.is_ascii_hexdigit())
            {
                let lower = unquoted.to_ascii_lowercase();
                if !out.iter().any(|s| s.algo == ChecksumAlgo::Md5) {
                    out.push(ExpectedChecksumSpec {
                        algo: ChecksumAlgo::Md5,
                        expected_hex: lower,
                        source: "ETag-MD5".to_string(),
                    });
                }
            }
        }
    }

    out.sort_by(|a, b| b.algo.priority_rank().cmp(&a.algo.priority_rank()));
    out
}

/// Resolves the highest-priority expected checksum from user input or Segment 0 HTTP headers.
pub fn resolve_expected_checksum(
    user_expected: Option<&str>,
    user_algo_hint: ChecksumAlgorithm,
    probe: Option<&ProbeIntegrityHeaders>,
    preferred_algo: ChecksumAlgo,
) -> Option<ExpectedChecksumSpec> {
    if let Some(raw) = user_expected {
        if let Some(spec) =
            parse_expected_checksum_input(raw, ChecksumAlgo::from_model(user_algo_hint))
        {
            return Some(spec);
        }
    }

    let candidates = probe
        .map(extract_expected_from_probe_headers)
        .unwrap_or_default();
    if candidates.is_empty() {
        return None;
    }

    if preferred_algo != ChecksumAlgo::Auto {
        if let Some(exact) = candidates.iter().find(|c| c.algo == preferred_algo) {
            return Some(exact.clone());
        }
    }

    // In Auto mode, prefer zero-re-read CRC32C when present alongside no stronger cryptographic
    // requirement, or pick strongest advertised cryptographic digest (BLAKE3 > SHA-256 > SHA-512 > CRC32C > SHA-1 > MD5).
    candidates.into_iter().next()
}

// ============================================================================
// Lock-Free Per-Segment Risk Profile (Zero Overhead During Normal Streaming)
// ============================================================================

#[derive(Debug, Default)]
pub struct SegmentRiskProfile {
    pub retries: AtomicU32,
    pub socket_resets: AtomicU32,
    pub quic_migrations: AtomicU32,
    pub url_refreshes: AtomicU32,
    pub stalled_reads: AtomicU32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentRiskSnapshot {
    pub connection_index: u8,
    pub start_byte: u64,
    pub end_byte: u64,
    pub retries: u32,
    pub socket_resets: u32,
    pub quic_migrations: u32,
    pub url_refreshes: u32,
    pub stalled_reads: u32,
    pub in_flight_crc32c: Option<u32>,
    pub crc32c_bytes: u64,
}

impl SegmentRiskProfile {
    pub fn record_retry(&self) {
        self.retries.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_socket_reset(&self) {
        self.socket_resets.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_quic_migration(&self) {
        self.quic_migrations.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_url_refresh(&self) {
        self.url_refreshes.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_stalled_read(&self) {
        self.stalled_reads.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(
        &self,
        connection_index: u8,
        start_byte: u64,
        end_byte: u64,
        in_flight_crc32c: Option<u32>,
        crc32c_bytes: u64,
    ) -> SegmentRiskSnapshot {
        SegmentRiskSnapshot {
            connection_index,
            start_byte,
            end_byte,
            retries: self.retries.load(Ordering::Relaxed),
            socket_resets: self.socket_resets.load(Ordering::Relaxed),
            quic_migrations: self.quic_migrations.load(Ordering::Relaxed),
            url_refreshes: self.url_refreshes.load(Ordering::Relaxed),
            stalled_reads: self.stalled_reads.load(Ordering::Relaxed),
            in_flight_crc32c,
            crc32c_bytes,
        }
    }
}

impl SegmentRiskSnapshot {
    /// Weighted risk score used by Stage 2 to prioritize re-downloading only flaky segments.
    pub fn risk_score(&self) -> u32 {
        self.retries
            .saturating_mul(2)
            .saturating_add(self.socket_resets.saturating_mul(4))
            .saturating_add(self.quic_migrations.saturating_mul(3))
            .saturating_add(self.url_refreshes.saturating_mul(3))
            .saturating_add(self.stalled_reads.saturating_mul(2))
    }

    pub fn byte_len(&self) -> u64 {
        if self.end_byte >= self.start_byte && self.end_byte != u64::MAX {
            self.end_byte - self.start_byte + 1
        } else {
            0
        }
    }
}

/// Combines consecutive segment in-flight CRC32Cs in O(log N) if they partition `[0, total_bytes)`.
pub fn combine_segment_crc32c_if_complete(
    segments: &[SegmentRiskSnapshot],
    total_bytes: u64,
) -> Option<u32> {
    if total_bytes == 0 || segments.is_empty() {
        return None;
    }
    let mut ordered: Vec<&SegmentRiskSnapshot> = segments
        .iter()
        .filter(|s| s.in_flight_crc32c.is_some() && s.crc32c_bytes > 0 && s.byte_len() == s.crc32c_bytes)
        .collect();
    if ordered.is_empty() {
        return None;
    }
    ordered.sort_by_key(|s| s.start_byte);

    let mut cursor = 0u64;
    let mut acc_crc = 0u32;
    let mut has_acc = false;

    for seg in ordered {
        if seg.start_byte != cursor {
            return None;
        }
        let seg_crc = seg.in_flight_crc32c?;
        if !has_acc {
            acc_crc = seg_crc;
            has_acc = true;
        } else {
            acc_crc = crc32c_combine_fast(acc_crc, seg_crc, seg.crc32c_bytes);
        }
        cursor = cursor.saturating_add(seg.crc32c_bytes);
    }

    if cursor == total_bytes && has_acc {
        Some(acc_crc)
    } else {
        None
    }
}

// ============================================================================
// Ultra-Fast Parallel / Zero-Copy File Hashing
// ============================================================================

/// Computes parallel multi-core `BLAKE3` (`update_rayon`) over bounded 64 MB sliding windows
/// so UFS flash bandwidth is saturated while keeping RAM usage strictly < 64 MB.
pub fn parallel_blake3_file(path: &Path) -> Result<String, StorageError> {
    let file = File::open(path)?;
    let total_len = file.metadata()?.len();
    if total_len == 0 {
        return Ok(blake3::Hasher::new().finalize().to_hex().to_string());
    }

    let window_cap = total_len.min(BLAKE3_SLIDING_WINDOW_BYTES as u64).max(1) as usize;
    let mut window_buf = vec![0u8; window_cap];
    let mut hasher = blake3::Hasher::new();
    let mut offset = 0u64;

    while offset < total_len {
        let remaining = total_len - offset;
        let want = remaining.min(window_buf.len() as u64) as usize;
        let mut filled = 0usize;
        while filled < want {
            let n = file.read_at(&mut window_buf[filled..want], offset + filled as u64)?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            break;
        }
        // Saturate multi-core NEON/Rayon BLAKE3 Merkle tree hashing on this bounded window
        hasher.update_rayon(&window_buf[..filled]);
        offset += filled as u64;
    }

    Ok(hasher.finalize().to_hex().to_string())
}

#[derive(Debug, Clone)]
pub struct FastHashOutcome {
    pub hex_digest: String,
    pub elapsed_ms: u64,
    pub throughput_mbps: f64,
    pub zero_reread: bool,
}

fn compute_throughput_mbps(total_bytes: u64, elapsed: Duration) -> f64 {
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 || total_bytes == 0 {
        return 0.0;
    }
    ((total_bytes as f64) / (1024.0 * 1024.0)) / secs
}

// ============================================================================
// Post-Download Verification Queue & 3-Stage Smart Auto-Repair Engine
// ============================================================================

pub struct PostChecksumContext {
    pub task_id: String,
    pub primary_url: String,
    pub final_path: PathBuf,
    pub total_bytes: u64,
    pub supports_range: bool,
    pub custom_headers: HashMap<String, String>,
    pub user_expected_checksum: Option<String>,
    pub user_expected_algo: ChecksumAlgorithm,
    pub probe_headers: Option<ProbeIntegrityHeaders>,
    pub integrity_engine: Option<Arc<IntegrityEngine>>,
    pub segment_risks: Vec<SegmentRiskSnapshot>,
    pub extra_mirrors: Vec<String>,
    pub existing_computed: ComputedChecksums,
}

pub struct PostChecksumOutcome {
    pub report: PostChecksumReport,
    pub computed_checksums: ComputedChecksums,
}

pub struct PostChecksumRepairEngine {
    network: Arc<NetworkManager>,
    verification_queue: Arc<Semaphore>,
}

impl PostChecksumRepairEngine {
    pub fn new(network: Arc<NetworkManager>) -> Arc<Self> {
        Arc::new(Self {
            network,
            verification_queue: Arc::new(Semaphore::new(MAX_CONCURRENT_POST_VERIFICATIONS)),
        })
    }

    /// Runs the ultra-fast verification path and (on mismatch) executes the 3-Stage Auto-Repair
    /// state machine with strict loop protection (`post_checksum_max_repair_attempts`).
    pub async fn verify_and_repair(
        &self,
        ctx: PostChecksumContext,
        settings: &AppSettings,
    ) -> PostChecksumOutcome {
        let mut computed_map = ctx.existing_computed.clone();

        if !settings.post_checksum_enabled {
            return PostChecksumOutcome {
                report: PostChecksumReport {
                    algorithm_used: "none".to_string(),
                    expected_hash: ctx.user_expected_checksum.clone(),
                    computed_hash: None,
                    verification_time_ms: 0,
                    throughput_mbps: 0.0,
                    status: PostChecksumStatus::Skipped,
                    repair_stage_used: None,
                    repaired_bytes: 0,
                    repair_attempts: 0,
                    detail_message: Some("Post-download checksum verification disabled".to_string()),
                    zero_reread: false,
                },
                computed_checksums: computed_map,
            };
        }

        // Acquire low-priority background verification permit so active downloads never stall
        let _permit = match self.verification_queue.acquire().await {
            Ok(p) => p,
            Err(_) => {
                return PostChecksumOutcome {
                    report: PostChecksumReport {
                        algorithm_used: "none".to_string(),
                        expected_hash: ctx.user_expected_checksum.clone(),
                        computed_hash: None,
                        verification_time_ms: 0,
                        throughput_mbps: 0.0,
                        status: PostChecksumStatus::Skipped,
                        repair_stage_used: None,
                        repaired_bytes: 0,
                        repair_attempts: 0,
                        detail_message: Some("Verification queue closed".to_string()),
                        zero_reread: false,
                    },
                    computed_checksums: computed_map,
                };
            }
        };

        let preferred_algo = ChecksumAlgo::from_model(settings.post_checksum_algo)
            .or_else(|| ChecksumAlgo::from_model(settings.auto_checksum_algo))
            .unwrap_or(ChecksumAlgo::Auto);

        let expected_spec = resolve_expected_checksum(
            ctx.user_expected_checksum.as_deref(),
            ctx.user_expected_algo,
            ctx.probe_headers.as_ref(),
            preferred_algo,
        );

        // Always record zero-re-read CRC32C when all segments tracked hardware CRC32C
        let zero_reread_crc32c = ctx
            .integrity_engine
            .as_ref()
            .and_then(|eng| eng.combined_crc32c_if_complete())
            .or_else(|| combine_segment_crc32c_if_complete(&ctx.segment_risks, ctx.total_bytes));
        if let Some(crc) = zero_reread_crc32c {
            computed_map.crc32c = Some(format!("{crc:08x}"));
        }

        // Case A: No expected hash supplied by user or server -> compute BLAKE3 fingerprint if enabled
        let Some(spec) = expected_spec else {
            if settings.post_checksum_always_compute_blake3 {
                match self
                    .fast_hash_file(&ctx.final_path, ctx.total_bytes, ChecksumAlgo::Blake3, None)
                    .await
                {
                    Ok(hash_out) => {
                        computed_map.blake3 = Some(hash_out.hex_digest.clone());
                        return PostChecksumOutcome {
                            report: PostChecksumReport {
                                algorithm_used: ChecksumAlgo::Blake3.as_str().to_string(),
                                expected_hash: None,
                                computed_hash: Some(hash_out.hex_digest),
                                verification_time_ms: hash_out.elapsed_ms,
                                throughput_mbps: hash_out.throughput_mbps,
                                status: PostChecksumStatus::Verified,
                                repair_stage_used: None,
                                repaired_bytes: 0,
                                repair_attempts: 0,
                                detail_message: Some(
                                    "Computed parallel BLAKE3 fingerprint (no expected hash provided)"
                                        .to_string(),
                                ),
                                zero_reread: false,
                            },
                            computed_checksums: computed_map,
                        };
                    }
                    Err(err) => {
                        return PostChecksumOutcome {
                            report: PostChecksumReport {
                                algorithm_used: ChecksumAlgo::Blake3.as_str().to_string(),
                                expected_hash: None,
                                computed_hash: None,
                                verification_time_ms: 0,
                                throughput_mbps: 0.0,
                                status: PostChecksumStatus::Skipped,
                                repair_stage_used: None,
                                repaired_bytes: 0,
                                repair_attempts: 0,
                                detail_message: Some(format!("BLAKE3 fingerprint error: {err}")),
                                zero_reread: false,
                            },
                            computed_checksums: computed_map,
                        };
                    }
                }
            }

            return PostChecksumOutcome {
                report: PostChecksumReport {
                    algorithm_used: preferred_algo.as_str().to_string(),
                    expected_hash: None,
                    computed_hash: computed_map.crc32c.clone(),
                    verification_time_ms: 0,
                    throughput_mbps: 0.0,
                    status: PostChecksumStatus::Skipped,
                    repair_stage_used: None,
                    repaired_bytes: 0,
                    repair_attempts: 0,
                    detail_message: Some("No expected checksum provided by user or server".to_string()),
                    zero_reread: zero_reread_crc32c.is_some(),
                },
                computed_checksums: computed_map,
            };
        };

        // Case B: Expected hash exists -> run ultra-fast initial verification
        let initial_hash = match self
            .fast_hash_file(
                &ctx.final_path,
                ctx.total_bytes,
                spec.algo,
                if spec.algo == ChecksumAlgo::Crc32c {
                    zero_reread_crc32c
                } else {
                    None
                },
            )
            .await
        {
            Ok(out) => out,
            Err(err) => {
                return PostChecksumOutcome {
                    report: PostChecksumReport {
                        algorithm_used: spec.algo.as_str().to_string(),
                        expected_hash: Some(spec.expected_hex),
                        computed_hash: None,
                        verification_time_ms: 0,
                        throughput_mbps: 0.0,
                        status: PostChecksumStatus::RepairFailed,
                        repair_stage_used: None,
                        repaired_bytes: 0,
                        repair_attempts: 0,
                        detail_message: Some(format!("Verification read error: {err}")),
                        zero_reread: false,
                    },
                    computed_checksums: computed_map,
                };
            }
        };

        store_digest(&mut computed_map, spec.algo, &initial_hash.hex_digest);

        if constant_time_hex_eq(&initial_hash.hex_digest, &spec.expected_hex) {
            // Optionally compute BLAKE3 fingerprint when enabled and expected was another algo
            if settings.post_checksum_always_compute_blake3
                && spec.algo != ChecksumAlgo::Blake3
                && computed_map.blake3.is_none()
            {
                if let Ok(b3) = self
                    .fast_hash_file(&ctx.final_path, ctx.total_bytes, ChecksumAlgo::Blake3, None)
                    .await
                {
                    computed_map.blake3 = Some(b3.hex_digest);
                }
            }
            info!(
                "Task {} post-checksum VERIFIED ({}, {} ms, {:.1} MB/s, zero_reread={})",
                ctx.task_id,
                spec.algo.as_str(),
                initial_hash.elapsed_ms,
                initial_hash.throughput_mbps,
                initial_hash.zero_reread
            );
            return PostChecksumOutcome {
                report: PostChecksumReport {
                    algorithm_used: spec.algo.as_str().to_string(),
                    expected_hash: Some(spec.expected_hex),
                    computed_hash: Some(initial_hash.hex_digest),
                    verification_time_ms: initial_hash.elapsed_ms,
                    throughput_mbps: initial_hash.throughput_mbps,
                    status: PostChecksumStatus::Verified,
                    repair_stage_used: None,
                    repaired_bytes: 0,
                    repair_attempts: 0,
                    detail_message: Some(format!("Matched {} ({})", spec.algo.as_str(), spec.source)),
                    zero_reread: initial_hash.zero_reread,
                },
                computed_checksums: computed_map,
            };
        }

        // Mismatch detected!
        warn!(
            "Task {} post-checksum MISMATCH ({}): expected={}, computed={}",
            ctx.task_id,
            spec.algo.as_str(),
            spec.expected_hex,
            initial_hash.hex_digest
        );

        if !settings.post_checksum_auto_repair || !ctx.supports_range || ctx.total_bytes == 0 {
            return PostChecksumOutcome {
                report: PostChecksumReport {
                    algorithm_used: spec.algo.as_str().to_string(),
                    expected_hash: Some(spec.expected_hex),
                    computed_hash: Some(initial_hash.hex_digest),
                    verification_time_ms: initial_hash.elapsed_ms,
                    throughput_mbps: initial_hash.throughput_mbps,
                    status: PostChecksumStatus::Mismatch,
                    repair_stage_used: None,
                    repaired_bytes: 0,
                    repair_attempts: 0,
                    detail_message: Some(if !settings.post_checksum_auto_repair {
                        "Checksum mismatch (auto-repair disabled)".to_string()
                    } else {
                        "Checksum mismatch (server does not support Range requests for in-place repair)"
                            .to_string()
                    }),
                    zero_reread: initial_hash.zero_reread,
                },
                computed_checksums: computed_map,
            };
        }

        // ====================================================================
        // 3-Stage Post-Download Auto-Repair State Machine
        // ====================================================================
        let max_attempts = settings.post_checksum_max_repair_attempts.clamp(1, 5);
        let mut attempts_used: u32 = 0;
        let mut total_repaired_bytes: u64 = 0;
        let mut last_stage: Option<String> = None;
        let mut last_hash_outcome = initial_hash;
        let mut last_failure_reason: Option<String> = None;

        let final_path_str = ctx.final_path.to_string_lossy();
        let handle = match NativeFileHandle::open_and_preallocate(
            final_path_str.as_ref(),
            ctx.total_bytes,
        ) {
            Ok(h) => Arc::new(h),
            Err(err) => {
                return PostChecksumOutcome {
                    report: PostChecksumReport {
                        algorithm_used: spec.algo.as_str().to_string(),
                        expected_hash: Some(spec.expected_hex),
                        computed_hash: Some(last_hash_outcome.hex_digest),
                        verification_time_ms: last_hash_outcome.elapsed_ms,
                        throughput_mbps: last_hash_outcome.throughput_mbps,
                        status: PostChecksumStatus::RepairFailed,
                        repair_stage_used: None,
                        repaired_bytes: 0,
                        repair_attempts: 0,
                        detail_message: Some(format!("Failed to open file for in-place repair: {err}")),
                        zero_reread: false,
                    },
                    computed_checksums: computed_map,
                };
            }
        };

        let mut all_mirrors: Vec<String> = Vec::new();
        if settings.cross_mirror_failover_repair {
            if let Some(ref eng) = ctx.integrity_engine {
                for m in eng.available_mirrors() {
                    if m != ctx.primary_url && !all_mirrors.contains(&m) {
                        all_mirrors.push(m);
                    }
                }
            }
            for m in &ctx.extra_mirrors {
                if m != &ctx.primary_url && !all_mirrors.contains(m) {
                    all_mirrors.push(m.clone());
                }
            }
        }

        // --- Stage 1: Pinpoint Tree / Piece Repair (16 KiB - 256 KiB slices) ---
        if attempts_used < max_attempts {
            if let Some(ref eng) = ctx.integrity_engine {
                let handle_clone = Arc::clone(&handle);
                let eng_clone = Arc::clone(eng);
                let bad_orders = tokio::task::spawn_blocking(move || {
                    eng_clone.scan_corrupted_tree_blocks(&handle_clone)
                })
                .await
                .unwrap_or_default();

                if !bad_orders.is_empty() {
                    attempts_used += 1;
                    last_stage = Some("stage1_pinpoint_tree".to_string());
                    info!(
                        "Task {} Stage 1 Pinpoint Tree Repair: patching {} bad blocks",
                        ctx.task_id,
                        bad_orders.len()
                    );
                    let patched = self
                        .patch_repair_orders(
                            &ctx,
                            &handle,
                            &bad_orders,
                            &all_mirrors,
                            settings,
                            false,
                        )
                        .await;
                    total_repaired_bytes = total_repaired_bytes.saturating_add(patched);
                    let _ = handle.fsync();

                    if let Ok(recheck) = self
                        .fast_hash_file(&ctx.final_path, ctx.total_bytes, spec.algo, None)
                        .await
                    {
                        store_digest(&mut computed_map, spec.algo, &recheck.hex_digest);
                        last_hash_outcome = recheck;
                        if constant_time_hex_eq(&last_hash_outcome.hex_digest, &spec.expected_hex) {
                            return self
                                .finish_repaired(
                                    &ctx,
                                    settings,
                                    spec,
                                    last_hash_outcome,
                                    computed_map,
                                    last_stage,
                                    total_repaired_bytes,
                                    attempts_used,
                                )
                                .await;
                        }
                    }
                }
            }
        }

        // --- Stage 2: Risk-Scored Segment Repair (re-fetch only segments with risk_score > 0) ---
        if attempts_used < max_attempts {
            let mut risky: Vec<SegmentRiskSnapshot> = ctx
                .segment_risks
                .iter()
                .filter(|s| s.risk_score() > 0 && s.byte_len() > 0)
                .cloned()
                .collect();
            risky.sort_by(|a, b| b.risk_score().cmp(&a.risk_score()));

            if !risky.is_empty() {
                attempts_used += 1;
                last_stage = Some("stage2_risk_scored_segments".to_string());
                info!(
                    "Task {} Stage 2 Risk-Scored Segment Repair: re-fetching {} flagged segments",
                    ctx.task_id,
                    risky.len()
                );

                let orders: Vec<RepairOrder> = risky
                    .iter()
                    .enumerate()
                    .map(|(idx, seg)| RepairOrder {
                        start_byte: seg.start_byte,
                        end_byte: seg.end_byte.min(ctx.total_bytes.saturating_sub(1)),
                        override_mirror_url: if !all_mirrors.is_empty() {
                            Some(all_mirrors[idx % all_mirrors.len()].clone())
                        } else {
                            None
                        },
                        reason: format!(
                            "Stage 2 risky segment #{} (risk_score={})",
                            seg.connection_index,
                            seg.risk_score()
                        ),
                    })
                    .collect();

                let patched = self
                    .patch_repair_orders(&ctx, &handle, &orders, &all_mirrors, settings, true)
                    .await;
                total_repaired_bytes = total_repaired_bytes.saturating_add(patched);
                let _ = handle.fsync();

                if let Ok(recheck) = self
                    .fast_hash_file(&ctx.final_path, ctx.total_bytes, spec.algo, None)
                    .await
                {
                    store_digest(&mut computed_map, spec.algo, &recheck.hex_digest);
                    last_hash_outcome = recheck;
                    if constant_time_hex_eq(&last_hash_outcome.hex_digest, &spec.expected_hex) {
                        return self
                            .finish_repaired(
                                &ctx,
                                settings,
                                spec,
                                last_hash_outcome,
                                computed_map,
                                last_stage,
                                total_repaired_bytes,
                                attempts_used,
                            )
                            .await;
                    }
                }
            }
        }

        // --- Stage 3: Delta-Probe / Mirror Bisection Repair ---
        if attempts_used < max_attempts {
            attempts_used += 1;
            last_stage = Some("stage3_delta_probe_bisection".to_string());
            info!(
                "Task {} Stage 3 Delta-Probe / Mirror Bisection Repair starting",
                ctx.task_id
            );

            let (patched_bytes, divergent_slices) = self
                .run_stage3_delta_probe(&ctx, &handle, &all_mirrors, settings)
                .await;
            total_repaired_bytes = total_repaired_bytes.saturating_add(patched_bytes);
            let _ = handle.fsync();

            if divergent_slices == 0 {
                last_failure_reason = Some(
                    "Server content matches on-disk bytes across fresh no-cache probes, but still disagrees with expected checksum (outdated or incorrect expected hash)".to_string(),
                );
            } else if let Ok(recheck) = self
                .fast_hash_file(&ctx.final_path, ctx.total_bytes, spec.algo, None)
                .await
            {
                store_digest(&mut computed_map, spec.algo, &recheck.hex_digest);
                last_hash_outcome = recheck;
                if constant_time_hex_eq(&last_hash_outcome.hex_digest, &spec.expected_hex) {
                    return self
                        .finish_repaired(
                            &ctx,
                            settings,
                            spec,
                            last_hash_outcome,
                            computed_map,
                            last_stage,
                            total_repaired_bytes,
                            attempts_used,
                        )
                        .await;
                }
            }
        }

        let final_reason = last_failure_reason.unwrap_or_else(|| {
            format!(
                "Checksum still mismatched after {} auto-repair attempt(s): expected {}, computed {}",
                attempts_used, spec.expected_hex, last_hash_outcome.hex_digest
            )
        });

        PostChecksumOutcome {
            report: PostChecksumReport {
                algorithm_used: spec.algo.as_str().to_string(),
                expected_hash: Some(spec.expected_hex),
                computed_hash: Some(last_hash_outcome.hex_digest),
                verification_time_ms: last_hash_outcome.elapsed_ms,
                throughput_mbps: last_hash_outcome.throughput_mbps,
                status: PostChecksumStatus::RepairFailed,
                repair_stage_used: last_stage,
                repaired_bytes: total_repaired_bytes,
                repair_attempts: attempts_used,
                detail_message: Some(final_reason),
                zero_reread: false,
            },
            computed_checksums: computed_map,
        }
    }

    async fn finish_repaired(
        &self,
        ctx: &PostChecksumContext,
        settings: &AppSettings,
        spec: ExpectedChecksumSpec,
        verified_hash: FastHashOutcome,
        mut computed_map: ComputedChecksums,
        repair_stage_used: Option<String>,
        repaired_bytes: u64,
        repair_attempts: u32,
    ) -> PostChecksumOutcome {
        if settings.post_checksum_always_compute_blake3
            && spec.algo != ChecksumAlgo::Blake3
            && computed_map.blake3.is_none()
        {
            if let Ok(b3) = self
                .fast_hash_file(&ctx.final_path, ctx.total_bytes, ChecksumAlgo::Blake3, None)
                .await
            {
                computed_map.blake3 = Some(b3.hex_digest);
            }
        }
        info!(
            "Task {} REPAIRED & VERIFIED via {:?} (repaired {} bytes in {} attempt(s))",
            ctx.task_id, repair_stage_used, repaired_bytes, repair_attempts
        );
        PostChecksumOutcome {
            report: PostChecksumReport {
                algorithm_used: spec.algo.as_str().to_string(),
                expected_hash: Some(spec.expected_hex),
                computed_hash: Some(verified_hash.hex_digest),
                verification_time_ms: verified_hash.elapsed_ms,
                throughput_mbps: verified_hash.throughput_mbps,
                status: PostChecksumStatus::RepairedAndVerified,
                repair_stage_used,
                repaired_bytes,
                repair_attempts,
                detail_message: Some(format!(
                    "Auto-repaired {} bytes and verified {}",
                    repaired_bytes,
                    spec.algo.as_str()
                )),
                zero_reread: false,
            },
            computed_checksums: computed_map,
        }
    }

    /// Runs the optimal hashing backend per algorithm without blocking download Tokio workers:
    /// - `Crc32c` with complete in-flight CRC32C: **< 0.1 ms, zero disk re-read**
    /// - `Blake3`: parallel multi-core `update_rayon` over 64 MB sliding windows (`spawn_blocking`)
    /// - `Sha256`/`Sha512`/`Sha1`/`Md5`/`Crc32`: C++20 `ofa_mmap_stream_hash` (`spawn_blocking`)
    async fn fast_hash_file(
        &self,
        path: &Path,
        total_bytes: u64,
        algo: ChecksumAlgo,
        zero_reread_crc32c: Option<u32>,
    ) -> Result<FastHashOutcome, StorageError> {
        let start = Instant::now();

        if algo == ChecksumAlgo::Crc32c {
            if let Some(crc) = zero_reread_crc32c {
                let elapsed = start.elapsed();
                return Ok(FastHashOutcome {
                    hex_digest: format!("{crc:08x}"),
                    elapsed_ms: elapsed.as_millis() as u64,
                    throughput_mbps: compute_throughput_mbps(total_bytes, elapsed),
                    zero_reread: true,
                });
            }
        }

        let path_owned = path.to_path_buf();
        let hex_digest = match algo {
            ChecksumAlgo::Blake3 | ChecksumAlgo::Auto => {
                tokio::task::spawn_blocking(move || parallel_blake3_file(&path_owned))
                    .await
                    .map_err(|e| StorageError::InvalidArgument(format!("BLAKE3 join error: {e}")))??
            }
            other => {
                let model_algo = other.to_model();
                tokio::task::spawn_blocking(move || {
                    mmap_stream_hash_file(&path_owned, 0, None, model_algo)
                })
                .await
                .map_err(|e| StorageError::InvalidArgument(format!("mmap hash join error: {e}")))??
            }
        };

        let elapsed = start.elapsed();
        Ok(FastHashOutcome {
            hex_digest,
            elapsed_ms: elapsed.as_millis() as u64,
            throughput_mbps: compute_throughput_mbps(total_bytes, elapsed),
            zero_reread: false,
        })
    }

    /// Re-fetches `RepairOrder` byte ranges in parallel (bounded concurrency) and writes directly
    /// to their exact final offsets via `pwrite64`.
    async fn patch_repair_orders(
        &self,
        ctx: &PostChecksumContext,
        handle: &Arc<NativeFileHandle>,
        orders: &[RepairOrder],
        mirrors: &[String],
        settings: &AppSettings,
        no_cache: bool,
    ) -> u64 {
        let sem = Arc::new(Semaphore::new(MAX_STAGE2_PARALLEL_REPAIRS));
        let mut join_handles = Vec::with_capacity(orders.len());

        for (idx, order) in orders.iter().cloned().enumerate() {
            let permit = match sem.clone().acquire_owned().await {
                Ok(p) => p,
                Err(_) => break,
            };
            let network = Arc::clone(&self.network);
            let handle = Arc::clone(handle);
            let url = order
                .override_mirror_url
                .clone()
                .filter(|_| settings.cross_mirror_failover_repair)
                .or_else(|| {
                    if settings.cross_mirror_failover_repair && !mirrors.is_empty() {
                        Some(mirrors[idx % mirrors.len()].clone())
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| ctx.primary_url.clone());
            let custom_headers = ctx.custom_headers.clone();
            let settings_cloned = settings.clone();
            let etag = ctx
                .integrity_engine
                .as_ref()
                .and_then(|eng| eng.if_range_etag());

            join_handles.push(tokio::spawn(async move {
                let _p = permit;
                fetch_and_pwrite_range(
                    &network,
                    &handle,
                    &url,
                    order.start_byte,
                    order.end_byte,
                    &custom_headers,
                    &settings_cloned,
                    etag.as_deref(),
                    no_cache,
                )
                .await
            }));
        }

        let mut total_patched = 0u64;
        for jh in join_handles {
            if let Ok(Ok(written)) = jh.await {
                total_patched = total_patched.saturating_add(written);
            }
        }
        total_patched
    }

    /// Stage 3: Probes byte ranges against an alternate mirror (if available) or a fresh
    /// `Cache-Control: no-cache` connection, compares in-RAM `CRC32C` of fetched probe bytes
    /// against on-disk `pread64` bytes, and patches ONLY divergent ranges in-place via `pwrite64`.
    async fn run_stage3_delta_probe(
        &self,
        ctx: &PostChecksumContext,
        handle: &Arc<NativeFileHandle>,
        mirrors: &[String],
        settings: &AppSettings,
    ) -> (u64, u32) {
        if ctx.total_bytes == 0 {
            return (0, 0);
        }

        let probe_ranges: Vec<(u64, u64)> = if !ctx.segment_risks.is_empty() {
            let mut segs: Vec<(u64, u64)> = ctx
                .segment_risks
                .iter()
                .filter(|s| s.byte_len() > 0)
                .map(|s| {
                    (
                        s.start_byte,
                        s.end_byte.min(ctx.total_bytes.saturating_sub(1)),
                    )
                })
                .collect();
            segs.sort_by_key(|r| r.0);
            segs
        } else {
            let slice_size = (ctx.total_bytes / MAX_STAGE3_PROBE_SLICES as u64)
                .max(DEFAULT_STAGE3_PROBE_BYTES);
            let mut ranges = Vec::new();
            let mut pos = 0u64;
            while pos < ctx.total_bytes {
                let end = pos
                    .saturating_add(slice_size)
                    .min(ctx.total_bytes)
                    .saturating_sub(1);
                ranges.push((pos, end));
                pos = end.saturating_add(1);
            }
            ranges
        };

        const MAX_STAGE3_SLICE_BYTES: u64 = 4 * 1024 * 1024;
        let mut bounded_ranges: Vec<(u64, u64)> = Vec::new();
        for (seg_start, seg_end) in probe_ranges {
            if seg_end < seg_start {
                continue;
            }
            let mut pos = seg_start;
            while pos <= seg_end && bounded_ranges.len() < MAX_STAGE3_PROBE_SLICES {
                let sub_end = pos
                    .saturating_add(MAX_STAGE3_SLICE_BYTES - 1)
                    .min(seg_end);
                bounded_ranges.push((pos, sub_end));
                pos = sub_end.saturating_add(1);
            }
            if bounded_ranges.len() >= MAX_STAGE3_PROBE_SLICES {
                break;
            }
        }

        let probe_url = if settings.cross_mirror_failover_repair && !mirrors.is_empty() {
            mirrors[0].clone()
        } else {
            ctx.primary_url.clone()
        };
        let etag = ctx
            .integrity_engine
            .as_ref()
            .and_then(|eng| eng.if_range_etag());

        let mut patched_bytes = 0u64;
        let mut divergent_count = 0u32;

        for (start, end) in bounded_ranges {
            if end < start {
                continue;
            }
            let expected_len = (end - start + 1) as usize;
            let fetched = match fetch_range_to_ram(
                &self.network,
                &probe_url,
                start,
                end,
                &ctx.custom_headers,
                settings,
                etag.as_deref(),
                true,
            )
            .await
            {
                Ok(buf) if buf.len() == expected_len => buf,
                _ => continue,
            };

            let probe_crc = crc32c_buffer_fast(&fetched, 0);
            let handle_clone = Arc::clone(handle);
            let disk_crc = tokio::task::spawn_blocking(move || {
                compute_handle_range_crc32c(&handle_clone, start, expected_len)
            })
            .await
            .ok()
            .and_then(Result::ok);

            if disk_crc != Some(probe_crc) {
                divergent_count += 1;
                let write_handle = Arc::clone(handle);
                let write_res = tokio::task::spawn_blocking(move || {
                    write_handle.pwrite_all(start, &fetched)
                })
                .await;
                if let Ok(Ok(())) = write_res {
                    patched_bytes = patched_bytes.saturating_add(expected_len as u64);
                }
            }
        }

        (patched_bytes, divergent_count)
    }
}

fn compute_handle_range_crc32c(
    handle: &NativeFileHandle,
    offset: u64,
    length: usize,
) -> Result<u32, StorageError> {
    let mut crc = 0u32;
    let mut remaining = length;
    let mut cursor = offset;
    let mut buf = vec![0u8; remaining.min(256 * 1024).max(1)];

    while remaining > 0 {
        let want = remaining.min(buf.len());
        let n = handle.pread_at(cursor, &mut buf[..want])?;
        if n == 0 {
            break;
        }
        crc = crc32c_buffer_fast(&buf[..n], crc);
        cursor += n as u64;
        remaining -= n;
    }
    Ok(crc)
}

async fn fetch_and_pwrite_range(
    network: &NetworkManager,
    handle: &NativeFileHandle,
    url: &str,
    start_byte: u64,
    end_byte: u64,
    custom_headers: &HashMap<String, String>,
    settings: &AppSettings,
    if_range_etag: Option<&str>,
    no_cache: bool,
) -> Result<u64, String> {
    if end_byte < start_byte {
        return Ok(0);
    }
    let client = network
        .client_for_url(url)
        .map_err(|e| format!("client error: {e}"))?;
    let range = format!("bytes={start_byte}-{end_byte}");
    let mut headers =
        network.build_request_headers(url, settings, custom_headers, Some(&range));
    if no_cache {
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    if let Some(etag) = if_range_etag {
        if let Ok(val) = HeaderValue::from_str(etag) {
            headers.insert(HeaderName::from_static("if-range"), val);
        }
    }

    let resp = client
        .get(url)
        .headers(headers)
        .send()
        .await
        .map_err(|e| format!("repair HTTP send failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("repair HTTP status {}", resp.status().as_u16()));
    }
    if start_byte > 0 && resp.status() == reqwest::StatusCode::OK {
        return Err("Server returned 200 OK for Range repair request (ETag changed)".to_string());
    }

    let mut stream = resp.bytes_stream();
    let mut cursor = start_byte;
    let max_bytes = end_byte - start_byte + 1;
    let mut written_total = 0u64;

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| format!("repair stream error: {e}"))?;
        if chunk.is_empty() {
            continue;
        }
        let allow = (max_bytes.saturating_sub(written_total)) as usize;
        if allow == 0 {
            break;
        }
        let slice = &chunk[..chunk.len().min(allow)];
        handle
            .pwrite_all(cursor, slice)
            .map_err(|e| format!("repair pwrite64 error: {e}"))?;
        cursor = cursor.saturating_add(slice.len() as u64);
        written_total = written_total.saturating_add(slice.len() as u64);
    }

    Ok(written_total)
}

async fn fetch_range_to_ram(
    network: &NetworkManager,
    url: &str,
    start_byte: u64,
    end_byte: u64,
    custom_headers: &HashMap<String, String>,
    settings: &AppSettings,
    if_range_etag: Option<&str>,
    no_cache: bool,
) -> Result<Vec<u8>, String> {
    if end_byte < start_byte {
        return Ok(Vec::new());
    }
    let expected_len = (end_byte - start_byte + 1) as usize;
    let client = network
        .client_for_url(url)
        .map_err(|e| format!("client error: {e}"))?;
    let range = format!("bytes={start_byte}-{end_byte}");
    let mut headers =
        network.build_request_headers(url, settings, custom_headers, Some(&range));
    if no_cache {
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    if let Some(etag) = if_range_etag {
        if let Ok(val) = HeaderValue::from_str(etag) {
            headers.insert(HeaderName::from_static("if-range"), val);
        }
    }

    let resp = client
        .get(url)
        .headers(headers)
        .send()
        .await
        .map_err(|e| format!("probe HTTP send failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("probe HTTP status {}", resp.status().as_u16()));
    }
    if start_byte > 0 && resp.status() == reqwest::StatusCode::OK {
        return Err("probe HTTP 200 instead of 206".to_string());
    }

    let mut out = Vec::with_capacity(expected_len);
    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| format!("probe stream error: {e}"))?;
        let remaining = expected_len.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    Ok(out)
}

fn store_digest(map: &mut ComputedChecksums, algo: ChecksumAlgo, hex_digest: &str) {
    let val = Some(hex_digest.to_string());
    match algo {
        ChecksumAlgo::Blake3 | ChecksumAlgo::Auto => map.blake3 = val,
        ChecksumAlgo::Crc32c => map.crc32c = val,
        ChecksumAlgo::Sha256 => map.sha256 = val,
        ChecksumAlgo::Sha512 => map.sha512 = val,
        ChecksumAlgo::Sha1 => map.sha1 = val,
        ChecksumAlgo::Md5 => map.md5 = val,
        ChecksumAlgo::Crc32 => map.crc32 = val,
    }
}
