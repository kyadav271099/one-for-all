use std::ffi::{c_char, c_double, c_int, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use log::{info, warn};

/// Progress callback ABI matching `OfaFfmpegProgressFn` in `app/src/main/cpp/ffmpeg_engine.h`.
pub type OfaFfmpegProgressFn = unsafe extern "C" fn(
    user_data: *mut c_void,
    progress_0_to_1: c_double,
    muxed_us: i64,
    total_us: i64,
);

/// Lock-free cancellation callback ABI matching `OfaFfmpegCancelCheckFn` in `ffmpeg_engine.h`.
pub type OfaFfmpegCancelCheckFn = unsafe extern "C" fn(user_data: *mut c_void) -> c_int;

/// Byte-for-byte `#[repr(C)]` match with `struct OfaFfmpegResult` in `ffmpeg_engine.h`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct OfaFfmpegResult {
    pub status_code: i32,
    pub output_bytes: i64,
    pub video_duration_us: i64,
    pub audio_duration_us: i64,
    pub elapsed_ms: i64,
    pub video_packets: u32,
    pub audio_packets: u32,
    pub path_mode: [c_char; 64],
    pub error_msg: [c_char; 256],
}

impl Default for OfaFfmpegResult {
    fn default() -> Self {
        Self {
            status_code: 0,
            output_bytes: 0,
            video_duration_us: 0,
            audio_duration_us: 0,
            elapsed_ms: 0,
            video_packets: 0,
            audio_packets: 0,
            path_mode: [0; 64],
            error_msg: [0; 256],
        }
    }
}

type FnVersionInfo = unsafe extern "C" fn(out_buf: *mut c_char, out_cap: usize) -> i32;

type FnMuxAdaptive = unsafe extern "C" fn(
    video_path: *const c_char,
    audio_path: *const c_char,
    output_path: *const c_char,
    title_utf8: *const c_char,
    enable_faststart: i32,
    progress_cb: Option<OfaFfmpegProgressFn>,
    cancel_cb: Option<OfaFfmpegCancelCheckFn>,
    user_data: *mut c_void,
    out_result: *mut OfaFfmpegResult,
) -> i32;

type FnRemuxFile = unsafe extern "C" fn(
    input_path: *const c_char,
    output_path: *const c_char,
    enable_faststart: i32,
    progress_cb: Option<OfaFfmpegProgressFn>,
    cancel_cb: Option<OfaFfmpegCancelCheckFn>,
    user_data: *mut c_void,
    out_result: *mut OfaFfmpegResult,
) -> i32;

type FnConcatRemux = unsafe extern "C" fn(
    segment_paths: *const *const c_char,
    segment_count: usize,
    init_segment_path: *const c_char,
    output_path: *const c_char,
    enable_faststart: i32,
    progress_cb: Option<OfaFfmpegProgressFn>,
    cancel_cb: Option<OfaFfmpegCancelCheckFn>,
    user_data: *mut c_void,
    out_result: *mut OfaFfmpegResult,
) -> i32;

type FnExtractAudio = unsafe extern "C" fn(
    input_path: *const c_char,
    output_path: *const c_char,
    target_codec_or_copy: *const c_char,
    bitrate_kbps: i32,
    progress_cb: Option<OfaFfmpegProgressFn>,
    cancel_cb: Option<OfaFfmpegCancelCheckFn>,
    user_data: *mut c_void,
    out_result: *mut OfaFfmpegResult,
) -> i32;

type FnProbeJson = unsafe extern "C" fn(
    input_path: *const c_char,
    json_out: *mut c_char,
    json_cap: usize,
) -> i32;

struct FfmpegSymbols {
    _lib_handle: *mut c_void,
    version_info: FnVersionInfo,
    mux_adaptive: FnMuxAdaptive,
    remux_file: FnRemuxFile,
    concat_remux: FnConcatRemux,
    extract_audio: FnExtractAudio,
    probe_json: FnProbeJson,
}

// SAFETY: The loaded `liboneforall_ffmpeg.so` handle is kept alive for the process lifetime and
// all exported C entry points are re-entrant (per-call stack/RAII FFmpeg contexts).
unsafe impl Send for FfmpegSymbols {}
unsafe impl Sync for FfmpegSymbols {}

static FFMPEG_SYMBOLS: OnceLock<Option<FfmpegSymbols>> = OnceLock::new();

const LIB_ONEFORALL_FFMPEG: &[u8] = b"liboneforall_ffmpeg.so\0";
const SYM_VERSION_INFO: &[u8] = b"ofa_ffmpeg_version_info\0";
const SYM_MUX_ADAPTIVE: &[u8] = b"ofa_ffmpeg_mux_adaptive\0";
const SYM_REMUX_FILE: &[u8] = b"ofa_ffmpeg_remux_file\0";
const SYM_CONCAT_REMUX: &[u8] = b"ofa_ffmpeg_concat_remux\0";
const SYM_EXTRACT_AUDIO: &[u8] = b"ofa_ffmpeg_extract_audio\0";
const SYM_PROBE_JSON: &[u8] = b"ofa_ffmpeg_probe_json\0";

#[derive(Debug, Clone)]
pub struct FfmpegMuxReport {
    pub status_code: i32,
    pub output_bytes: u64,
    pub video_duration_us: i64,
    pub audio_duration_us: i64,
    pub elapsed_ms: i64,
    pub video_packets: u32,
    pub audio_packets: u32,
    pub path_mode: String,
    pub error_msg: String,
}

struct CallbackContext<'a> {
    cancel_flag: &'a AtomicBool,
    on_progress: &'a (dyn Fn(f32, i64, i64) + Sync),
}

unsafe extern "C" fn progress_trampoline(
    user_data: *mut c_void,
    progress_0_to_1: c_double,
    muxed_us: i64,
    total_us: i64,
) {
    if user_data.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let ctx = &*(user_data as *const CallbackContext<'_>);
        let clamped = if progress_0_to_1.is_finite() {
            (progress_0_to_1 as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        (ctx.on_progress)(clamped, muxed_us.max(0), total_us.max(0));
    }));
}

unsafe extern "C" fn cancel_trampoline(user_data: *mut c_void) -> c_int {
    if user_data.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let ctx = &*(user_data as *const CallbackContext<'_>);
        if ctx.cancel_flag.load(Ordering::Acquire) {
            1
        } else {
            0
        }
    }))
    .unwrap_or(1)
}

unsafe fn load_sym<T: Copy>(handle: *mut c_void, symbol: &[u8]) -> Option<T> {
    let ptr = libc::dlsym(handle, symbol.as_ptr() as *const c_char);
    if ptr.is_null() {
        return None;
    }
    Some(std::mem::transmute_copy(&ptr))
}

fn dlerror_string() -> String {
    unsafe {
        let err = libc::dlerror();
        if err.is_null() {
            return "unknown dlerror".to_string();
        }
        CStr::from_ptr(err).to_string_lossy().into_owned()
    }
}

fn get_symbols() -> Option<&'static FfmpegSymbols> {
    FFMPEG_SYMBOLS
        .get_or_init(|| unsafe {
            let _ = libc::dlerror();
            let handle = libc::dlopen(
                LIB_ONEFORALL_FFMPEG.as_ptr() as *const c_char,
                libc::RTLD_NOW | libc::RTLD_LOCAL,
            );
            if handle.is_null() {
                warn!(
                    "ffmpeg_bridge: dlopen(liboneforall_ffmpeg.so) failed: {}",
                    dlerror_string()
                );
                return None;
            }
            let version_info = load_sym::<FnVersionInfo>(handle, SYM_VERSION_INFO);
            let mux_adaptive = load_sym::<FnMuxAdaptive>(handle, SYM_MUX_ADAPTIVE);
            let remux_file = load_sym::<FnRemuxFile>(handle, SYM_REMUX_FILE);
            let concat_remux = load_sym::<FnConcatRemux>(handle, SYM_CONCAT_REMUX);
            let extract_audio = load_sym::<FnExtractAudio>(handle, SYM_EXTRACT_AUDIO);
            let probe_json = load_sym::<FnProbeJson>(handle, SYM_PROBE_JSON);

            match (
                version_info,
                mux_adaptive,
                remux_file,
                concat_remux,
                extract_audio,
                probe_json,
            ) {
                (Some(v), Some(m), Some(r), Some(c), Some(e), Some(p)) => {
                    let syms = FfmpegSymbols {
                        _lib_handle: handle,
                        version_info: v,
                        mux_adaptive: m,
                        remux_file: r,
                        concat_remux: c,
                        extract_audio: e,
                        probe_json: p,
                    };
                    let mut buf = [0 as c_char; 256];
                    let n = (syms.version_info)(buf.as_mut_ptr(), buf.len());
                    if n > 0 {
                        let ver = CStr::from_ptr(buf.as_ptr()).to_string_lossy();
                        info!("ffmpeg_bridge loaded liboneforall_ffmpeg.so: {ver}");
                    } else {
                        info!("ffmpeg_bridge loaded liboneforall_ffmpeg.so");
                    }
                    Some(syms)
                }
                _ => {
                    warn!(
                        "ffmpeg_bridge: liboneforall_ffmpeg.so missing required ofa_ffmpeg_* symbols"
                    );
                    let _ = libc::dlclose(handle);
                    None
                }
            }
        })
        .as_ref()
}

fn c_char_array_to_string(buf: &[c_char]) -> String {
    let nul_pos = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let bytes: Vec<u8> = buf[..nul_pos].iter().map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).trim().to_string()
}

fn result_to_report(res: &OfaFfmpegResult) -> FfmpegMuxReport {
    FfmpegMuxReport {
        status_code: res.status_code,
        output_bytes: res.output_bytes.max(0) as u64,
        video_duration_us: res.video_duration_us,
        audio_duration_us: res.audio_duration_us,
        elapsed_ms: res.elapsed_ms,
        video_packets: res.video_packets,
        audio_packets: res.audio_packets,
        path_mode: c_char_array_to_string(&res.path_mode),
        error_msg: c_char_array_to_string(&res.error_msg),
    }
}

fn to_cstring(label: &str, value: &str) -> Result<CString, String> {
    CString::new(value).map_err(|_| format!("Invalid NUL byte in {label}"))
}

fn format_ffmpeg_failure(op: &str, rc: i32, report: &FfmpegMuxReport) -> String {
    if !report.error_msg.is_empty() {
        format!("{op} failed (code {rc}): {}", report.error_msg)
    } else if rc == -libc::ECANCELED {
        format!("{op} cancelled")
    } else {
        format!("{op} failed with status {rc}")
    }
}

/// Returns true if `liboneforall_ffmpeg.so` loaded cleanly with all C ABI symbols.
pub fn is_available() -> bool {
    get_symbols().is_some()
}

/// Returns FFmpeg 8.1.4 component version banner, or empty string if unavailable.
pub fn version_info() -> String {
    let Some(syms) = get_symbols() else {
        return String::new();
    };
    let mut buf = [0 as c_char; 512];
    let n = unsafe { (syms.version_info)(buf.as_mut_ptr(), buf.len()) };
    if n <= 0 {
        return String::new();
    }
    unsafe { CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned() }
}

/// Zero-copy interleaved adaptive video + audio stream-copy mux via FFmpeg 8.1.4.
pub fn mux_adaptive<F>(
    video_path: &str,
    audio_path: &str,
    output_path: &str,
    title_utf8: Option<&str>,
    enable_faststart: bool,
    cancel_flag: &AtomicBool,
    on_progress: F,
) -> Result<FfmpegMuxReport, String>
where
    F: Fn(f32, i64, i64) + Sync,
{
    let syms = get_symbols()
        .ok_or_else(|| "FFmpeg 8.1.4 native library (liboneforall_ffmpeg.so) is not loaded".to_string())?;
    let c_video = to_cstring("video_path", video_path)?;
    let c_audio = to_cstring("audio_path", audio_path)?;
    let c_output = to_cstring("output_path", output_path)?;
    let c_title = title_utf8
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| to_cstring("title_utf8", s))
        .transpose()?;

    let ctx = CallbackContext {
        cancel_flag,
        on_progress: &on_progress,
    };
    let mut raw_res = OfaFfmpegResult::default();
    let rc = unsafe {
        (syms.mux_adaptive)(
            c_video.as_ptr(),
            c_audio.as_ptr(),
            c_output.as_ptr(),
            c_title.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            if enable_faststart { 1 } else { 0 },
            Some(progress_trampoline),
            Some(cancel_trampoline),
            (&ctx as *const CallbackContext<'_>) as *mut c_void,
            &mut raw_res,
        )
    };
    let report = result_to_report(&raw_res);
    if rc == 0 {
        Ok(report)
    } else {
        Err(format_ffmpeg_failure("FFmpeg mux_adaptive", rc, &report))
    }
}

/// Zero-copy single-file container remux (e.g. HLS MPEG-TS/fMP4 -> MP4/MKV) with automatic
/// `aac_adtstoasc` bitstream filtering and faststart.
pub fn remux_file<F>(
    input_path: &str,
    output_path: &str,
    enable_faststart: bool,
    cancel_flag: &AtomicBool,
    on_progress: F,
) -> Result<FfmpegMuxReport, String>
where
    F: Fn(f32, i64, i64) + Sync,
{
    let syms = get_symbols()
        .ok_or_else(|| "FFmpeg 8.1.4 native library (liboneforall_ffmpeg.so) is not loaded".to_string())?;
    let c_input = to_cstring("input_path", input_path)?;
    let c_output = to_cstring("output_path", output_path)?;

    let ctx = CallbackContext {
        cancel_flag,
        on_progress: &on_progress,
    };
    let mut raw_res = OfaFfmpegResult::default();
    let rc = unsafe {
        (syms.remux_file)(
            c_input.as_ptr(),
            c_output.as_ptr(),
            if enable_faststart { 1 } else { 0 },
            Some(progress_trampoline),
            Some(cancel_trampoline),
            (&ctx as *const CallbackContext<'_>) as *mut c_void,
            &mut raw_res,
        )
    };
    let report = result_to_report(&raw_res);
    if rc == 0 {
        Ok(report)
    } else {
        Err(format_ffmpeg_failure("FFmpeg remux_file", rc, &report))
    }
}

/// Multi-segment HLS/DASH concat remuxer with zero shell invocations and zero temp list files.
pub fn concat_remux<F>(
    segment_paths: &[String],
    init_segment_path: Option<&str>,
    output_path: &str,
    enable_faststart: bool,
    cancel_flag: &AtomicBool,
    on_progress: F,
) -> Result<FfmpegMuxReport, String>
where
    F: Fn(f32, i64, i64) + Sync,
{
    if segment_paths.is_empty() {
        return Err("concat_remux requires at least one segment path".to_string());
    }
    let syms = get_symbols()
        .ok_or_else(|| "FFmpeg 8.1.4 native library (liboneforall_ffmpeg.so) is not loaded".to_string())?;

    let c_segments: Vec<CString> = segment_paths
        .iter()
        .enumerate()
        .map(|(i, p)| to_cstring(&format!("segment_paths[{i}]"), p))
        .collect::<Result<Vec<_>, _>>()?;
    let c_ptrs: Vec<*const c_char> = c_segments.iter().map(|s| s.as_ptr()).collect();
    let c_init = init_segment_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| to_cstring("init_segment_path", s))
        .transpose()?;
    let c_output = to_cstring("output_path", output_path)?;

    let ctx = CallbackContext {
        cancel_flag,
        on_progress: &on_progress,
    };
    let mut raw_res = OfaFfmpegResult::default();
    let rc = unsafe {
        (syms.concat_remux)(
            c_ptrs.as_ptr(),
            c_ptrs.len(),
            c_init.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            c_output.as_ptr(),
            if enable_faststart { 1 } else { 0 },
            Some(progress_trampoline),
            Some(cancel_trampoline),
            (&ctx as *const CallbackContext<'_>) as *mut c_void,
            &mut raw_res,
        )
    };
    let report = result_to_report(&raw_res);
    if rc == 0 {
        Ok(report)
    } else {
        Err(format_ffmpeg_failure("FFmpeg concat_remux", rc, &report))
    }
}

/// Extracts audio via stream-copy (`copy`) or FFmpeg 8.1 SwrContext/AVAudioFifo transcode.
pub fn extract_audio<F>(
    input_path: &str,
    output_path: &str,
    target_codec_or_copy: Option<&str>,
    bitrate_kbps: i32,
    cancel_flag: &AtomicBool,
    on_progress: F,
) -> Result<FfmpegMuxReport, String>
where
    F: Fn(f32, i64, i64) + Sync,
{
    let syms = get_symbols()
        .ok_or_else(|| "FFmpeg 8.1.4 native library (liboneforall_ffmpeg.so) is not loaded".to_string())?;
    let c_input = to_cstring("input_path", input_path)?;
    let c_output = to_cstring("output_path", output_path)?;
    let c_codec = target_codec_or_copy
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| to_cstring("target_codec_or_copy", s))
        .transpose()?;

    let ctx = CallbackContext {
        cancel_flag,
        on_progress: &on_progress,
    };
    let mut raw_res = OfaFfmpegResult::default();
    let rc = unsafe {
        (syms.extract_audio)(
            c_input.as_ptr(),
            c_output.as_ptr(),
            c_codec.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            bitrate_kbps,
            Some(progress_trampoline),
            Some(cancel_trampoline),
            (&ctx as *const CallbackContext<'_>) as *mut c_void,
            &mut raw_res,
        )
    };
    let report = result_to_report(&raw_res);
    if rc == 0 {
        Ok(report)
    } else {
        Err(format_ffmpeg_failure("FFmpeg extract_audio", rc, &report))
    }
}

/// Probes container, codecs, dimensions, duration, and audio tracks as compact JSON.
pub fn probe_json(input_path: &str) -> Result<String, String> {
    let syms = get_symbols()
        .ok_or_else(|| "FFmpeg 8.1.4 native library (liboneforall_ffmpeg.so) is not loaded".to_string())?;
    let c_input = to_cstring("input_path", input_path)?;
    let mut buf = vec![0 as c_char; 16 * 1024];
    let n = unsafe { (syms.probe_json)(c_input.as_ptr(), buf.as_mut_ptr(), buf.len()) };
    if n < 0 {
        return Err(format!("FFmpeg probe_json failed with status {n}"));
    }
    unsafe {
        Ok(CStr::from_ptr(buf.as_ptr())
            .to_string_lossy()
            .into_owned())
    }
}

/// Returns true if the leading byte of `path` matches MPEG-TS sync byte `0x47` across two
/// consecutive 188-byte transport packets (or a single short packet starting with `0x47`).
pub fn looks_like_mpeg_ts(path: &str) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 377];
    let Ok(n) = f.read(&mut head) else {
        return false;
    };
    if n == 0 || head[0] != 0x47 {
        return false;
    }
    if n > 376 {
        head[188] == 0x47 && head[376] == 0x47
    } else if n > 188 {
        head[188] == 0x47
    } else {
        true
    }
}

/// Lightweight MIME lookup for Android `MediaScannerConnection.scanFile`.
pub fn guess_media_mime_type(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".mp4") || lower.ends_with(".m4v") {
        "video/mp4"
    } else if lower.ends_with(".mkv") {
        "video/x-matroska"
    } else if lower.ends_with(".webm") {
        "video/webm"
    } else if lower.ends_with(".ts") || lower.ends_with(".m2ts") {
        "video/mp2t"
    } else if lower.ends_with(".mov") {
        "video/quicktime"
    } else if lower.ends_with(".m4a") {
        "audio/mp4"
    } else if lower.ends_with(".mp3") {
        "audio/mpeg"
    } else if lower.ends_with(".opus") {
        "audio/opus"
    } else if lower.ends_with(".ogg") {
        "audio/ogg"
    } else if lower.ends_with(".flac") {
        "audio/flac"
    } else if lower.ends_with(".wav") {
        "audio/wav"
    } else if lower.ends_with(".aac") {
        "audio/aac"
    } else {
        "*/*"
    }
}
