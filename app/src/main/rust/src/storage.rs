use std::collections::HashMap;
use std::ffi::{c_char, CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use crc32fast::Hasher as Crc32Hasher;
use log::{debug, info, warn};
use md5::{Digest as Md5Digest, Md5};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use sha1::Sha1;
use sha2::{Sha256, Sha512};
use thiserror::Error;

use crate::models::{
    now_epoch_secs, AppSettings, BrowserFavorite, ChecksumAlgorithm, ComputedChecksums,
    CustomUserAgent, DownloadProtocol, DownloadStatus, DownloadTask, IntegrityTelemetry,
    PendingMux, PieceHashManifest, PostChecksumReport, SegmentProgress, SegmentStatus,
    TaskFileEntry, TrackerSubscription,
};

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("Native C++20 I/O error (errno={0})")]
    NativeErrno(i64),
    #[error("Invalid path or argument: {0}")]
    InvalidArgument(String),
}

// ============================================================================
// Direct C-ABI Binding to liboneforall_cpp.so (Zero JVM Round-Trip)
// ============================================================================

type FnPreallocateFile = unsafe extern "C" fn(path: *const c_char, total_size: i64) -> i64;
type FnPwriteOffset =
    unsafe extern "C" fn(handle_id: i64, offset: i64, data: *const u8, len: usize) -> i64;
type FnPreadOffset =
    unsafe extern "C" fn(handle_id: i64, offset: i64, out_buf: *mut u8, len: usize) -> i64;
type FnFsyncFile = unsafe extern "C" fn(handle_id: i64) -> i32;
type FnCloseFile = unsafe extern "C" fn(handle_id: i64) -> i32;
type FnHashRange = unsafe extern "C" fn(
    handle_id: i64,
    offset: i64,
    length: i64,
    algorithm: i32,
    out_hex_buf: *mut c_char,
    out_hex_cap: usize,
) -> i32;
type FnMmapStreamHash = unsafe extern "C" fn(
    path: *const c_char,
    offset: i64,
    length: i64,
    algorithm: i32,
    out_hex_buf: *mut c_char,
    out_hex_cap: usize,
) -> i32;
type FnCrc32cBuffer =
    unsafe extern "C" fn(data: *const u8, len: usize, initial_crc: u32) -> u32;
type FnCrc32cCombine = unsafe extern "C" fn(crc1: u32, crc2: u32, len2: u64) -> u32;

struct CppFfiTable {
    preallocate_file: FnPreallocateFile,
    pwrite_offset: FnPwriteOffset,
    pread_offset: FnPreadOffset,
    fsync_file: FnFsyncFile,
    close_file: FnCloseFile,
    hash_range: FnHashRange,
    mmap_stream_hash: Option<FnMmapStreamHash>,
    crc32c_buffer: Option<FnCrc32cBuffer>,
    crc32c_combine: Option<FnCrc32cCombine>,
}

unsafe impl Send for CppFfiTable {}
unsafe impl Sync for CppFfiTable {}

static CPP_FFI: OnceLock<Option<CppFfiTable>> = OnceLock::new();

fn resolve_cpp_ffi() -> Option<&'static CppFfiTable> {
    CPP_FFI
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

            macro_rules! load_opt_sym {
                ($name:literal, $ty:ty) => {{
                    CString::new($name).ok().and_then(|sym| {
                        let ptr = libc::dlsym(handle, sym.as_ptr());
                        if ptr.is_null() {
                            None
                        } else {
                            Some(std::mem::transmute::<*mut libc::c_void, $ty>(ptr))
                        }
                    })
                }};
            }

            let table = CppFfiTable {
                preallocate_file: load_sym!("ofa_preallocate_file", FnPreallocateFile),
                pwrite_offset: load_sym!("ofa_pwrite_offset", FnPwriteOffset),
                pread_offset: load_sym!("ofa_pread_offset", FnPreadOffset),
                fsync_file: load_sym!("ofa_fsync_file", FnFsyncFile),
                close_file: load_sym!("ofa_close_file", FnCloseFile),
                hash_range: load_sym!("ofa_hash_range", FnHashRange),
                mmap_stream_hash: load_opt_sym!("ofa_mmap_stream_hash", FnMmapStreamHash),
                crc32c_buffer: load_opt_sym!("ofa_crc32c_buffer", FnCrc32cBuffer),
                crc32c_combine: load_opt_sym!("ofa_crc32c_combine", FnCrc32cCombine),
            };
            debug!("Bound Rust storage directly to liboneforall_cpp.so C-ABI");
            Some(table)
        })
        .as_ref()
}

/// Zero-copy bounded 64 MB sliding-window `mmap64` file hash via C++20 `ofa_mmap_stream_hash`
/// (ARMv8 Crypto SHA-256 + ARMv8 CRC32C when available), with pure-Rust streaming fallback.
pub fn mmap_stream_hash_file(
    path: &Path,
    offset: u64,
    length: Option<u64>,
    algo: ChecksumAlgorithm,
) -> Result<String, StorageError> {
    if algo == ChecksumAlgorithm::None {
        return Err(StorageError::InvalidArgument("None checksum algorithm".into()));
    }
    if let (Some(ffi), Some(abi_code)) = (resolve_cpp_ffi(), algo.cpp_abi_code()) {
        if let Some(f) = ffi.mmap_stream_hash {
            if let Some(path_str) = path.to_str() {
                if let Ok(c_path) = CString::new(path_str) {
                    let mut out_buf = [0u8; 256];
                    let len_arg = length.map(|l| l as i64).unwrap_or(-1);
                    let rc = unsafe {
                        f(
                            c_path.as_ptr(),
                            offset as i64,
                            len_arg,
                            abi_code,
                            out_buf.as_mut_ptr() as *mut c_char,
                            out_buf.len(),
                        )
                    };
                    if rc >= 0 {
                        let cstr = unsafe { CStr::from_ptr(out_buf.as_ptr() as *const c_char) };
                        return Ok(cstr.to_string_lossy().into_owned());
                    }
                    warn!("ofa_mmap_stream_hash returned {rc}; falling back to Rust streaming hash");
                }
            }
        }
    }

    let file = File::open(path)?;
    let total_len = file.metadata()?.len();
    let clamped_offset = offset.min(total_len);
    let avail = total_len.saturating_sub(clamped_offset);
    let to_read = length.map(|l| l.min(avail)).unwrap_or(avail);

    let mut cursor = clamped_offset;
    let mut remaining = to_read;
    let mut buf = vec![0u8; 512 * 1024];

    match algo {
        ChecksumAlgorithm::Crc32 => {
            let mut h = Crc32Hasher::new();
            while remaining > 0 {
                let want = remaining.min(buf.len() as u64) as usize;
                let n = file.read_at(&mut buf[..want], cursor)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
                cursor += n as u64;
                remaining -= n as u64;
            }
            Ok(format!("{:08x}", h.finalize()))
        }
        ChecksumAlgorithm::Crc32c => {
            let mut crc = 0u32;
            while remaining > 0 {
                let want = remaining.min(buf.len() as u64) as usize;
                let n = file.read_at(&mut buf[..want], cursor)?;
                if n == 0 {
                    break;
                }
                crc = crc32c_buffer_fast(&buf[..n], crc);
                cursor += n as u64;
                remaining -= n as u64;
            }
            Ok(format!("{:08x}", crc))
        }
        ChecksumAlgorithm::Md5 => {
            let mut h = Md5::new();
            while remaining > 0 {
                let want = remaining.min(buf.len() as u64) as usize;
                let n = file.read_at(&mut buf[..want], cursor)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
                cursor += n as u64;
                remaining -= n as u64;
            }
            Ok(bytes_to_lower_hex(&h.finalize()))
        }
        ChecksumAlgorithm::Sha1 => {
            let mut h = Sha1::new();
            while remaining > 0 {
                let want = remaining.min(buf.len() as u64) as usize;
                let n = file.read_at(&mut buf[..want], cursor)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
                cursor += n as u64;
                remaining -= n as u64;
            }
            Ok(bytes_to_lower_hex(&h.finalize()))
        }
        ChecksumAlgorithm::Sha256 => {
            let mut h = Sha256::new();
            while remaining > 0 {
                let want = remaining.min(buf.len() as u64) as usize;
                let n = file.read_at(&mut buf[..want], cursor)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
                cursor += n as u64;
                remaining -= n as u64;
            }
            Ok(bytes_to_lower_hex(&h.finalize()))
        }
        ChecksumAlgorithm::Sha512 => {
            let mut h = Sha512::new();
            while remaining > 0 {
                let want = remaining.min(buf.len() as u64) as usize;
                let n = file.read_at(&mut buf[..want], cursor)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
                cursor += n as u64;
                remaining -= n as u64;
            }
            Ok(bytes_to_lower_hex(&h.finalize()))
        }
        ChecksumAlgorithm::Blake3 | ChecksumAlgorithm::Auto => {
            let mut h = blake3::Hasher::new();
            while remaining > 0 {
                let want = remaining.min(buf.len() as u64) as usize;
                let n = file.read_at(&mut buf[..want], cursor)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
                cursor += n as u64;
                remaining -= n as u64;
            }
            Ok(h.finalize().to_hex().to_string())
        }
        ChecksumAlgorithm::None => Err(StorageError::InvalidArgument("None checksum algorithm".into())),
    }
}

/// Hardware-accelerated CRC32C via C++20 `ofa_crc32c_buffer` when available, with Rust `crc32c` crate fallback.
pub fn crc32c_buffer_fast(data: &[u8], initial_crc: u32) -> u32 {
    if let Some(ffi) = resolve_cpp_ffi() {
        if let Some(f) = ffi.crc32c_buffer {
            return unsafe { f(data.as_ptr(), data.len(), initial_crc) };
        }
    }
    crc32c::crc32c_append(initial_crc, data)
}

/// Algebraic O(log N) CRC32C combination via C++20 `ofa_crc32c_combine` when available, with Rust fallback.
pub fn crc32c_combine_fast(crc1: u32, crc2: u32, len2: u64) -> u32 {
    if let Some(ffi) = resolve_cpp_ffi() {
        if let Some(f) = ffi.crc32c_combine {
            return unsafe { f(crc1, crc2, len2) };
        }
    }
    crc32c::crc32c_combine(crc1, crc2, len2 as usize)
}

// ============================================================================
// Permanent In-Place Pre-Allocated File Handle (C++20 Primary + Rust Fallback)
// ============================================================================

enum HandleBackend {
    CppHandle(i64),
    RustFile(Arc<File>),
}

/// Thread-safe, lock-free direct byte-offset file handle enforcing permanent in-place
/// pre-allocation (0-second completion rebuild, zero temp-file duplication).
pub struct NativeFileHandle {
    backend: HandleBackend,
    path: String,
    closed: Mutex<bool>,
}

static PROBE_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

fn test_directory_writable(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let seq = PROBE_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe_path = dir.join(format!(".ofa_write_probe_{}_{}", std::process::id(), seq));
    let f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&probe_path)?;
    drop(f);
    let _ = std::fs::remove_file(&probe_path);
    Ok(())
}

/// Ensures the requested download directory exists and is writable. If Android scoped-storage
/// permissions (e.g., `EACCES` on `/storage/emulated/0/Download/One for all`) reject creation or
/// writing, automatically falls back to `fallback_dir` (the app's guaranteed-writable private
/// downloads directory) and logs the exact resolved path.
pub fn resolve_writable_download_dir(
    preferred_dir: &str,
    fallback_dir: &Path,
) -> Result<(String, bool), StorageError> {
    let preferred_trimmed = preferred_dir.trim();
    if !preferred_trimmed.is_empty() {
        let preferred_path = Path::new(preferred_trimmed);
        match test_directory_writable(preferred_path) {
            Ok(()) => {
                return Ok((preferred_trimmed.to_string(), false));
            }
            Err(err) => {
                warn!(
                    "Preferred download directory '{}' is not writable ({}); falling back to '{}'",
                    preferred_trimmed,
                    err,
                    fallback_dir.display()
                );
            }
        }
    }

    test_directory_writable(fallback_dir).map_err(|err| {
        StorageError::Io(io::Error::new(
            err.kind(),
            format!(
                "Neither preferred dir '{}' nor fallback dir '{}' is writable: {}",
                preferred_trimmed,
                fallback_dir.display(),
                err
            ),
        ))
    })?;

    let fallback_str = fallback_dir.to_string_lossy().into_owned();
    info!("Using writable fallback download directory: {fallback_str}");
    Ok((fallback_str, true))
}

impl NativeFileHandle {
    pub fn open_and_preallocate(path: &str, total_size: u64) -> Result<Self, StorageError> {
        if path.trim().is_empty() {
            return Err(StorageError::InvalidArgument("Empty destination path".into()));
        }
        let signed_size = i64::try_from(total_size)
            .map_err(|_| StorageError::InvalidArgument("File size exceeds i64::MAX".into()))?;

        // Primary path: C++20 liboneforall_cpp.so permanent fallocate/ftruncate + lock-free slot
        if let Some(ffi) = resolve_cpp_ffi() {
            if let Ok(c_path) = CString::new(path) {
                let rc = unsafe { (ffi.preallocate_file)(c_path.as_ptr(), signed_size) };
                if rc > 0 {
                    return Ok(Self {
                        backend: HandleBackend::CppHandle(rc),
                        path: path.to_string(),
                        closed: Mutex::new(false),
                    });
                }
                warn!("ofa_preallocate_file returned {rc} for {path}; falling back to Rust POSIX preallocation");
            }
        }

        // Pure-Rust fallback: still enforces permanent in-place fallocate -> set_len
        if let Some(parent) = Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;

        if total_size > 0 {
            let mut allocated = false;
            #[cfg(any(target_os = "android", target_os = "linux"))]
            {
                let fd = file.as_raw_fd();
                let rc = unsafe { libc::fallocate64(fd, 0, 0, signed_size as libc::off64_t) };
                if rc == 0 {
                    allocated = true;
                }
            }
            if !allocated {
                file.set_len(total_size)?;
            }
        }

        Ok(Self {
            backend: HandleBackend::RustFile(Arc::new(file)),
            path: path.to_string(),
            closed: Mutex::new(false),
        })
    }

    /// Opens and pre-allocates `path`, automatically recovering from Android 11–17 Scoped Storage
    /// `EACCES` (`PermissionDenied`, os error 13) caused by an existing file created by an earlier
    /// uninstalled app UID by probing `<stem> (1)<ext>` .. `<stem> (99)<ext>` in the SAME public
    /// directory BEFORE ever falling back to private app storage.
    pub fn open_and_preallocate_with_public_dedup(
        path: &str,
        total_size: u64,
    ) -> Result<(Self, String), StorageError> {
        match Self::open_and_preallocate(path, total_size) {
            Ok(handle) => Ok((handle, path.to_string())),
            Err(first_err) if is_eacces_error(&first_err) => {
                warn!(
                    "Opening '{}' hit EACCES (os error 13); probing deduplicated filenames (1)..(99) in same public directory",
                    path
                );
                for idx in 1..=99u32 {
                    let candidate = deduplicate_filename_variant(path, idx);
                    match Self::open_and_preallocate(&candidate, total_size) {
                        Ok(handle) => {
                            info!(
                                "Resolved public-storage EACCES collision: '{}' -> '{}'",
                                path, candidate
                            );
                            return Ok((handle, candidate));
                        }
                        Err(err) if is_eacces_error(&err) => continue,
                        Err(other_err) => return Err(other_err),
                    }
                }
                Err(first_err)
            }
            Err(other_err) => Err(other_err),
        }
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn pwrite_all(&self, offset: u64, data: &[u8]) -> Result<(), StorageError> {
        if data.is_empty() {
            return Ok(());
        }
        match &self.backend {
            HandleBackend::CppHandle(handle_id) => {
                let ffi = resolve_cpp_ffi()
                    .ok_or_else(|| StorageError::InvalidArgument("C++ FFI unavailable".into()))?;
                let mut written_total: usize = 0;
                while written_total < data.len() {
                    let cur_off = i64::try_from(offset.saturating_add(written_total as u64))
                        .map_err(|_| StorageError::InvalidArgument("Offset overflow".into()))?;
                    let slice = &data[written_total..];
                    let rc = unsafe {
                        (ffi.pwrite_offset)(*handle_id, cur_off, slice.as_ptr(), slice.len())
                    };
                    if rc < 0 {
                        return Err(StorageError::NativeErrno(rc));
                    }
                    if rc == 0 {
                        return Err(StorageError::Io(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "Short pwrite64",
                        )));
                    }
                    written_total += rc as usize;
                }
                Ok(())
            }
            HandleBackend::RustFile(file) => {
                file.write_all_at(data, offset)?;
                Ok(())
            }
        }
    }

    pub fn pread_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        if buf.is_empty() {
            return Ok(0);
        }
        match &self.backend {
            HandleBackend::CppHandle(handle_id) => {
                let ffi = resolve_cpp_ffi()
                    .ok_or_else(|| StorageError::InvalidArgument("C++ FFI unavailable".into()))?;
                let cur_off = i64::try_from(offset)
                    .map_err(|_| StorageError::InvalidArgument("Offset overflow".into()))?;
                let rc = unsafe {
                    (ffi.pread_offset)(*handle_id, cur_off, buf.as_mut_ptr(), buf.len())
                };
                if rc < 0 {
                    return Err(StorageError::NativeErrno(rc));
                }
                Ok(rc as usize)
            }
            HandleBackend::RustFile(file) => Ok(file.read_at(buf, offset)?),
        }
    }

    pub fn fsync(&self) -> Result<(), StorageError> {
        match &self.backend {
            HandleBackend::CppHandle(handle_id) => {
                if let Some(ffi) = resolve_cpp_ffi() {
                    let rc = unsafe { (ffi.fsync_file)(*handle_id) };
                    if rc < 0 {
                        return Err(StorageError::NativeErrno(rc as i64));
                    }
                }
                Ok(())
            }
            HandleBackend::RustFile(file) => {
                file.sync_all()?;
                Ok(())
            }
        }
    }

    /// Verifies a byte range `[offset, offset + length)` directly on the open handle
    /// via C++20 `ofa_hash_range` (zero JVM round-trip), falling back to streaming Rust hashers.
    pub fn hash_range(
        &self,
        offset: u64,
        length: u64,
        algo: ChecksumAlgorithm,
    ) -> Result<String, StorageError> {
        if algo == ChecksumAlgorithm::None {
            return Err(StorageError::InvalidArgument("No checksum algorithm specified".into()));
        }

        if let Some(abi_code) = algo.cpp_abi_code() {
            if let HandleBackend::CppHandle(handle_id) = &self.backend {
                if let Some(ffi) = resolve_cpp_ffi() {
                    let mut hex_buf = [0u8; 160];
                    let off_i64 = i64::try_from(offset)
                        .map_err(|_| StorageError::InvalidArgument("Offset overflow".into()))?;
                    let len_i64 = i64::try_from(length)
                        .map_err(|_| StorageError::InvalidArgument("Length overflow".into()))?;
                    let rc = unsafe {
                        (ffi.hash_range)(
                            *handle_id,
                            off_i64,
                            len_i64,
                            abi_code,
                            hex_buf.as_mut_ptr() as *mut c_char,
                            hex_buf.len(),
                        )
                    };
                    if rc > 0 {
                        let cstr = unsafe { CStr::from_ptr(hex_buf.as_ptr() as *const c_char) };
                        if let Ok(s) = cstr.to_str() {
                            return Ok(s.to_string());
                        }
                    }
                }
            }
        }

        // Streaming Rust fallback via pread_at
        let mut buf = vec![0u8; 128 * 1024];
        let mut remaining = length;
        let mut cursor = offset;

        match algo {
            ChecksumAlgorithm::Crc32 => {
                let mut h = Crc32Hasher::new();
                while remaining > 0 {
                    let want = remaining.min(buf.len() as u64) as usize;
                    let n = self.pread_at(cursor, &mut buf[..want])?;
                    if n == 0 {
                        break;
                    }
                    h.update(&buf[..n]);
                    cursor += n as u64;
                    remaining -= n as u64;
                }
                Ok(format!("{:08x}", h.finalize()))
            }
            ChecksumAlgorithm::Crc32c => {
                let mut crc = 0u32;
                while remaining > 0 {
                    let want = remaining.min(buf.len() as u64) as usize;
                    let n = self.pread_at(cursor, &mut buf[..want])?;
                    if n == 0 {
                        break;
                    }
                    crc = crc32c_buffer_fast(&buf[..n], crc);
                    cursor += n as u64;
                    remaining -= n as u64;
                }
                Ok(format!("{:08x}", crc))
            }
            ChecksumAlgorithm::Md5 => {
                let mut h = Md5::new();
                while remaining > 0 {
                    let want = remaining.min(buf.len() as u64) as usize;
                    let n = self.pread_at(cursor, &mut buf[..want])?;
                    if n == 0 {
                        break;
                    }
                    h.update(&buf[..n]);
                    cursor += n as u64;
                    remaining -= n as u64;
                }
                Ok(bytes_to_lower_hex(&h.finalize()))
            }
            ChecksumAlgorithm::Sha1 => {
                let mut h = Sha1::new();
                while remaining > 0 {
                    let want = remaining.min(buf.len() as u64) as usize;
                    let n = self.pread_at(cursor, &mut buf[..want])?;
                    if n == 0 {
                        break;
                    }
                    h.update(&buf[..n]);
                    cursor += n as u64;
                    remaining -= n as u64;
                }
                Ok(bytes_to_lower_hex(&h.finalize()))
            }
            ChecksumAlgorithm::Sha256 => {
                let mut h = Sha256::new();
                while remaining > 0 {
                    let want = remaining.min(buf.len() as u64) as usize;
                    let n = self.pread_at(cursor, &mut buf[..want])?;
                    if n == 0 {
                        break;
                    }
                    h.update(&buf[..n]);
                    cursor += n as u64;
                    remaining -= n as u64;
                }
                Ok(bytes_to_lower_hex(&h.finalize()))
            }
            ChecksumAlgorithm::Sha512 => {
                let mut h = Sha512::new();
                while remaining > 0 {
                    let want = remaining.min(buf.len() as u64) as usize;
                    let n = self.pread_at(cursor, &mut buf[..want])?;
                    if n == 0 {
                        break;
                    }
                    h.update(&buf[..n]);
                    cursor += n as u64;
                    remaining -= n as u64;
                }
                Ok(bytes_to_lower_hex(&h.finalize()))
            }
            ChecksumAlgorithm::Blake3 | ChecksumAlgorithm::Auto => {
                let mut h = blake3::Hasher::new();
                while remaining > 0 {
                    let want = remaining.min(buf.len() as u64) as usize;
                    let n = self.pread_at(cursor, &mut buf[..want])?;
                    if n == 0 {
                        break;
                    }
                    h.update(&buf[..n]);
                    cursor += n as u64;
                    remaining -= n as u64;
                }
                Ok(h.finalize().to_hex().to_string())
            }
            ChecksumAlgorithm::None => Err(StorageError::InvalidArgument("None algorithm".into())),
        }
    }

    pub fn close(&self) -> Result<(), StorageError> {
        let mut closed = self.closed.lock();
        if *closed {
            return Ok(());
        }
        *closed = true;
        match &self.backend {
            HandleBackend::CppHandle(handle_id) => {
                if let Some(ffi) = resolve_cpp_ffi() {
                    let rc = unsafe { (ffi.close_file)(*handle_id) };
                    if rc < 0 {
                        return Err(StorageError::NativeErrno(rc as i64));
                    }
                }
                Ok(())
            }
            HandleBackend::RustFile(file) => {
                let _ = file.sync_all();
                Ok(())
            }
        }
    }
}

impl Drop for NativeFileHandle {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// Computes CRC32, CRC32C, MD5, SHA-1, SHA-256, BLAKE3, and SHA-512 in a single streaming disk
/// pass upon download completion.
pub fn compute_all_file_checksums(path: &str) -> Result<ComputedChecksums, StorageError> {
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; 128 * 1024];
    let mut crc = Crc32Hasher::new();
    let mut crc32c_val = 0u32;
    let mut md5 = Md5::new();
    let mut sha1 = Sha1::new();
    let mut sha256 = Sha256::new();
    let mut blake3_h = blake3::Hasher::new();
    let mut sha512 = Sha512::new();

    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        crc.update(chunk);
        crc32c_val = crc32c_buffer_fast(chunk, crc32c_val);
        md5.update(chunk);
        sha1.update(chunk);
        sha256.update(chunk);
        blake3_h.update(chunk);
        sha512.update(chunk);
    }

    Ok(ComputedChecksums {
        crc32: Some(format!("{:08x}", crc.finalize())),
        crc32c: Some(format!("{:08x}", crc32c_val)),
        md5: Some(bytes_to_lower_hex(&md5.finalize())),
        sha1: Some(bytes_to_lower_hex(&sha1.finalize())),
        sha256: Some(bytes_to_lower_hex(&sha256.finalize())),
        blake3: Some(blake3_h.finalize().to_hex().to_string()),
        sha512: Some(bytes_to_lower_hex(&sha512.finalize())),
    })
}

pub fn bytes_to_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Returns `true` when `err` represents POSIX `EACCES`/`EPERM` (`PermissionDenied`, os error 13),
/// which occurs on Android 11–17 Scoped Storage when a file with the same name in public
/// `Download/One for all` is owned by an earlier uninstalled UID.
pub fn is_eacces_error(err: &StorageError) -> bool {
    match err {
        StorageError::Io(io_err) => {
            io_err.kind() == io::ErrorKind::PermissionDenied
                || io_err.raw_os_error() == Some(libc::EACCES)
                || io_err.raw_os_error() == Some(libc::EPERM)
        }
        StorageError::NativeErrno(rc) => {
            *rc == -(libc::EACCES as i64) || *rc == -(libc::EPERM as i64)
        }
        _ => false,
    }
}

/// Strips a trailing ` (N)` collision counter (1..=9999) from a filename stem so repeated
/// non-colliding path resolution is strictly idempotent (`foo (2).mp4` -> `foo`, never `foo (2) (1)`).
pub fn strip_trailing_collision_index(stem: &str) -> &str {
    let trimmed = stem.trim_end();
    if let Some(without_close) = trimmed.strip_suffix(')') {
        if let Some(open_idx) = without_close.rfind(" (") {
            let digits = &without_close[open_idx + 2..];
            if !digits.is_empty()
                && digits.len() <= 4
                && digits.chars().all(|c| c.is_ascii_digit())
                && open_idx > 0
            {
                return without_close[..open_idx].trim_end();
            }
        }
    }
    trimmed
}

/// Builds a non-colliding filename variant `<stem> ({index})<ext>` inside the exact same parent
/// directory, preserving compound suffixes such as `.mp4.video.part`, `.mp4.audio.part`,
/// `.video.part`, `.audio.part`, `.tar.gz`, `.tar.xz`, and `.tar.bz2`.
/// Always strips any existing trailing ` (N)` suffix first so repeated calls never produce ` (2) (1)`.
pub fn deduplicate_filename_variant(path: &str, index: u32) -> String {
    let p = Path::new(path);
    let parent = p.parent();
    let file_name = p
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("download.bin");

    let (inner_name, part_suffix) = split_part_suffix(file_name);
    let (raw_stem, ext) = split_file_stem_ext(inner_name);
    let base_stem = strip_trailing_collision_index(raw_stem);
    let candidate_name = format!("{base_stem} ({index}){ext}{part_suffix}");

    match parent {
        Some(dir) if !dir.as_os_str().is_empty() => {
            format!("{}/{}", dir.to_string_lossy().trim_end_matches('/'), candidate_name)
        }
        _ => candidate_name,
    }
}

/// Resolves a guaranteed non-colliding public output path up front:
/// - Returns `path` if it does not already exist on disk (and its parent does not return `EACCES`).
/// - Otherwise iterates `<stem> (1)<ext>` .. `<stem> (99)<ext>` in the same directory and returns
///   the first path that does not exist (avoiding both overwrites and Android Scoped Storage
///   `EACCES` collisions with files owned by earlier app install UIDs).
pub fn resolve_non_colliding_public_path(path: &str) -> String {
    let is_available = |candidate: &str| -> bool {
        let cp = Path::new(candidate);
        if cp.exists() {
            return false;
        }
        // Double-check symlink metadata in case of dangling/unreadable Scoped Storage entries
        if let Err(err) = fs::symlink_metadata(cp) {
            if err.kind() == io::ErrorKind::NotFound {
                return true;
            }
            if err.kind() == io::ErrorKind::PermissionDenied
                || err.raw_os_error() == Some(libc::EACCES)
                || err.raw_os_error() == Some(libc::EPERM)
            {
                return false;
            }
        } else {
            return false;
        }
        true
    };

    if is_available(path) {
        return path.to_string();
    }
    for idx in 1..=99u32 {
        let candidate = deduplicate_filename_variant(path, idx);
        if is_available(&candidate) {
            info!(
                "Resolved non-colliding public output path: '{}' -> '{}'",
                path, candidate
            );
            return candidate;
        }
    }
    path.to_string()
}

/// Joins `dir` and `filename`, sanitizing the filename and preserving its extension, then
/// resolves a guaranteed non-colliding output path (`video.mp4` -> `video (1).mp4` -> ...).
pub fn resolve_unique_output_path(dir: &str, filename: &str) -> String {
    let trimmed_dir = dir.trim().trim_end_matches('/');
    let ext = extract_preserved_extension(filename);
    let safe_name = enforce_preserved_extension(filename, &ext);
    let candidate = if trimmed_dir.is_empty() {
        safe_name
    } else {
        format!("{trimmed_dir}/{safe_name}")
    };
    resolve_non_colliding_public_path(&candidate)
}

fn split_part_suffix(name: &str) -> (&str, &str) {
    let lower = name.to_ascii_lowercase();
    for suffix in [".video.part", ".audio.part", ".part"] {
        if lower.ends_with(suffix) && name.len() > suffix.len() {
            let idx = name.len() - suffix.len();
            if name.is_char_boundary(idx) {
                return (&name[..idx], &name[idx..]);
            }
        }
    }
    (name, "")
}

fn split_file_stem_ext(name: &str) -> (&str, &str) {
    let lower = name.to_ascii_lowercase();
    for compound in [".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst"] {
        if lower.ends_with(compound) && name.len() > compound.len() {
            let idx = name.len() - compound.len();
            if name.is_char_boundary(idx) {
                return (&name[..idx], &name[idx..]);
            }
        }
    }
    if let Some(dot_idx) = name.rfind('.') {
        let ext = &name[dot_idx + 1..];
        if dot_idx > 0
            && !ext.is_empty()
            && ext.len() <= 10
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return (&name[..dot_idx], &name[dot_idx..]);
        }
    }
    (name, "")
}

/// Extracts the normalized lowercase extension (with leading dot, e.g. `.mp4`, `.tar.gz`, `.apk`)
/// from a filename or path, ignoring temporary `.part` / `.video.part` / `.audio.part` suffixes.
pub fn extract_preserved_extension(name_or_path: &str) -> String {
    let trimmed = name_or_path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let file_only = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .trim();
    let (without_part, _) = split_part_suffix(file_only);
    let (_, ext) = split_file_stem_ext(without_part);
    normalize_extension(ext)
}

/// Normalizes an extension string to lowercase with a leading dot (e.g. `"MP4"` -> `".mp4"`,
/// `".tar.gz"` -> `".tar.gz"`), rejecting empty or invalid values.
pub fn normalize_extension(raw_ext: &str) -> String {
    let cleaned = raw_ext.trim().trim_start_matches('.');
    if cleaned.is_empty() {
        return String::new();
    }
    let lower = cleaned.to_ascii_lowercase();
    for compound in ["tar.gz", "tar.xz", "tar.bz2", "tar.zst"] {
        if lower == compound {
            return format!(".{compound}");
        }
    }
    if lower.len() <= 10 && lower.chars().all(|c| c.is_ascii_alphanumeric()) {
        format!(".{lower}")
    } else {
        String::new()
    }
}

fn percent_decode_segment(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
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

fn is_non_download_web_or_tld_ext(ext_no_dot_lower: &str) -> bool {
    matches!(
        ext_no_dot_lower,
        // Website TLDs (never real file formats when seen on a bare host or domain-like slug)
        "com"
            | "org"
            | "net"
            | "onion"
            | "io"
            | "co"
            | "gov"
            | "edu"
            | "mil"
            | "int"
            | "xyz"
            | "site"
            | "info"
            | "biz"
            | "app"
            | "dev"
            | "me"
            | "tv"
            | "cc"
            | "gg"
            | "uk"
            | "de"
            | "fr"
            | "ru"
            | "jp"
            | "cn"
            | "kr"
            | "in"
            | "br"
            | "au"
            | "ca"
            | "nl"
            | "se"
            | "ch"
            | "eu"
            // Web page / server-side script endpoints (defer to MIME type if a file is served from .php etc.)
            | "html"
            | "htm"
            | "xhtml"
            | "shtml"
            | "php"
            | "phtml"
            | "asp"
            | "aspx"
            | "jsp"
            | "jspx"
            | "cgi"
            | "cfm"
            | "do"
            | "action"
            | "js"
            | "mjs"
            | "cjs"
            | "css"
    )
}

fn extract_validated_display_ext_from_segment(segment: &str) -> String {
    let trimmed = segment
        .trim()
        .trim_matches(|c: char| c == '"' || c == '\'' || c.is_whitespace());
    if trimmed.is_empty() {
        return String::new();
    }
    // Strip matrix parameters (e.g., ";jsessionid=...") and any accidental query/fragment.
    let no_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let no_matrix = no_query.split(';').next().unwrap_or(no_query).trim();
    if no_matrix.is_empty() {
        return String::new();
    }

    let decoded = percent_decode_segment(no_matrix);
    let cleaned = decoded.trim();
    if cleaned.is_empty() {
        return String::new();
    }

    let (without_part, _) = split_part_suffix(cleaned);
    let lower = without_part.to_ascii_lowercase();
    for compound in [".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst"] {
        if lower.ends_with(compound) && without_part.len() > compound.len() {
            return compound.to_string();
        }
    }

    if let Some(dot_idx) = without_part.rfind('.') {
        if dot_idx == 0 {
            return String::new();
        }
        let ext = &without_part[dot_idx + 1..];
        if ext.is_empty() || ext.len() > 8 {
            return String::new();
        }
        if !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
            return String::new();
        }
        // Reject purely numeric suffixes (e.g. version strings like "v1.2" or timestamps ".2026")
        if ext.chars().all(|c| c.is_ascii_digit()) {
            return String::new();
        }
        let ext_lower = ext.to_ascii_lowercase();
        if is_non_download_web_or_tld_ext(&ext_lower) {
            return String::new();
        }
        return format!(".{ext_lower}");
    }

    String::new()
}

/// Maps a MIME type (case-insensitive, ignoring `; charset=...` parameters) to its canonical
/// dot-prefixed lowercase file extension (e.g. `"video/x-matroska"` -> `".mkv"`).
/// Returns `""` when unknown or generic (`application/octet-stream` is handled separately).
pub fn map_mime_to_extension(mime_type: &str) -> &'static str {
    let base = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        // Video
        "video/x-matroska" | "video/matroska" => ".mkv",
        "video/mp4" | "video/m4v" => ".mp4",
        "video/webm" => ".webm",
        "video/quicktime" => ".mov",
        "video/x-msvideo" | "video/avi" => ".avi",
        "video/mp2t" => ".ts",
        "video/x-flv" => ".flv",
        "video/3gpp" => ".3gp",
        "video/ogg" => ".ogv",
        // Audio
        "audio/mp4" | "audio/x-m4a" | "audio/m4a" => ".m4a",
        "audio/mpeg" | "audio/mp3" => ".mp3",
        "audio/webm" | "audio/opus" => ".webm",
        "audio/flac" | "audio/x-flac" => ".flac",
        "audio/aac" | "audio/x-aac" => ".aac",
        "audio/ogg" | "audio/vorbis" => ".ogg",
        "audio/wav" | "audio/x-wav" | "audio/wave" => ".wav",
        // Image
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/png" => ".png",
        "image/webp" => ".webp",
        "image/gif" => ".gif",
        "image/avif" => ".avif",
        "image/svg+xml" => ".svg",
        "image/bmp" | "image/x-ms-bmp" => ".bmp",
        "image/tiff" => ".tiff",
        "image/heic" => ".heic",
        "image/heif" => ".heif",
        // Archives & packages
        "application/zip" | "application/x-zip-compressed" => ".zip",
        "application/x-7z-compressed" => ".7z",
        "application/vnd.rar" | "application/x-rar-compressed" | "application/x-rar" => ".rar",
        "application/gzip" | "application/x-gzip" => ".gz",
        "application/x-bzip2" => ".bz2",
        "application/x-xz" => ".xz",
        "application/zstd" | "application/x-zstd" => ".zst",
        "application/x-tar" => ".tar",
        "application/pdf" => ".pdf",
        "application/vnd.android.package-archive" => ".apk",
        "application/epub+zip" => ".epub",
        "application/x-iso9660-image" | "application/x-cd-image" => ".iso",
        "application/x-bittorrent" => ".torrent",
        "application/vnd.apple.mpegurl" | "application/x-mpegurl" => ".m3u8",
        "application/dash+xml" => ".mpd",
        // Documents & structured files
        "application/msword" => ".doc",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => ".docx",
        "application/vnd.ms-excel" => ".xls",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => ".xlsx",
        "application/vnd.ms-powerpoint" => ".ppt",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => ".pptx",
        "application/json" => ".json",
        "text/csv" => ".csv",
        "text/plain" => ".txt",
        _ => "",
    }
}

/// Sniffs a canonical dot-prefixed lowercase file extension from the leading bytes (up to 512 bytes)
/// of an HTTP response when `Content-Type` is `application/octet-stream`/empty and neither the
/// filename nor URL path provides a valid extension.
pub fn sniff_extension_from_magic_bytes(bytes: &[u8]) -> &'static str {
    if bytes.len() < 2 {
        return "";
    }

    // JPEG: FF D8 FF
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return ".jpg";
    }
    // PNG: 89 50 4E 47 0D 0A 1A 0A
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return ".png";
    }
    // GIF: GIF87a / GIF89a
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return ".gif";
    }
    // RIFF containers: WebP / WAV / AVI
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" {
        if &bytes[8..12] == b"WEBP" {
            return ".webp";
        }
        if &bytes[8..12] == b"WAVE" {
            return ".wav";
        }
        if &bytes[8..12] == b"AVI " {
            return ".avi";
        }
    }
    // Matroska / WebM EBML header: 1A 45 DF A3
    if bytes.len() >= 4
        && bytes[0] == 0x1A
        && bytes[1] == 0x45
        && bytes[2] == 0xDF
        && bytes[3] == 0xA3
    {
        if bytes.windows(4).any(|w| w.eq_ignore_ascii_case(b"webm")) {
            return ".webm";
        }
        return ".mkv";
    }
    // ISO BMFF (`ftyp` at offset 4..8): MP4 / M4A / MOV / AVIF / HEIC / 3GP
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let brand = &bytes[8..12];
        if brand == b"M4A " || brand == b"M4B " {
            return ".m4a";
        }
        if brand == b"qt  " {
            return ".mov";
        }
        if brand == b"avif" || brand == b"avis" {
            return ".avif";
        }
        if brand == b"heic" || brand == b"heix" || brand == b"mif1" {
            return ".heic";
        }
        if brand.starts_with(b"3gp") {
            return ".3gp";
        }
        return ".mp4";
    }
    // ZIP / APK: 50 4B 03 04 or 50 4B 05 06
    if bytes.len() >= 4
        && bytes[0] == 0x50
        && bytes[1] == 0x4B
        && ((bytes[2] == 0x03 && bytes[3] == 0x04) || (bytes[2] == 0x05 && bytes[3] == 0x06))
    {
        if bytes.windows(19).any(|w| w == b"AndroidManifest.xml")
            || bytes.windows(11).any(|w| w == b"classes.dex")
        {
            return ".apk";
        }
        return ".zip";
    }
    // RAR: Rar!\x1A\x07
    if bytes.len() >= 6 && &bytes[..6] == b"Rar!\x1A\x07" {
        return ".rar";
    }
    // 7z: 37 7A BC AF 27 1C
    if bytes.len() >= 6
        && bytes[0] == 0x37
        && bytes[1] == 0x7A
        && bytes[2] == 0xBC
        && bytes[3] == 0xAF
        && bytes[4] == 0x27
        && bytes[5] == 0x1C
    {
        return ".7z";
    }
    // GZIP: 1F 8B
    if bytes[0] == 0x1F && bytes[1] == 0x8B {
        return ".gz";
    }
    // BZIP2: BZh
    if bytes.len() >= 3 && &bytes[..3] == b"BZh" {
        return ".bz2";
    }
    // XZ: FD 37 7A 58 5A 00
    if bytes.len() >= 6
        && bytes[0] == 0xFD
        && bytes[1] == 0x37
        && bytes[2] == 0x7A
        && bytes[3] == 0x58
        && bytes[4] == 0x5A
        && bytes[5] == 0x00
    {
        return ".xz";
    }
    // ZSTD: 28 B5 2F FD
    if bytes.len() >= 4
        && bytes[0] == 0x28
        && bytes[1] == 0xB5
        && bytes[2] == 0x2F
        && bytes[3] == 0xFD
    {
        return ".zst";
    }
    // PDF: %PDF-
    if bytes.len() >= 5 && &bytes[..5] == b"%PDF-" {
        return ".pdf";
    }
    // FLAC: fLaC
    if bytes.len() >= 4 && &bytes[..4] == b"fLaC" {
        return ".flac";
    }
    // OGG: OggS
    if bytes.len() >= 4 && &bytes[..4] == b"OggS" {
        return ".ogg";
    }
    // MP3: ID3 tag or MPEG audio frame sync
    if (bytes.len() >= 3 && &bytes[..3] == b"ID3")
        || (bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0 && (bytes[1] & 0x06) != 0)
    {
        return ".mp3";
    }

    ""
}

/// Resolves a clean, normalized, dot-prefixed lowercase file format extension (e.g. `".mkv"`,
/// `".mp4"`, `".jpg"`, `".zip"`, `".tar.gz"`) using strict priority:
/// 1. `filename` (preserving compound archive suffixes `.tar.gz`, `.tar.xz`, `.tar.bz2`, `.tar.zst`)
/// 2. `url` path component only (never host TLDs, query tokens, or fragments)
/// 3. `mime_type` canonical mapping (falling back to `".bin"` for `application/octet-stream`
///    only when `total_bytes > 0` and no other hint exists).
pub fn resolve_display_extension_with_size(
    filename: Option<&str>,
    url: &str,
    mime_type: Option<&str>,
    total_bytes: u64,
) -> String {
    // Priority 1: Explicit filename
    if let Some(raw_name) = filename {
        let trimmed = raw_name.trim();
        if !trimmed.is_empty() {
            let basename = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
            let ext = extract_validated_display_ext_from_segment(basename);
            if !ext.is_empty() {
                return ext;
            }
        }
    }

    // Priority 2: URL path component (stripping ?query and #fragment; never inspecting host TLDs)
    let trimmed_url = url.trim();
    if !trimmed_url.is_empty() {
        let path_segment_opt: Option<String> = if let Ok(parsed) = url::Url::parse(trimmed_url) {
            parsed
                .path_segments()
                .and_then(|segs| segs.filter(|s| !s.is_empty()).last().map(|s| s.to_string()))
        } else {
            // Handle scheme-less paths only when an explicit '/' path separator exists
            let no_frag = trimmed_url.split('#').next().unwrap_or(trimmed_url);
            let no_query = no_frag.split('?').next().unwrap_or(no_frag);
            let path_part = if let Some(rest) = no_query.strip_prefix("//") {
                rest.find('/').map(|idx| &rest[idx + 1..]).unwrap_or("")
            } else if no_query.contains('/') {
                no_query
            } else {
                ""
            };
            path_part
                .rsplit('/')
                .find(|s| !s.is_empty())
                .map(|s| s.to_string())
        };

        if let Some(segment) = path_segment_opt {
            let ext = extract_validated_display_ext_from_segment(&segment);
            if !ext.is_empty() {
                return ext;
            }
        }
    }

    // Priority 3: MIME type canonical mapping
    if let Some(raw_mime) = mime_type {
        let mapped = map_mime_to_extension(raw_mime);
        if !mapped.is_empty() {
            return mapped.to_string();
        }
        let clean_mime = raw_mime
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if clean_mime == "application/octet-stream" && total_bytes > 0 {
            return ".bin".to_string();
        }
    }

    String::new()
}

/// Resolves a normalized dot-prefixed lowercase file format extension (e.g. `".mkv"`, `".mp4"`,
/// `".jpg"`, `".zip"`, `".tar.gz"`) without a known byte size (so generic `application/octet-stream`
/// yields `""` unless filename or URL path provides a concrete extension).
pub fn resolve_display_extension(
    filename: Option<&str>,
    url: &str,
    mime_type: Option<&str>,
) -> String {
    resolve_display_extension_with_size(filename, url, mime_type, 0)
}

/// Returns true when a filename stem is a generic player/endpoint name (e.g. `get_video`,
/// `videoplayback`, `file`, `stream`, `play`, `watch`, `media`, `video`, `index`, `master`).
pub fn is_generic_media_endpoint_stem(seg: &str) -> bool {
    let lower = seg
        .split('#')
        .next()
        .unwrap_or(seg)
        .split('?')
        .next()
        .unwrap_or(seg)
        .trim()
        .to_ascii_lowercase();
    let stem = lower
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(&lower)
        .trim();
    matches!(
        stem,
        "" | "get_video"
            | "videoplayback"
            | "file"
            | "stream"
            | "play"
            | "watch"
            | "media"
            | "video"
            | "index"
            | "master"
            | "playlist"
            | "chunklist"
            | "manifest"
            | "embed"
            | "player"
            | "download"
            | "get"
            | "load"
            | "load_files"
            | "bin"
    )
}

fn contains_common_media_word(lower: &str) -> bool {
    const WORDS: &[&str] = &[
        "sec", "min", "hour", "clip", "part", "ep", "episode", "season", "vol", "ver",
        "video", "movie", "film", "trailer", "teaser", "preview", "sample", "promo",
        "short", "full", "hd", "fhd", "uhd", "4k", "8k", "1080p", "720p", "480p", "360p",
        "2160p", "1440p", "audio", "music", "song", "track", "live", "raw", "cut",
        "scene", "show", "rec", "cam", "vdo", "img", "pic", "doc", "file", "demo",
    ];
    lower
        .split(|c: char| c == '_' || c == '-')
        .filter(|tok| !tok.is_empty())
        .any(|tok| {
            let alpha_only: String = tok.chars().filter(|c| c.is_ascii_alphabetic()).collect();
            WORDS.contains(&tok) || (!alpha_only.is_empty() && WORDS.contains(&alpha_only.as_str()))
        })
}

/// Returns true when a stem (extension already stripped) looks like an obfuscated CDN token:
/// - Contains `~` (e.g. `3h3whyhkjh~qhN7eBn1wP`), OR
/// - Has at least two adjacent 8+ char alphanumeric chunks (`[a-zA-Z0-9]{8,}_[a-zA-Z0-9]{8,}` like `96b64gwydg_jzzdrj7it`), OR
/// - Is >= 16 chars and looks hex/base64-like with no common media/dictionary words.
/// Short readable names such as `5sec_1000_n`, `1min_1000`, or `trailer_1080p` return `false`.
pub fn is_obfuscated_media_stem(seg: &str) -> bool {
    let clean = seg
        .split('#')
        .next()
        .unwrap_or(seg)
        .split('?')
        .next()
        .unwrap_or(seg)
        .trim();
    if clean.is_empty() || clean.chars().any(char::is_whitespace) {
        return false;
    }
    if clean.contains('~') {
        return true;
    }
    let bytes = clean.as_bytes();
    let all_token_chars = bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if !all_token_chars {
        return false;
    }

    // Two or more adjacent >= 8 char pure alphanumeric chunks (e.g. `96b64gwydg_jzzdrj7it`).
    let chunks: Vec<&str> = clean.split('_').filter(|c| !c.is_empty()).collect();
    if chunks.len() >= 2 {
        for pair in chunks.windows(2) {
            let a_ok = pair[0].len() >= 8 && pair[0].bytes().all(|b| b.is_ascii_alphanumeric());
            let b_ok = pair[1].len() >= 8 && pair[1].bytes().all(|b| b.is_ascii_alphanumeric());
            if a_ok && b_ok {
                return true;
            }
        }
    }

    if bytes.len() < 16 {
        return false;
    }
    let lower = clean.to_ascii_lowercase();
    if contains_common_media_word(&lower) {
        return false;
    }
    let hex_only = bytes
        .iter()
        .all(|b| b.is_ascii_hexdigit() || matches!(b, b'_' | b'-'));
    if hex_only {
        return true;
    }
    let has_digit = bytes.iter().any(|b| b.is_ascii_digit());
    let has_lower = bytes.iter().any(|b| b.is_ascii_lowercase());
    let has_upper = bytes.iter().any(|b| b.is_ascii_uppercase());
    let vowel_count = bytes
        .iter()
        .filter(|b| matches!(b.to_ascii_lowercase(), b'a' | b'e' | b'i' | b'o' | b'u'))
        .count();
    let low_vowel_density = vowel_count * 4 <= bytes.len();
    // Base64/random hash-like: >= 16 chars combining mixed case or digit+alpha with low vowel density,
    // or very long (>= 24) random mixed alphanumeric token without common media words.
    (has_lower && has_upper && (has_digit || low_vowel_density))
        || (has_digit && (has_lower || has_upper) && low_vowel_density)
        || (has_digit && (has_lower || has_upper) && bytes.len() >= 24)
}

/// Returns true when a URL path segment looks like an obfuscated, extensionless CDN token
/// (e.g., `3h3whyhkjh~qhN7eBn1wP`, `96b64gwydg_jzzdrj7it`, or a 24+ char mixed-case/digit blob)
/// rather than a human-readable filename. Recognized media/archive extensions always return `false`.
pub fn is_obfuscated_token_segment(seg: &str) -> bool {
    let clean = seg
        .split('#')
        .next()
        .unwrap_or(seg)
        .split('?')
        .next()
        .unwrap_or(seg)
        .trim();
    if clean.is_empty() || clean.chars().any(char::is_whitespace) {
        return false;
    }
    if !extract_validated_display_ext_from_segment(clean).is_empty() {
        return false;
    }
    is_obfuscated_media_stem(clean)
}

/// Returns true when a filename (with or without extension) is a generic endpoint stem or
/// obfuscated CDN token (including `<host>_get_video.mp4` and `<host>_96b64gwydg_jzzdrj7it.mp4`).
pub fn is_generic_or_obfuscated_media_filename(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return true;
    }
    let ext = extract_validated_display_ext_from_segment(trimmed);
    let stem = if !ext.is_empty() && trimmed.len() > ext.len() {
        &trimmed[..trimmed.len() - ext.len()]
    } else {
        trimmed
    };
    if is_generic_media_endpoint_stem(stem) || is_obfuscated_media_stem(stem) {
        return true;
    }
    // Check `<domain.tld>_<generic_or_obfuscated>` forms produced by iframe fallback naming.
    if let Some((prefix, suffix)) = stem.split_once('_') {
        let prefix_is_host = prefix.contains('.')
            && !prefix.contains(' ')
            && prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
        if prefix_is_host
            && (is_generic_media_endpoint_stem(suffix) || is_obfuscated_media_stem(suffix))
        {
            return true;
        }
    }
    false
}

/// Strips a trailing site-name suffix (` - Site`, ` | Site`, ` – Site`, ` — Site`) when the
/// remaining title is at least 8 characters and the suffix is short (<= 32 chars, <= 4 words).
pub fn strip_trailing_site_name(title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    for sep in [" | ", " — ", " – ", " - "] {
        if let Some((head, tail)) = trimmed.rsplit_once(sep) {
            let head_t = head.trim();
            let tail_t = tail.trim();
            let head_chars = head_t.chars().count();
            let tail_chars = tail_t.chars().count();
            let tail_words = tail_t.split_whitespace().count();
            if head_chars >= 8 && (1..=32).contains(&tail_chars) && tail_words <= 4 {
                return head_t.to_string();
            }
        }
    }
    trimmed.to_string()
}

/// Returns a clean `<page_title>.<ext>` when `candidate_name` is generic or obfuscated and
/// `page_title` is meaningful (non-empty and not just a bare hostname).
pub fn resolve_preferred_media_filename(
    candidate_name: &str,
    page_title: Option<&str>,
    fallback_ext: &str,
) -> String {
    let raw_title = page_title
        .map(strip_trailing_site_name)
        .unwrap_or_default();
    let raw_title = raw_title.trim();
    let title_is_meaningful = !raw_title.is_empty() && {
        let lower = raw_title.to_ascii_lowercase();
        let stripped = lower.strip_prefix("www.").unwrap_or(&lower).trim_end_matches('/');
        let bare_host = !stripped.contains(' ')
            && stripped.contains('.')
            && !stripped.contains('/')
            && stripped
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'));
        !bare_host && !is_generic_media_endpoint_stem(raw_title) && !is_obfuscated_media_stem(raw_title)
    };
    if title_is_meaningful && is_generic_or_obfuscated_media_filename(candidate_name) {
        let existing_ext = extract_validated_display_ext_from_segment(candidate_name);
        let ext = if !existing_ext.is_empty() && !existing_ext.eq_ignore_ascii_case(".bin") {
            existing_ext
        } else {
            let norm = normalize_extension(fallback_ext);
            if norm.is_empty() {
                ".mp4".to_string()
            } else {
                norm
            }
        };
        let mut clean_title = crate::models::sanitize_download_filename(raw_title, 128);
        if clean_title.is_empty() {
            return candidate_name.to_string();
        }
        let lower_t = clean_title.to_ascii_lowercase();
        let lower_e = ext.to_ascii_lowercase();
        if !lower_t.ends_with(&lower_e) {
            clean_title.push_str(&ext);
        }
        return clean_title;
    }
    candidate_name.to_string()
}

/// Maps a normalized dot-prefixed lowercase file extension (e.g. `".mkv"`, `".jpg"`, `".zip"`)
/// to its canonical MIME type so generic `application/octet-stream` headers are upgraded once a
/// real file format is resolved from `Content-Disposition`, URL path, or magic bytes.
/// Returns `""` when no specific MIME type applies (e.g. `""` or `".bin"`).
pub fn extension_to_canonical_mime(ext: &str) -> &'static str {
    let norm = ext.trim().to_ascii_lowercase();
    let trimmed = norm.trim_start_matches('.');
    match trimmed {
        // Video
        "mkv" => "video/x-matroska",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "ts" => "video/mp2t",
        "flv" => "video/x-flv",
        "3gp" => "video/3gpp",
        "ogv" => "video/ogg",
        // Audio
        "m4a" => "audio/mp4",
        "mp3" => "audio/mpeg",
        "opus" => "audio/opus",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        // Image
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "tiff" | "tif" => "image/tiff",
        "heic" => "image/heic",
        "heif" => "image/heif",
        // Archives & packages
        "zip" => "application/zip",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        "gz" | "tar.gz" | "tgz" => "application/gzip",
        "bz2" | "tar.bz2" => "application/x-bzip2",
        "xz" | "tar.xz" => "application/x-xz",
        "zst" | "tar.zst" => "application/zstd",
        "tar" => "application/x-tar",
        "pdf" => "application/pdf",
        "apk" => "application/vnd.android.package-archive",
        "epub" => "application/epub+zip",
        "iso" => "application/x-iso9660-image",
        "torrent" => "application/x-bittorrent",
        "m3u8" => "application/vnd.apple.mpegurl",
        "mpd" => "application/dash+xml",
        // Documents
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "json" => "application/json",
        "csv" => "text/csv",
        "txt" => "text/plain",
        _ => "",
    }
}

/// Classifies whether a detected URL / filename / MIME combination represents a concrete
/// downloadable file for the Browser Download FAB badge.
pub fn is_downloadable_file_badge(extension: &str, mime_type: Option<&str>) -> bool {
    let clean_mime = mime_type
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if matches!(
        clean_mime.as_str(),
        "text/html"
            | "application/xhtml+xml"
            | "text/css"
            | "application/javascript"
            | "text/javascript"
    ) {
        return false;
    }

    if !extension.trim().is_empty() {
        return true;
    }

    clean_mime.starts_with("video/")
        || clean_mime.starts_with("audio/")
        || clean_mime.starts_with("image/")
        || matches!(
            clean_mime.as_str(),
            "application/octet-stream"
                | "application/pdf"
                | "application/zip"
                | "application/x-zip-compressed"
                | "application/x-7z-compressed"
                | "application/vnd.rar"
                | "application/x-rar-compressed"
                | "application/x-rar"
                | "application/gzip"
                | "application/x-gzip"
                | "application/x-bzip2"
                | "application/x-xz"
                | "application/zstd"
                | "application/x-zstd"
                | "application/x-tar"
                | "application/vnd.android.package-archive"
                | "application/epub+zip"
                | "application/x-iso9660-image"
                | "application/x-cd-image"
                | "application/x-bittorrent"
        )
}

/// Sanitizes a user-requested filename and strictly preserves `original_ext` so renaming
/// cannot corrupt or accidentally drop the file format extension (and never doubles `.mp4.mp4`).
pub fn enforce_preserved_extension(requested_name: &str, original_ext: &str) -> String {
    let norm_ext = normalize_extension(original_ext);

    let mut sanitized = String::with_capacity(requested_name.len());
    let mut prev_space = false;
    for ch in requested_name.chars() {
        if ch == '\0' || ch.is_control() {
            continue;
        }
        let mapped = match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_whitespace() => ' ',
            c => c,
        };
        if mapped == ' ' {
            if !prev_space {
                sanitized.push(' ');
                prev_space = true;
            }
        } else {
            sanitized.push(mapped);
            prev_space = false;
        }
    }

    let trimmed = sanitized
        .trim()
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .to_string();

    let has_norm_ext = !norm_ext.is_empty()
        && trimmed.to_ascii_lowercase().ends_with(&norm_ext)
        && trimmed.len() > norm_ext.len();
    let stem_input = if has_norm_ext {
        let cut = trimmed.len() - norm_ext.len();
        if trimmed.is_char_boundary(cut) {
            &trimmed[..cut]
        } else {
            trimmed.as_str()
        }
    } else {
        trimmed.as_str()
    };

    // Split `(base_title, quality_tag)` BEFORE UTF-8 byte truncation so multi-byte titles
    // (e.g. Devanagari/CJK/Cyrillic) never slice off `_1080p` / `_2160p60` / `_direct`.
    let (raw_base, quality_tag) = crate::models::split_trailing_quality_suffix(stem_input);

    // Reserve 16 bytes inside Linux/Android NAME_MAX (255) for ` (99)` + `.mux.tmp`.
    let max_base_bytes = 239usize
        .saturating_sub(norm_ext.len())
        .saturating_sub(quality_tag.len())
        .max(16);
    let truncated_base = if raw_base.len() <= max_base_bytes {
        raw_base.trim_end_matches(|c: char| c == '.' || c.is_whitespace())
    } else {
        let mut end = max_base_bytes.min(raw_base.len());
        while end > 0 && !raw_base.is_char_boundary(end) {
            end -= 1;
        }
        raw_base[..end].trim_end_matches(|c: char| c == '.' || c.is_whitespace() || c == '-')
    };

    let mut safe_stem = String::with_capacity(truncated_base.len() + quality_tag.len());
    if !truncated_base.is_empty() {
        safe_stem.push_str(truncated_base);
    }
    if !quality_tag.is_empty() {
        if safe_stem.is_empty() {
            safe_stem.push_str(quality_tag.trim_start_matches('_'));
        } else {
            safe_stem.push_str(quality_tag);
        }
    }
    if safe_stem.is_empty() {
        safe_stem.push_str("download");
    }

    if norm_ext.is_empty() {
        safe_stem
    } else {
        format!("{safe_stem}{norm_ext}")
    }
}

// ============================================================================
// SQLite WAL Persistence Layer (Strict Foreign-Key-Safe UPSERTs)
// ============================================================================

const SQL_UPSERT_DOWNLOAD_TASK: &str = "INSERT INTO download_tasks (
    id, name, url, final_path, protocol, status, total_bytes, downloaded_bytes,
    speed_bps, duration_secs, created_at_epoch, completed_at_epoch, max_connections,
    supports_range, custom_headers_json, expected_checksum, expected_checksum_algo,
    computed_checksums_json, piece_manifest_json, files_json, error_message,
    integrity_json, post_checksum_report_json, pending_mux_json,
    internal_hidden, parent_task_id, child_task_id, storage_path, youtube_video_id
) VALUES (
    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
    ?9, ?10, ?11, ?12, ?13,
    ?14, ?15, ?16, ?17,
    ?18, ?19, ?20, ?21, ?22, ?23, ?24,
    ?25, ?26, ?27, ?28, ?29
)
ON CONFLICT(id) DO UPDATE SET
    name = excluded.name,
    url = excluded.url,
    final_path = excluded.final_path,
    protocol = excluded.protocol,
    status = excluded.status,
    total_bytes = excluded.total_bytes,
    downloaded_bytes = excluded.downloaded_bytes,
    speed_bps = excluded.speed_bps,
    duration_secs = excluded.duration_secs,
    completed_at_epoch = excluded.completed_at_epoch,
    max_connections = excluded.max_connections,
    supports_range = excluded.supports_range,
    custom_headers_json = excluded.custom_headers_json,
    expected_checksum = excluded.expected_checksum,
    expected_checksum_algo = excluded.expected_checksum_algo,
    computed_checksums_json = excluded.computed_checksums_json,
    piece_manifest_json = excluded.piece_manifest_json,
    files_json = excluded.files_json,
    error_message = excluded.error_message,
    integrity_json = excluded.integrity_json,
    post_checksum_report_json = excluded.post_checksum_report_json,
    pending_mux_json = excluded.pending_mux_json,
    internal_hidden = excluded.internal_hidden,
    parent_task_id = excluded.parent_task_id,
    child_task_id = excluded.child_task_id,
    storage_path = excluded.storage_path,
    youtube_video_id = COALESCE(excluded.youtube_video_id, download_tasks.youtube_video_id)";

const SQL_UPSERT_SEGMENT: &str = "INSERT INTO download_segments (
    task_id, connection_index, start_byte, end_byte, downloaded_bytes,
    speed_bps, status, retry_count, last_error
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
ON CONFLICT(task_id, connection_index) DO UPDATE SET
    start_byte = excluded.start_byte,
    end_byte = excluded.end_byte,
    downloaded_bytes = excluded.downloaded_bytes,
    speed_bps = excluded.speed_bps,
    status = excluded.status,
    retry_count = excluded.retry_count,
    last_error = excluded.last_error";

pub struct StorageDb {
    conn: Mutex<Connection>,
}

impl StorageDb {
    pub fn open(db_or_dir_path: &Path) -> Result<Self, StorageError> {
        let db_path = if db_or_dir_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|ext| matches!(ext.to_ascii_lowercase().as_str(), "db" | "sqlite" | "sqlite3"))
            .unwrap_or(false)
        {
            if let Some(parent) = db_or_dir_path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            db_or_dir_path.to_path_buf()
        } else {
            std::fs::create_dir_all(db_or_dir_path)?;
            db_or_dir_path.join("oneforall_state.db")
        };
        let conn = Connection::open(db_path)?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -4000;
             PRAGMA mmap_size = 33554432;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;

             CREATE TABLE IF NOT EXISTS app_settings (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 settings_json TEXT NOT NULL,
                 updated_at_epoch INTEGER NOT NULL
             );

             CREATE TABLE IF NOT EXISTS download_tasks (
                 id TEXT PRIMARY KEY NOT NULL,
                 name TEXT NOT NULL,
                 url TEXT NOT NULL,
                 final_path TEXT NOT NULL,
                 protocol TEXT NOT NULL,
                 status TEXT NOT NULL,
                 total_bytes INTEGER NOT NULL DEFAULT 0,
                 downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                 speed_bps INTEGER NOT NULL DEFAULT 0,
                 duration_secs INTEGER NOT NULL DEFAULT 0,
                 created_at_epoch INTEGER NOT NULL,
                 completed_at_epoch INTEGER,
                 max_connections INTEGER NOT NULL DEFAULT 16,
                 supports_range INTEGER NOT NULL DEFAULT 0,
                 custom_headers_json TEXT NOT NULL DEFAULT '{}',
                 expected_checksum TEXT,
                 expected_checksum_algo TEXT NOT NULL DEFAULT '\"none\"',
                 computed_checksums_json TEXT NOT NULL DEFAULT '{}',
                 piece_manifest_json TEXT,
                 files_json TEXT NOT NULL DEFAULT '[]',
                 error_message TEXT
             );

             CREATE TABLE IF NOT EXISTS download_segments (
                 task_id TEXT NOT NULL,
                 connection_index INTEGER NOT NULL,
                 start_byte INTEGER NOT NULL,
                 end_byte INTEGER NOT NULL,
                 downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                 speed_bps INTEGER NOT NULL DEFAULT 0,
                 status TEXT NOT NULL,
                 retry_count INTEGER NOT NULL DEFAULT 0,
                 last_error TEXT,
                 PRIMARY KEY (task_id, connection_index),
                 FOREIGN KEY (task_id) REFERENCES download_tasks(id) ON DELETE CASCADE
             );

             CREATE TABLE IF NOT EXISTS adblock_whitelist (
                 domain TEXT PRIMARY KEY NOT NULL
             );

             CREATE TABLE IF NOT EXISTS custom_user_agents (
                 id TEXT PRIMARY KEY NOT NULL,
                 name TEXT NOT NULL,
                 value TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS browser_favorites (
                 id TEXT PRIMARY KEY NOT NULL,
                 title TEXT NOT NULL,
                 url TEXT NOT NULL,
                 favicon_path TEXT,
                 created_at_epoch INTEGER NOT NULL
             );

             CREATE TABLE IF NOT EXISTS tracker_subscriptions (
                 id TEXT PRIMARY KEY NOT NULL,
                 name TEXT NOT NULL,
                 url TEXT NOT NULL,
                 enabled INTEGER NOT NULL DEFAULT 1,
                 last_updated_epoch INTEGER NOT NULL DEFAULT 0,
                 tracker_count INTEGER NOT NULL DEFAULT 0
             );

             CREATE TABLE IF NOT EXISTS custom_trackers (
                 url TEXT PRIMARY KEY NOT NULL
             );

             CREATE TABLE IF NOT EXISTS ytdlp_unsupported_hosts (
                 host TEXT PRIMARY KEY NOT NULL,
                 expires_at INTEGER NOT NULL
             );",
        )?;

        // Additive non-destructive schema migrations for integrity telemetry, post-checksum,
        // muxing, and single-logical-task adaptive parent/child linkage
        let _ = conn.execute(
            "ALTER TABLE download_tasks ADD COLUMN integrity_json TEXT NOT NULL DEFAULT '{}'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE download_tasks ADD COLUMN post_checksum_report_json TEXT",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE download_tasks ADD COLUMN pending_mux_json TEXT",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE download_tasks ADD COLUMN internal_hidden INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE download_tasks ADD COLUMN parent_task_id TEXT",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE download_tasks ADD COLUMN child_task_id TEXT",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE download_tasks ADD COLUMN storage_path TEXT",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE download_tasks ADD COLUMN youtube_video_id TEXT",
            [],
        );

        // On process startup, cleanly pause any leftover active tasks from a previous killed
        // process so they can never auto-resurrect in the background or stay stuck "downloading".
        let _ = conn.execute(
            "UPDATE download_tasks
             SET status = '\"paused\"', speed_bps = 0
             WHERE status IN ('\"downloading\"', '\"verifying\"', '\"queued\"', '\"muxing\"')",
            [],
        );

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn load_settings(&self) -> Result<AppSettings, StorageError> {
        let conn = self.conn.lock();
        let raw: Option<String> = conn
            .query_row(
                "SELECT settings_json FROM app_settings WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;

        let mut settings = match raw {
            Some(json) => serde_json::from_str::<AppSettings>(&json).unwrap_or_default(),
            None => AppSettings::default(),
        };

        // Reconcile normalized companion tables when populated
        let mut wl_stmt = conn.prepare("SELECT domain FROM adblock_whitelist ORDER BY domain")?;
        let wl_rows: Vec<String> = wl_stmt
            .query_map([], |r| r.get(0))?
            .filter_map(Result::ok)
            .collect();
        if !wl_rows.is_empty() {
            settings.adblock_disabled_domains = wl_rows;
        }

        let mut ua_stmt =
            conn.prepare("SELECT id, name, value FROM custom_user_agents ORDER BY name")?;
        let ua_rows: Vec<CustomUserAgent> = ua_stmt
            .query_map([], |r| {
                Ok(CustomUserAgent {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    value: r.get(2)?,
                })
            })?
            .filter_map(Result::ok)
            .collect();
        if !ua_rows.is_empty() {
            settings.custom_user_agents = ua_rows;
        }

        let mut fav_stmt = conn.prepare(
            "SELECT id, title, url, favicon_path, created_at_epoch FROM browser_favorites ORDER BY created_at_epoch DESC",
        )?;
        let fav_rows: Vec<BrowserFavorite> = fav_stmt
            .query_map([], |r| {
                Ok(BrowserFavorite {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    url: r.get(2)?,
                    favicon_path: r.get(3)?,
                    created_at_epoch: r.get::<_, i64>(4)? as u64,
                })
            })?
            .filter_map(Result::ok)
            .collect();
        if !fav_rows.is_empty() {
            settings.favorites = fav_rows;
        }

        let mut tr_stmt = conn.prepare(
            "SELECT id, name, url, enabled, last_updated_epoch, tracker_count FROM tracker_subscriptions ORDER BY name",
        )?;
        let tr_rows: Vec<TrackerSubscription> = tr_stmt
            .query_map([], |r| {
                Ok(TrackerSubscription {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    url: r.get(2)?,
                    enabled: r.get::<_, i64>(3)? != 0,
                    last_updated_epoch: r.get::<_, i64>(4)? as u64,
                    tracker_count: r.get::<_, i64>(5)? as u32,
                })
            })?
            .filter_map(Result::ok)
            .collect();
        if !tr_rows.is_empty() {
            settings.torrent_tracker_subscriptions = tr_rows;
        }

        let mut ct_stmt = conn.prepare("SELECT url FROM custom_trackers ORDER BY url")?;
        let ct_rows: Vec<String> = ct_stmt
            .query_map([], |r| r.get(0))?
            .filter_map(Result::ok)
            .collect();
        if !ct_rows.is_empty() {
            settings.custom_trackers = ct_rows;
        }

        let migrated_ua = settings.sanitize_and_report_ua_migration();
        if migrated_ua {
            if let Ok(json) = serde_json::to_string(&settings) {
                let now = now_epoch_secs() as i64;
                let _ = conn.execute(
                    "UPDATE app_settings SET settings_json = ?1, updated_at_epoch = ?2 WHERE id = 1",
                    params![json, now],
                );
            }
        }
        Ok(settings)
    }

    pub fn save_settings(&self, settings: &AppSettings) -> Result<(), StorageError> {
        let mut sanitized = settings.clone();
        sanitized.sanitize();
        let json = serde_json::to_string(&sanitized)?;
        let now = now_epoch_secs() as i64;

        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;

        tx.execute(
            "INSERT INTO app_settings (id, settings_json, updated_at_epoch)
             VALUES (1, ?1, ?2)
             ON CONFLICT(id) DO UPDATE SET settings_json = excluded.settings_json, updated_at_epoch = excluded.updated_at_epoch",
            params![json, now],
        )?;

        tx.execute("DELETE FROM adblock_whitelist", [])?;
        for domain in &sanitized.adblock_disabled_domains {
            tx.execute(
                "INSERT OR IGNORE INTO adblock_whitelist (domain) VALUES (?1)",
                params![domain],
            )?;
        }

        tx.execute("DELETE FROM custom_user_agents", [])?;
        for ua in &sanitized.custom_user_agents {
            tx.execute(
                "INSERT INTO custom_user_agents (id, name, value) VALUES (?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET name = excluded.name, value = excluded.value",
                params![ua.id, ua.name, ua.value],
            )?;
        }

        tx.execute("DELETE FROM browser_favorites", [])?;
        for fav in &sanitized.favorites {
            tx.execute(
                "INSERT INTO browser_favorites (id, title, url, favicon_path, created_at_epoch)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(id) DO UPDATE SET
                    title = excluded.title,
                    url = excluded.url,
                    favicon_path = excluded.favicon_path,
                    created_at_epoch = excluded.created_at_epoch",
                params![
                    fav.id,
                    fav.title,
                    fav.url,
                    fav.favicon_path,
                    fav.created_at_epoch as i64
                ],
            )?;
        }

        tx.execute("DELETE FROM tracker_subscriptions", [])?;
        for sub in &sanitized.torrent_tracker_subscriptions {
            tx.execute(
                "INSERT INTO tracker_subscriptions (id, name, url, enabled, last_updated_epoch, tracker_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    url = excluded.url,
                    enabled = excluded.enabled,
                    last_updated_epoch = excluded.last_updated_epoch,
                    tracker_count = excluded.tracker_count",
                params![
                    sub.id,
                    sub.name,
                    sub.url,
                    if sub.enabled { 1 } else { 0 },
                    sub.last_updated_epoch as i64,
                    sub.tracker_count as i64
                ],
            )?;
        }

        tx.execute("DELETE FROM custom_trackers", [])?;
        for tracker in &sanitized.custom_trackers {
            tx.execute(
                "INSERT OR IGNORE INTO custom_trackers (url) VALUES (?1)",
                params![tracker],
            )?;
        }

        tx.commit()?;
        Ok(())
    }

    fn write_task_and_segments_in_tx(
        tx: &rusqlite::Transaction<'_>,
        task: &DownloadTask,
    ) -> Result<(), StorageError> {
        let protocol_json = serde_json::to_string(&task.protocol)?;
        let status_json = serde_json::to_string(&task.status)?;
        let headers_json = serde_json::to_string(&task.custom_headers)?;
        let expected_algo_json = serde_json::to_string(&task.expected_checksum_algo)?;
        let computed_json = serde_json::to_string(&task.computed_checksums)?;
        let manifest_json = match &task.piece_manifest {
            Some(m) => Some(serde_json::to_string(m)?),
            None => None,
        };
        let integrity_json = serde_json::to_string(&task.integrity)?;
        let post_report_json = match &task.post_checksum_report {
            Some(rep) => Some(serde_json::to_string(rep)?),
            None => None,
        };
        let pending_mux_json = match &task.pending_mux {
            Some(mux) => Some(serde_json::to_string(mux)?),
            None => None,
        };
        let files_json = serde_json::to_string(&task.files)?;

        {
            let mut task_stmt = tx.prepare_cached(SQL_UPSERT_DOWNLOAD_TASK)?;
            task_stmt.execute(params![
                task.id,
                task.name,
                task.url,
                task.final_path,
                protocol_json,
                status_json,
                task.total_bytes as i64,
                task.downloaded_bytes as i64,
                task.speed_bps as i64,
                task.duration_secs as i64,
                task.created_at_epoch as i64,
                task.completed_at_epoch.map(|v| v as i64),
                task.max_connections as i64,
                if task.supports_range { 1 } else { 0 },
                headers_json,
                task.expected_checksum,
                expected_algo_json,
                computed_json,
                manifest_json,
                files_json,
                task.error_message,
                integrity_json,
                post_report_json,
                pending_mux_json,
                if task.internal_hidden { 1 } else { 0 },
                task.parent_task_id,
                task.child_task_id,
                task.storage_path,
                task.youtube_video_id,
            ])?;
        }

        if task.segments.is_empty() {
            let mut del_stmt =
                tx.prepare_cached("DELETE FROM download_segments WHERE task_id = ?1")?;
            del_stmt.execute(params![task.id])?;
        } else {
            let mut seg_stmt = tx.prepare_cached(SQL_UPSERT_SEGMENT)?;
            let mut max_conn_idx: i64 = -1;
            for seg in &task.segments {
                let idx_i64 = seg.connection_index as i64;
                if idx_i64 > max_conn_idx {
                    max_conn_idx = idx_i64;
                }
                let seg_status = serde_json::to_string(&seg.status)?;
                seg_stmt.execute(params![
                    task.id,
                    idx_i64,
                    seg.start_byte as i64,
                    seg.end_byte as i64,
                    seg.downloaded_bytes as i64,
                    seg.speed_bps as i64,
                    seg_status,
                    seg.retry_count as i64,
                    seg.last_error,
                ])?;
            }
            let mut prune_stmt = tx.prepare_cached(
                "DELETE FROM download_segments WHERE task_id = ?1 AND connection_index > ?2",
            )?;
            prune_stmt.execute(params![task.id, max_conn_idx])?;
        }

        Ok(())
    }

    /// True SQLite UPSERT (`ON CONFLICT(id) DO UPDATE`) that inserts a new parent task row or
    /// updates it in place without EVER deleting/recreating the parent row (preserving FKs).
    pub fn upsert_task(&self, task: &DownloadTask) -> Result<(), StorageError> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::write_task_and_segments_in_tx(&tx, task)?;
        tx.commit()?;
        Ok(())
    }

    /// Background-safe UPSERT: verifies the parent row still exists inside the transaction
    /// before updating so a user-deleted task is never resurrected and FKs never fail.
    /// Returns `Ok(false)` silently if the task was already deleted.
    pub fn update_existing_task(&self, task: &DownloadTask) -> Result<bool, StorageError> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let parent_exists: bool = {
            let mut exists_stmt =
                tx.prepare_cached("SELECT 1 FROM download_tasks WHERE id = ?1")?;
            exists_stmt
                .query_row(params![task.id], |_| Ok(()))
                .optional()?
                .is_some()
        };
        if !parent_exists {
            return Ok(false);
        }
        Self::write_task_and_segments_in_tx(&tx, task)?;
        tx.commit()?;
        Ok(true)
    }

    /// Returns `true` if the task row is missing from SQLite OR its persisted status is already
    /// terminal (`Failed`, `Completed`, or `Paused`). Used to prevent cancelled/failed tasks from
    /// ever resurrecting after async sleep/retry boundaries.
    pub fn is_task_terminal_or_missing(&self, task_id: &str) -> bool {
        let conn = self.conn.lock();
        let Ok(mut stmt) = conn.prepare_cached("SELECT status FROM download_tasks WHERE id = ?1")
        else {
            return false;
        };
        let status_res: Result<Option<String>, _> = stmt
            .query_row(params![task_id], |row| row.get::<_, String>(0))
            .optional();
        match status_res {
            Ok(None) => true,
            Ok(Some(raw)) => match serde_json::from_str::<DownloadStatus>(&raw) {
                Ok(DownloadStatus::Failed | DownloadStatus::Completed | DownloadStatus::Paused) => {
                    true
                }
                _ => false,
            },
            Err(_) => false,
        }
    }

    /// Batched 1.5-second transactional checkpoint persisting exact segment byte offsets in a
    /// single SQLite IMMEDIATE transaction. Verifies the parent task row exists first so
    /// concurrent user deletion NEVER triggers `FOREIGN KEY constraint failed`.
    /// Returns `Ok(true)` if persisted, or `Ok(false)` if the task was deleted.
    pub fn save_segments_checkpoint(
        &self,
        task_id: &str,
        downloaded_bytes: u64,
        speed_bps: u64,
        duration_secs: u64,
        segments: &[SegmentProgress],
    ) -> Result<bool, StorageError> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let parent_exists: bool = {
            let mut exists_stmt =
                tx.prepare_cached("SELECT 1 FROM download_tasks WHERE id = ?1")?;
            exists_stmt
                .query_row(params![task_id], |_| Ok(()))
                .optional()?
                .is_some()
        };
        if !parent_exists {
            return Ok(false);
        }

        {
            let mut task_stmt = tx.prepare_cached(
                "UPDATE download_tasks
                 SET downloaded_bytes = ?1, speed_bps = ?2, duration_secs = ?3
                 WHERE id = ?4",
            )?;
            task_stmt.execute(params![
                downloaded_bytes as i64,
                speed_bps as i64,
                duration_secs as i64,
                task_id
            ])?;
        }

        if !segments.is_empty() {
            let mut seg_stmt = tx.prepare_cached(SQL_UPSERT_SEGMENT)?;
            for seg in segments {
                let seg_status = serde_json::to_string(&seg.status)?;
                seg_stmt.execute(params![
                    task_id,
                    seg.connection_index as i64,
                    seg.start_byte as i64,
                    seg.end_byte as i64,
                    seg.downloaded_bytes as i64,
                    seg.speed_bps as i64,
                    seg_status,
                    seg.retry_count as i64,
                    seg.last_error,
                ])?;
            }
        }

        tx.commit()?;
        Ok(true)
    }

    /// Replaces expired download URL/headers while preserving all segment offsets and disk bytes.
    pub fn update_task_url(
        &self,
        task_id: &str,
        new_url: &str,
        new_headers: Option<&HashMap<String, String>>,
    ) -> Result<(), StorageError> {
        let conn = self.conn.lock();
        if let Some(headers) = new_headers {
            let headers_json = serde_json::to_string(headers)?;
            conn.execute(
                "UPDATE download_tasks
                 SET url = ?1, custom_headers_json = ?2, error_message = NULL
                 WHERE id = ?3",
                params![new_url, headers_json, task_id],
            )?;
        } else {
            conn.execute(
                "UPDATE download_tasks
                 SET url = ?1, error_message = NULL
                 WHERE id = ?2",
                params![new_url, task_id],
            )?;
        }
        Ok(())
    }

    pub fn delete_task(&self, task_id: &str) -> Result<(), StorageError> {
        let conn = self.conn.lock();
        conn.execute("DELETE FROM download_tasks WHERE id = ?1", params![task_id])?;
        Ok(())
    }

    /// Looks up the paired hidden audio child task ID for an adaptive parent row in SQLite.
    pub fn find_child_task_id(&self, parent_id: &str) -> Option<String> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT id FROM download_tasks WHERE parent_task_id = ?1 ORDER BY created_at_epoch DESC LIMIT 1",
            params![parent_id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn load_all_tasks(&self) -> Result<Vec<DownloadTask>, StorageError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT
                id, name, url, final_path, protocol, status, total_bytes, downloaded_bytes,
                speed_bps, duration_secs, created_at_epoch, completed_at_epoch, max_connections,
                supports_range, custom_headers_json, expected_checksum, expected_checksum_algo,
                computed_checksums_json, piece_manifest_json, files_json, error_message,
                integrity_json, post_checksum_report_json, pending_mux_json,
                internal_hidden, parent_task_id, child_task_id, storage_path, youtube_video_id
             FROM download_tasks
             ORDER BY created_at_epoch DESC",
        )?;

        let task_rows = stmt.query_map([], |r| {
            let protocol_str: String = r.get(4)?;
            let status_str: String = r.get(5)?;
            let headers_str: String = r.get(14)?;
            let expected_algo_str: String = r.get(16)?;
            let computed_str: String = r.get(17)?;
            let manifest_opt: Option<String> = r.get(18)?;
            let files_str: String = r.get(19)?;
            let integrity_str: String = r.get::<_, Option<String>>(21)?.unwrap_or_default();
            let post_report_opt: Option<String> = r.get(22)?;
            let pending_mux_opt: Option<String> = r.get(23)?;
            let internal_hidden = r.get::<_, Option<i64>>(24)?.unwrap_or(0) != 0;
            let parent_task_id: Option<String> = r.get(25)?;
            let child_task_id: Option<String> = r.get(26)?;
            let storage_path: Option<String> = r.get(27)?;
            let youtube_video_id: Option<String> = r.get(28)?;

                let max_conns = (r.get::<_, i64>(12)?.clamp(1, 32)) as u8;
                Ok(DownloadTask {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    url: r.get(2)?,
                    final_path: r.get(3)?,
                    protocol: serde_json::from_str(&protocol_str).unwrap_or(DownloadProtocol::Http),
                    status: match serde_json::from_str(&status_str).unwrap_or(DownloadStatus::Paused) {
                        // Any task active before process termination resumes cleanly from Paused
                        DownloadStatus::Downloading | DownloadStatus::Verifying => {
                            DownloadStatus::Paused
                        }
                        other => other,
                    },
                    total_bytes: r.get::<_, i64>(6)?.max(0) as u64,
                    downloaded_bytes: r.get::<_, i64>(7)?.max(0) as u64,
                    speed_bps: 0,
                    eta_seconds: None,
                    duration_secs: r.get::<_, i64>(9)?.max(0) as u64,
                    created_at_epoch: r.get::<_, i64>(10)?.max(0) as u64,
                    completed_at_epoch: r.get::<_, Option<i64>>(11)?.map(|v| v.max(0) as u64),
                    max_connections: max_conns,
                    supports_range: r.get::<_, i64>(13)? != 0,
                    custom_headers: serde_json::from_str(&headers_str).unwrap_or_default(),
                    expected_checksum: r.get(15)?,
                    expected_checksum_algo: serde_json::from_str(&expected_algo_str)
                        .unwrap_or(ChecksumAlgorithm::None),
                    computed_checksums: serde_json::from_str(&computed_str).unwrap_or_default(),
                    piece_manifest: manifest_opt
                        .and_then(|s| serde_json::from_str::<PieceHashManifest>(&s).ok()),
                    integrity: serde_json::from_str::<IntegrityTelemetry>(&integrity_str)
                        .unwrap_or_default(),
                    post_checksum_report: post_report_opt
                        .and_then(|s| serde_json::from_str::<PostChecksumReport>(&s).ok()),
                    pending_mux: pending_mux_opt
                        .and_then(|s| serde_json::from_str::<PendingMux>(&s).ok()),
                    files: serde_json::from_str::<Vec<TaskFileEntry>>(&files_str).unwrap_or_default(),
                    segments: Vec::new(),
                    error_message: r.get(20)?,
                    internal_hidden,
                    parent_task_id,
                    child_task_id,
                    storage_path,
                    youtube_video_id,
                    active_connections: 0,
                    target_connections: u16::from(max_conns),
                    avg_speed_bps: 0,
                    speed_history_bps: Vec::new(),
                })
            })?;

        let mut tasks = Vec::new();
        for row in task_rows {
            if let Ok(mut task) = row {
                let mut seg_stmt = conn.prepare(
                    "SELECT connection_index, start_byte, end_byte, downloaded_bytes, speed_bps,
                            status, retry_count, last_error
                     FROM download_segments
                     WHERE task_id = ?1
                     ORDER BY connection_index ASC",
                )?;
                let segs: Vec<SegmentProgress> = seg_stmt
                    .query_map(params![task.id], |sr| {
                        let st_str: String = sr.get(5)?;
                        let parsed_status =
                            serde_json::from_str(&st_str).unwrap_or(SegmentStatus::Idle);
                        let start_byte = sr.get::<_, i64>(1)?.max(0) as u64;
                        let end_byte = sr.get::<_, i64>(2)?.max(0) as u64;
                        let downloaded_bytes = sr.get::<_, i64>(3)?.max(0) as u64;
                        Ok(SegmentProgress {
                            connection_index: sr.get::<_, i64>(0)?.clamp(0, 31) as u8,
                            start_byte,
                            end_byte,
                            downloaded_bytes,
                            speed_bps: 0,
                            status: if parsed_status == SegmentStatus::Completed {
                                SegmentStatus::Completed
                            } else {
                                SegmentStatus::Idle
                            },
                            retry_count: sr.get::<_, i64>(6)?.max(0) as u32,
                            last_error: sr.get(7)?,
                            current_byte: start_byte.saturating_add(downloaded_bytes),
                            cumulative_downloaded_bytes: downloaded_bytes,
                        })
                    })?
                    .filter_map(Result::ok)
                    .collect();
                task.segments = segs;
                tasks.push(task);
            }
        }

        Ok(tasks)
    }

    /// Fast count of user-visible download tasks for the batched background Settings snapshot.
    pub fn count_visible_tasks(&self) -> u64 {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT COUNT(*) FROM download_tasks WHERE internal_hidden = 0",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|n| n.max(0) as u64)
        .unwrap_or(0)
    }

    pub fn set_adblock_domain_disabled(
        &self,
        domain: &str,
        disabled: bool,
    ) -> Result<Vec<String>, StorageError> {
        let normalized = domain.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return Err(StorageError::InvalidArgument("Empty domain".into()));
        }
        let mut settings = self.load_settings()?;
        if disabled {
            if !settings.adblock_disabled_domains.contains(&normalized) {
                settings.adblock_disabled_domains.push(normalized);
            }
        } else {
            settings
                .adblock_disabled_domains
                .retain(|d| d != &normalized);
        }
        self.save_settings(&settings)?;
        Ok(settings.adblock_disabled_domains)
    }

    /// Loads non-expired `yt-dlp` unsupported apex domains and prunes expired rows.
    pub fn load_ytdlp_unsupported_hosts(&self) -> Result<Vec<(String, u64)>, StorageError> {
        let conn = self.conn.lock();
        let now = now_epoch_secs() as i64;
        let _ = conn.execute(
            "DELETE FROM ytdlp_unsupported_hosts WHERE expires_at <= ?1",
            params![now],
        );
        let mut stmt = conn.prepare(
            "SELECT host, expires_at FROM ytdlp_unsupported_hosts WHERE expires_at > ?1",
        )?;
        let rows = stmt
            .query_map(params![now], |row| {
                let host: String = row.get(0)?;
                let expires_at: i64 = row.get(1)?;
                Ok((host.trim().to_ascii_lowercase(), expires_at.max(0) as u64))
            })?
            .filter_map(Result::ok)
            .filter(|(host, _)| !host.is_empty())
            .collect();
        Ok(rows)
    }

    /// Persists an apex domain where `yt-dlp` reported `Unsupported URL` with an epoch expiry.
    pub fn upsert_ytdlp_unsupported_host(
        &self,
        host: &str,
        expires_at_epoch: u64,
    ) -> Result<(), StorageError> {
        let normalized = host.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO ytdlp_unsupported_hosts (host, expires_at) VALUES (?1, ?2)
             ON CONFLICT(host) DO UPDATE SET expires_at = excluded.expires_at",
            params![normalized, expires_at_epoch as i64],
        )?;
        Ok(())
    }
}
