use std::borrow::Cow;
use std::ffi::{c_char, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use jni::objects::{GlobalRef, JByteBuffer, JClass, JObject, JStaticMethodID, JString};
use jni::signature::{Primitive, ReturnType};
use jni::sys::{
    jboolean, jbyteArray, jint, jlong, jstring, jvalue, JNI_FALSE, JNI_TRUE, JNI_VERSION_1_6,
};
use jni::{JNIEnv, JavaVM, NativeMethod};
use log::{error, info, warn, LevelFilter};

use crate::ENGINE;

/// Exact JVM binary class name for `com.oneforall.oneforall.nativebridge.NativeRustBridge`.
const BRIDGE_CLASS_NAME: &str = "com/oneforall/oneforall/nativebridge/NativeRustBridge";

/// Stack scratch buffer capacity for zero-allocation `@FastNative` AdBlock URL reads.
const ADBLOCK_STACK_BUF_CAP: usize = 2048;

/// Little-endian binary snapshot header magic (`"1AFO"` -> `0x4F464131`).
pub const SNAPSHOT_MAGIC: u32 = 0x4F46_4131;
pub const SNAPSHOT_FORMAT_VERSION: u16 = 1;
pub const SNAPSHOT_FLAG_ENGINE_INITIALIZED: u16 = 1;
pub const SNAPSHOT_FLAG_CONTENDED_RETRY: u16 = 2;

/// Global cached JVM instance populated once in `JNI_OnLoad`.
pub static JAVA_VM: OnceLock<JavaVM> = OnceLock::new();

/// Global reference to `NativeRustBridge` populated once in `JNI_OnLoad`.
pub static BRIDGE_CLASS: OnceLock<GlobalRef> = OnceLock::new();

/// Lock-free monotonic version counter bumped (`Ordering::Release`) on every download,
/// progress, settings, tracker, favorite, or AdBlock state mutation.
pub static DOWNLOADS_VERSION: AtomicU64 = AtomicU64::new(1);

/// Pre-resolved static Java callback method IDs cached once in `JNI_OnLoad`.
/// Safe to share across threads because `jmethodID` handles remain valid for as long as
/// the declaring class is kept alive by `BRIDGE_CLASS` (`GlobalRef`).
struct CachedJavaCallbacks {
    fetch_ytdlp_info_json: JStaticMethodID,
    run_ytdlp_track_download: JStaticMethodID,
    cancel_ytdlp_process: JStaticMethodID,
    set_ytdlp_video_pinned: JStaticMethodID,
    fetch_url_via_android_http: Option<JStaticMethodID>,
    conscrypt_download_to_file: Option<JStaticMethodID>,
    prewarm_ejs_bundle: Option<JStaticMethodID>,
    on_download_file_completed: Option<JStaticMethodID>,
}

unsafe impl Send for CachedJavaCallbacks {}
unsafe impl Sync for CachedJavaCallbacks {}

static CACHED_CALLBACKS: OnceLock<CachedJavaCallbacks> = OnceLock::new();

#[inline]
pub fn bump_state_version() -> u64 {
    DOWNLOADS_VERSION
        .fetch_add(1, Ordering::Release)
        .wrapping_add(1)
}

#[inline]
pub fn current_state_version() -> u64 {
    DOWNLOADS_VERSION.load(Ordering::Acquire)
}

/// Ensures `JAVA_VM` and `BRIDGE_CLASS` are populated if `JNI_OnLoad` was bypassed.
pub(crate) fn ensure_jvm_cached(env: &JNIEnv, class: &JClass) {
    if JAVA_VM.get().is_none() {
        if let Ok(vm) = env.get_java_vm() {
            let _ = JAVA_VM.set(vm);
        }
    }
    if BRIDGE_CLASS.get().is_none() && !class.is_null() {
        if let Ok(gref) = env.new_global_ref(class) {
            let _ = BRIDGE_CLASS.set(gref);
        }
    }
}

/// Attaches the calling Tokio worker thread permanently to the cached `JavaVM` so
/// Rust -> Kotlin callbacks never pay repeated attach/detach overhead.
pub(crate) fn attach_worker_thread_permanently() {
    if let Some(vm) = JAVA_VM.get() {
        let _ = vm.attach_current_thread_permanently();
    }
}

fn cache_java_callbacks(env: &mut JNIEnv, bridge_class: &JClass) -> jni::errors::Result<usize> {
    let fetch_ytdlp_info_json = env.get_static_method_id(
        bridge_class,
        "fetchYtDlpInfoJsonFromNative",
        "(Ljava/lang/String;Ljava/lang/String;I)Ljava/lang/String;",
    )?;
    let run_ytdlp_track_download = env.get_static_method_id(
        bridge_class,
        "runYtDlpTrackDownloadFromNative",
        "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZLjava/lang/String;)Ljava/lang/String;",
    )?;
    let cancel_ytdlp_process = env.get_static_method_id(
        bridge_class,
        "cancelYtDlpProcessFromNative",
        "(Ljava/lang/String;)V",
    )?;
    let set_ytdlp_video_pinned = env.get_static_method_id(
        bridge_class,
        "setYtDlpVideoPinnedFromNative",
        "(Ljava/lang/String;Z)V",
    )?;
    let fetch_url_via_android_http = env
        .get_static_method_id(
            bridge_class,
            "fetchUrlViaAndroidHttpFromNative",
            "(Ljava/lang/String;Ljava/lang/String;Z)Ljava/lang/String;",
        )
        .ok();
    if fetch_url_via_android_http.is_none() {
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        warn!("Optional NativeRustBridge.fetchUrlViaAndroidHttpFromNative callback unavailable");
    }
    let conscrypt_download_to_file = env
        .get_static_method_id(
            bridge_class,
            "conscryptDownloadToFileFromNative",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;JZ)Ljava/lang/String;",
        )
        .ok();
    if conscrypt_download_to_file.is_none() {
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        warn!("Optional NativeRustBridge.conscryptDownloadToFileFromNative callback unavailable");
    }
    let prewarm_ejs_bundle = env
        .get_static_method_id(
            bridge_class,
            "prewarmEjsBundleFromNative",
            "(Ljava/lang/String;Ljava/lang/String;)V",
        )
        .ok();
    if prewarm_ejs_bundle.is_none() {
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        warn!("Optional NativeRustBridge.prewarmEjsBundleFromNative callback unavailable");
    }

    let on_download_file_completed = env
        .get_static_method_id(
            bridge_class,
            "onDownloadFileCompleted",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
        )
        .ok();
    if on_download_file_completed.is_none() {
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        warn!("Optional NativeRustBridge.onDownloadFileCompleted callback unavailable");
    }

    let cached_count = 4
        + usize::from(fetch_url_via_android_http.is_some())
        + usize::from(conscrypt_download_to_file.is_some())
        + usize::from(prewarm_ejs_bundle.is_some())
        + usize::from(on_download_file_completed.is_some());

    let _ = CACHED_CALLBACKS.set(CachedJavaCallbacks {
        fetch_ytdlp_info_json,
        run_ytdlp_track_download,
        cancel_ytdlp_process,
        set_ytdlp_video_pinned,
        fetch_url_via_android_http,
        conscrypt_download_to_file,
        prewarm_ejs_bundle,
        on_download_file_completed,
    });
    Ok(cached_count)
}

/// Helper macro constructing a `jni::NativeMethod` entry without repeating casts.
macro_rules! native_method {
    ($name:expr, $sig:expr, $func:expr) => {
        NativeMethod {
            name: $name.into(),
            sig: $sig.into(),
            fn_ptr: $func as *mut c_void,
        }
    };
}

fn register_all_native_methods(
    env: &mut JNIEnv,
    bridge_class: &JClass,
) -> jni::errors::Result<usize> {
    let methods = [
        // Zero-overhead snapshot & AdBlock fast paths
        native_method!(
            "nativeGetDownloadsVersion",
            "()J",
            native_get_downloads_version
        ),
        native_method!(
            "nativeGetBrowserAssetsVersion",
            "()J",
            crate::native_get_browser_assets_version_jni
        ),
        native_method!(
            "nativeGetDownloadsSnapshotIfChanged",
            "(J)Ljava/lang/String;",
            crate::native_get_downloads_snapshot_if_changed_jni
        ),
        native_method!(
            "nativeGetTabAssetsSnapshotIfChanged",
            "(Ljava/lang/String;Ljava/lang/String;ZJ)Ljava/lang/String;",
            crate::native_get_tab_assets_snapshot_if_changed_jni
        ),
        native_method!(
            "nativeGetTabFabSummary",
            "(Ljava/lang/String;)Ljava/lang/String;",
            crate::native_get_tab_fab_summary_jni
        ),
        native_method!(
            "nativeTrimMemory",
            "(I)I",
            crate::native_trim_memory_jni
        ),
        native_method!(
            "nativeWriteDownloadsSnapshotDirect",
            "(Ljava/nio/ByteBuffer;)I",
            native_write_downloads_snapshot_direct
        ),
        native_method!(
            "nativeShouldBlockUrlFast",
            "(Ljava/lang/String;Ljava/lang/String;I)Z",
            native_should_block_url_fast
        ),
        // Core lifecycle & snapshot APIs
        native_method!(
            "nativeInit",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I",
            crate::native_init_jni
        ),
        native_method!(
            "nativeGetStateVersion",
            "()J",
            crate::native_get_state_version_jni
        ),
        native_method!(
            "nativeGetSnapshotJson",
            "()[B",
            crate::native_get_snapshot_json_jni
        ),
        native_method!(
            "nativeEnqueueDownload",
            "(Ljava/lang/String;)[B",
            crate::native_enqueue_download_jni
        ),
        native_method!(
            "nativePauseResume",
            "(Ljava/lang/String;)I",
            crate::native_pause_resume_jni
        ),
        native_method!(
            "nativeDeleteTasks",
            "(Ljava/lang/String;Z)I",
            crate::native_delete_tasks_jni
        ),
        native_method!(
            "nativeUpdateTaskUrl",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I",
            crate::native_update_task_url_jni
        ),
        native_method!(
            "nativeGetTaskDetailsJson",
            "(Ljava/lang/String;)[B",
            crate::native_get_task_details_json_jni
        ),
        native_method!(
            "nativeSetExpectedChecksum",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Z",
            crate::native_set_expected_checksum_jni
        ),
        native_method!(
            "nativeTriggerChecksumVerifyAndRepair",
            "(Ljava/lang/String;)Z",
            crate::native_trigger_checksum_verify_and_repair_jni
        ),
        native_method!(
            "nativeSetOrbotEnabled",
            "(Z)I",
            crate::native_set_orbot_enabled_jni
        ),
        native_method!(
            "nativeIsOrbotReachable",
            "()Z",
            crate::native_is_orbot_reachable_jni
        ),
        native_method!(
            "nativeOnNetworkChanged",
            "(I)I",
            crate::native_on_network_changed_jni
        ),
        native_method!(
            "nativeOnNetworkAvailable",
            "()I",
            crate::native_on_network_available_jni
        ),
        native_method!(
            "nativeGetDownloadsJson",
            "()[B",
            crate::native_get_downloads_json_jni
        ),
        native_method!(
            "nativeGetSettingsJson",
            "()[B",
            crate::native_get_settings_json_jni
        ),
        native_method!(
            "nativeGetSettingsSnapshotJson",
            "(Z)[B",
            crate::native_get_settings_snapshot_json_jni
        ),
        native_method!(
            "nativeSaveSettingsJson",
            "(Ljava/lang/String;)I",
            crate::native_save_settings_json_jni
        ),
        native_method!(
            "nativeUpdateSettingsJson",
            "(Ljava/lang/String;)I",
            crate::native_update_settings_json_jni
        ),
        native_method!(
            "nativeAdblockShouldBlock",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Z",
            crate::native_adblock_should_block_jni
        ),
        native_method!(
            "nativeAdblockCosmetic",
            "(Ljava/lang/String;)[B",
            crate::native_adblock_cosmetic_jni
        ),
        native_method!(
            "nativeSetSiteAdblock",
            "(Ljava/lang/String;Z)I",
            crate::native_set_site_adblock_jni
        ),
        native_method!(
            "nativeRefreshAdblockFilters",
            "()I",
            crate::native_refresh_adblock_filters_jni
        ),
        native_method!(
            "nativeFetchMediaFormats",
            "(Ljava/lang/String;Ljava/lang/String;)[B",
            crate::native_fetch_media_formats_jni
        ),
        native_method!(
            "nativeIngestBrowserYouTubePlayerJson",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
            crate::native_ingest_browser_yt_player_json_jni
        ),
        native_method!(
            "nativeUpdateYoutubeSession",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I",
            crate::native_update_youtube_session_jni
        ),
        native_method!(
            "nativeIngestLiveYoutubeStream",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I",
            crate::native_ingest_live_youtube_stream_jni
        ),
        native_method!(
            "nativeCancelActiveMediaFetch",
            "(Ljava/lang/String;)I",
            crate::native_cancel_active_media_fetch_jni
        ),
        native_method!(
            "nativeClearTabMedia",
            "(Ljava/lang/String;J)I",
            crate::native_clear_tab_media_jni
        ),
        native_method!(
            "nativeMarkUrlRejected403",
            "(Ljava/lang/String;)I",
            crate::native_mark_url_rejected_403_jni
        ),
        native_method!(
            "nativeProbeDownloadUrl",
            "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
            crate::native_probe_download_url_jni
        ),
        native_method!(
            "nativeIngestBrowserAssetJson",
            "(Ljava/lang/String;Ljava/lang/String;)I",
            crate::native_ingest_browser_asset_json_jni
        ),
        native_method!(
            "nativeGetBrowserAssetByUrlJson",
            "(Ljava/lang/String;Ljava/lang/String;)[B",
            crate::native_get_browser_asset_by_url_json_jni
        ),
        native_method!(
            "nativeIngestBrowserAssetsBatch",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I",
            crate::native_ingest_browser_assets_batch_jni
        ),
        native_method!(
            "nativeGetBrowserAssetsJson",
            "(Ljava/lang/String;)[B",
            crate::native_get_browser_assets_json_jni
        ),
        native_method!(
            "nativeEnqueueBatchDownloadsJson",
            "(Ljava/lang/String;Ljava/lang/String;Z)[B",
            crate::native_enqueue_batch_downloads_json_jni
        ),
        native_method!(
            "nativeRenameTask",
            "(Ljava/lang/String;Ljava/lang/String;)I",
            crate::native_rename_task_jni
        ),
        native_method!(
            "nativeParseAndCacheYtDlpJson",
            "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
            crate::native_parse_and_cache_ytdlp_json_jni
        ),
        native_method!(
            "nativeClassifyFileBadge",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
            crate::native_classify_file_badge_jni
        ),
        native_method!(
            "nativeUpdateExternalTaskProgress",
            "(Ljava/lang/String;JJ)V",
            crate::native_update_external_task_progress_jni
        ),
        native_method!(
            "nativeCancelTask",
            "(Ljava/lang/String;)I",
            crate::native_cancel_task_jni
        ),
        native_method!(
            "nativeRefreshTrackers",
            "()[B",
            crate::native_refresh_trackers_jni
        ),
        native_method!(
            "nativeAddTrackerSub",
            "(Ljava/lang/String;)I",
            crate::native_add_tracker_sub_jni
        ),
        native_method!(
            "nativeRemoveTrackerSub",
            "(Ljava/lang/String;)I",
            crate::native_remove_tracker_sub_jni
        ),
        native_method!(
            "nativeToggleTrackerSub",
            "(Ljava/lang/String;Z)I",
            crate::native_toggle_tracker_sub_jni
        ),
        native_method!(
            "nativeSaveCustomTrackers",
            "(Ljava/lang/String;)I",
            crate::native_save_custom_trackers_jni
        ),
        native_method!(
            "nativeAddFavorite",
            "(Ljava/lang/String;Ljava/lang/String;)I",
            crate::native_add_favorite_jni
        ),
        native_method!(
            "nativeRemoveFavorite",
            "(Ljava/lang/String;)I",
            crate::native_remove_favorite_jni
        ),
        native_method!("nativeShutdown", "()I", crate::native_shutdown_jni),
    ];

    env.register_native_methods(bridge_class, &methods)?;
    Ok(methods.len())
}

/// Primary ELF entry point invoked by ART immediately after `System.loadLibrary("oneforall_rust")`.
/// Caches `JavaVM`, `NativeRustBridge` `GlobalRef`, all static callback `JStaticMethodID` handles,
/// and registers every native method via `RegisterNatives` (zero runtime `dlsym`/`FindClass`).
#[no_mangle]
pub extern "system" fn JNI_OnLoad(vm: *mut jni::sys::JavaVM, _reserved: *mut c_void) -> jint {
    let outcome = catch_unwind(AssertUnwindSafe(|| -> jint {
        android_logger::init_once(
            android_logger::Config::default()
                .with_max_level(LevelFilter::Info)
                .with_tag("OneForAllRust"),
        );

        if vm.is_null() {
            return -1;
        }
        let Ok(java_vm) = (unsafe { JavaVM::from_raw(vm) }) else {
            error!("JNI_OnLoad: JavaVM::from_raw failed");
            return -2;
        };

        let mut env = match java_vm.get_env() {
            Ok(e) => e,
            Err(err) => {
                error!("JNI_OnLoad: get_env failed: {err}");
                return -3;
            }
        };

        let local_class = match env.find_class(BRIDGE_CLASS_NAME) {
            Ok(c) => c,
            Err(err) => {
                if env.exception_check().unwrap_or(false) {
                    let _ = env.exception_clear();
                }
                error!("JNI_OnLoad: find_class({BRIDGE_CLASS_NAME}) failed: {err}");
                return -4;
            }
        };

        if let Ok(gref) = env.new_global_ref(&local_class) {
            let _ = BRIDGE_CLASS.set(gref);
        } else {
            error!("JNI_OnLoad: new_global_ref failed for {BRIDGE_CLASS_NAME}");
            return -5;
        }

        let callback_count = match cache_java_callbacks(&mut env, &local_class) {
            Ok(count) => count,
            Err(err) => {
                if env.exception_check().unwrap_or(false) {
                    let _ = env.exception_clear();
                }
                error!("JNI_OnLoad: caching Java callback method IDs failed: {err}");
                return -6;
            }
        };

        let registered_count = match register_all_native_methods(&mut env, &local_class) {
            Ok(count) => count,
            Err(err) => {
                if env.exception_check().unwrap_or(false) {
                    let _ = env.exception_clear();
                }
                error!("JNI_OnLoad: RegisterNatives failed: {err}");
                return -7;
            }
        };

        let _ = JAVA_VM.set(java_vm);
        info!(
            "JNI_OnLoad: registered {registered_count} NativeRustBridge methods and cached {callback_count} callback IDs"
        );
        JNI_VERSION_1_6
    }));

    outcome.unwrap_or(-99)
}

/// Paired ELF unload hook kept exported alongside `JNI_OnLoad`.
#[no_mangle]
pub extern "system" fn JNI_OnUnload(_vm: *mut jni::sys::JavaVM, _reserved: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        info!("JNI_OnUnload: liboneforall_rust unloading");
    }));
}

// ============================================================================
// Zero-Overhead Version Counter, DirectByteBuffer Snapshot & AdBlock Fast Path
// ============================================================================

/// `@CriticalNative`-compatible lock-free sequence probe (NO `JNIEnv`, NO `jclass`, O(1)).
#[no_mangle]
pub extern "C" fn native_get_downloads_version_critical() -> jlong {
    catch_unwind(AssertUnwindSafe(|| -> jlong {
        current_state_version() as jlong
    }))
    .unwrap_or(0)
}

/// Standard JNI ABI trampoline registered for `NativeRustBridge.nativeGetDownloadsVersion()J`
/// (public Android SDK 37 `android.jar` omits hidden `dalvik.annotation.optimization.CriticalNative`).
extern "system" fn native_get_downloads_version(_env: JNIEnv, _class: JClass) -> jlong {
    native_get_downloads_version_critical()
}

/// Non-blocking zero-copy binary snapshot writer into an off-heap `DirectByteBuffer`.
/// Returns bytes written (`>= 0`), `-required_capacity` when the buffer must grow, or `-1` on invalid buffer.
extern "system" fn native_write_downloads_snapshot_direct(
    env: JNIEnv,
    _class: JClass,
    direct_buf: JByteBuffer,
) -> jint {
    let result = catch_unwind(AssertUnwindSafe(|| -> jint {
        if direct_buf.is_null() {
            return -1;
        }
        let Ok(ptr) = env.get_direct_buffer_address(&direct_buf) else {
            return -1;
        };
        let Ok(cap) = env.get_direct_buffer_capacity(&direct_buf) else {
            return -1;
        };
        if ptr.is_null() {
            return -1;
        }
        // SAFETY: `get_direct_buffer_address` and `get_direct_buffer_capacity` validated non-null
        // direct buffer memory owned by the caller for the duration of this JNI call.
        let out_slice = unsafe { std::slice::from_raw_parts_mut(ptr, cap) };
        let version_seq = current_state_version();

        let Some(app) = ENGINE.get() else {
            if cap < 20 {
                return -20;
            }
            out_slice[0..4].copy_from_slice(&SNAPSHOT_MAGIC.to_le_bytes());
            out_slice[4..6].copy_from_slice(&SNAPSHOT_FORMAT_VERSION.to_le_bytes());
            out_slice[6..8].copy_from_slice(&0u16.to_le_bytes());
            out_slice[8..16].copy_from_slice(&version_seq.to_le_bytes());
            out_slice[16..20].copy_from_slice(&0u32.to_le_bytes());
            return 20;
        };

        match app.segment_engine.write_downloads_snapshot_direct(
            out_slice,
            version_seq,
            SNAPSHOT_FLAG_ENGINE_INITIALIZED,
        ) {
            Ok(written) => written.min(i32::MAX as usize) as jint,
            Err(required) => {
                let clamped = required.clamp(1, i32::MAX as usize) as jint;
                -clamped
            }
        }
    }));

    result.unwrap_or(-1)
}

/// Copies a Java `String` into the caller-owned `stack_buf` via `GetStringUTFRegion`
/// for zero-allocation reads of typical URLs, returning `Cow::Borrowed` from `stack_buf`
/// when the UTF-8 string fits. Falls back to `env.get_string` (`Cow::Owned`) only if the
/// URL exceeds `stack_buf.len() - 1` bytes or contains surrogate-pair CESU-8 sequences.
#[inline]
fn extract_jstring_utf8_into<'a>(
    env: &mut JNIEnv,
    input: &JString,
    stack_buf: &'a mut [u8],
) -> Option<Cow<'a, str>> {
    if input.is_null() {
        return Some(Cow::Borrowed(""));
    }
    let raw_env = env.get_raw();
    let raw_str = input.as_raw();
    if !raw_env.is_null() {
        let iface_ptr = unsafe { *raw_env };
        if !iface_ptr.is_null() {
            let env_table = unsafe { &*iface_ptr };
            if let (Some(get_utf_len), Some(get_utf16_len), Some(get_utf_region)) = (
                env_table.GetStringUTFLength,
                env_table.GetStringLength,
                env_table.GetStringUTFRegion,
            ) {
                let utf_len = unsafe { get_utf_len(raw_env, raw_str) };
                if utf_len == 0 {
                    return Some(Cow::Borrowed(""));
                }
                if utf_len > 0 && (utf_len as usize) < stack_buf.len() {
                    let utf16_len = unsafe { get_utf16_len(raw_env, raw_str) };
                    unsafe {
                        get_utf_region(
                            raw_env,
                            raw_str,
                            0,
                            utf16_len,
                            stack_buf.as_mut_ptr() as *mut c_char,
                        );
                    }
                    if !env.exception_check().unwrap_or(false) {
                        if let Ok(s) = std::str::from_utf8(&stack_buf[..utf_len as usize]) {
                            return Some(Cow::Borrowed(s));
                        }
                    } else {
                        let _ = env.exception_clear();
                    }
                }
            }
        }
    }

    match env.get_string(input) {
        Ok(java_str) => {
            let owned: String = java_str.into();
            Some(Cow::Owned(owned))
        }
        Err(_) => Some(Cow::Borrowed("")),
    }
}

/// Strictly non-blocking, zero-allocation Brave AdBlock fast path for `shouldInterceptRequest`.
extern "system" fn native_should_block_url_fast(
    mut env: JNIEnv,
    _class: JClass,
    url: JString,
    source_url: JString,
    resource_type: jint,
) -> jboolean {
    let result = catch_unwind(AssertUnwindSafe(|| -> jboolean {
        let Some(app) = ENGINE.get() else {
            return JNI_FALSE;
        };
        if url.is_null() || !app.adblock.is_global_enabled() {
            return JNI_FALSE;
        }
        let mut url_buf = [0u8; ADBLOCK_STACK_BUF_CAP];
        let Some(req_url) = extract_jstring_utf8_into(&mut env, &url, &mut url_buf) else {
            return JNI_FALSE;
        };
        if req_url.is_empty() || !crate::adblock_engine::is_network_scheme(req_url.as_ref()) {
            return JNI_FALSE;
        }
        let mut src_buf = [0u8; ADBLOCK_STACK_BUF_CAP];
        let src_url = if source_url.is_null() {
            Cow::Borrowed("")
        } else {
            extract_jstring_utf8_into(&mut env, &source_url, &mut src_buf)
                .unwrap_or(Cow::Borrowed(""))
        };
        let blocked = app.adblock.try_should_block_request_fast(
            req_url.as_ref(),
            src_url.as_ref(),
            resource_type,
        );
        if blocked {
            JNI_TRUE
        } else {
            JNI_FALSE
        }
    }));

    result.unwrap_or(JNI_FALSE)
}

// ============================================================================
// Cached-MethodID Rust -> Kotlin Upcalls (Zero FindClass / GetStaticMethodID)
// ============================================================================

#[inline]
fn get_cached_env_and_callbacks() -> Result<(jni::AttachGuard<'static>, &'static GlobalRef, &'static CachedJavaCallbacks), String> {
    let Some(vm) = JAVA_VM.get() else {
        return Err("JavaVM unavailable".to_string());
    };
    let Some(bridge_ref) = BRIDGE_CLASS.get() else {
        return Err("NativeRustBridge GlobalRef unavailable".to_string());
    };
    let Some(callbacks) = CACHED_CALLBACKS.get() else {
        return Err("CachedJavaCallbacks unavailable".to_string());
    };
    let env = vm
        .attach_current_thread()
        .map_err(|e| format!("JNI attach failed: {e}"))?;
    Ok((env, bridge_ref, callbacks))
}

/// Calls `NativeRustBridge.fetchYtDlpInfoJsonFromNative(url, processId, strategy)` using the
/// pre-resolved `JStaticMethodID` inside `with_local_frame(16, ...)`.
pub fn fetch_ytdlp_info_json_from_native(
    url: &str,
    process_id: &str,
    strategy: i32,
) -> Result<String, String> {
    let (mut env, bridge_ref, callbacks) = get_cached_env_and_callbacks()?;

    let outcome = env.with_local_frame(16, |env| -> jni::errors::Result<Result<String, String>> {
        let local_obj = env.new_local_ref(bridge_ref.as_obj())?;
        let bridge_class = JClass::from(local_obj);
        let j_url = env.new_string(url)?;
        let j_proc_id = env.new_string(process_id)?;
        let args = [
            jvalue { l: j_url.as_raw() },
            jvalue { l: j_proc_id.as_raw() },
            jvalue { i: strategy as jint },
        ];
        let call_res = unsafe {
            env.call_static_method_unchecked(
                &bridge_class,
                callbacks.fetch_ytdlp_info_json,
                ReturnType::Object,
                &args,
            )
        };
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
            return Ok(Err(
                "Java exception in fetchYtDlpInfoJsonFromNative".to_string(),
            ));
        }
        let val = match call_res {
            Ok(v) => v,
            Err(err) => return Ok(Err(format!("JNI static call failed: {err}"))),
        };
        let obj: JObject = match val.l() {
            Ok(o) => o,
            Err(err) => return Ok(Err(format!("JNI result cast failed: {err}"))),
        };
        if obj.is_null() {
            return Ok(Err("yt-dlp returned null JSON".to_string()));
        }
        let jstr = JString::from(obj);
        let out: String = env
            .get_string(&jstr)
            .map(|s| s.into())
            .unwrap_or_default();
        let trimmed_out = out.trim();
        if trimmed_out == "__YTDLP_CANCELLED__" {
            return Ok(Err("__YTDLP_CANCELLED__".to_string()));
        }
        if let Some(err_detail) = trimmed_out.strip_prefix("__ERR__:") {
            let detail = err_detail.trim();
            if detail == "__YTDLP_CANCELLED__" {
                return Ok(Err("__YTDLP_CANCELLED__".to_string()));
            }
            return Ok(Err(detail.to_string()));
        }
        if trimmed_out.is_empty() {
            return Ok(Err("yt-dlp returned empty JSON output".to_string()));
        }
        Ok(Ok(out))
    });

    match outcome {
        Ok(inner) => inner,
        Err(err) => {
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
            Err(format!("JNI local frame failed: {err}"))
        }
    }
}

/// Calls `NativeRustBridge.runYtDlpTrackDownloadFromNative(...)` using the pre-resolved
/// `JStaticMethodID` inside `with_local_frame(16, ...)`.
pub fn run_ytdlp_track_download_from_native(
    task_id: &str,
    webpage_url: &str,
    format_id: &str,
    output_part_path: &str,
    is_audio: bool,
    headers_json: &str,
) -> Result<(), String> {
    let (mut env, bridge_ref, callbacks) = get_cached_env_and_callbacks()?;

    let outcome = env.with_local_frame(16, |env| -> jni::errors::Result<Result<(), String>> {
        let local_obj = env.new_local_ref(bridge_ref.as_obj())?;
        let bridge_class = JClass::from(local_obj);
        let j_task_id = env.new_string(task_id)?;
        let j_webpage = env.new_string(webpage_url)?;
        let j_format_id = env.new_string(format_id)?;
        let j_out_path = env.new_string(output_part_path)?;
        let j_is_audio: jboolean = if is_audio { JNI_TRUE } else { JNI_FALSE };
        let j_headers_json = env.new_string(headers_json)?;
        let args = [
            jvalue { l: j_task_id.as_raw() },
            jvalue { l: j_webpage.as_raw() },
            jvalue { l: j_format_id.as_raw() },
            jvalue { l: j_out_path.as_raw() },
            jvalue { z: j_is_audio },
            jvalue { l: j_headers_json.as_raw() },
        ];
        let call_res = unsafe {
            env.call_static_method_unchecked(
                &bridge_class,
                callbacks.run_ytdlp_track_download,
                ReturnType::Object,
                &args,
            )
        };
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
            return Ok(Err(
                "Java exception in runYtDlpTrackDownloadFromNative".to_string(),
            ));
        }
        let val = match call_res {
            Ok(v) => v,
            Err(err) => return Ok(Err(format!("JNI static call failed: {err}"))),
        };
        let obj: JObject = match val.l() {
            Ok(o) => o,
            Err(err) => return Ok(Err(format!("JNI result cast failed: {err}"))),
        };
        if obj.is_null() {
            return Ok(Ok(()));
        }
        let jstr = JString::from(obj);
        let msg: String = env
            .get_string(&jstr)
            .map(|s| s.into())
            .unwrap_or_default();
        let trimmed = msg.trim();
        if trimmed.is_empty() {
            Ok(Err("yt-dlp track fallback failed".to_string()))
        } else {
            Ok(Err(trimmed.to_string()))
        }
    });

    match outcome {
        Ok(inner) => inner,
        Err(err) => {
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
            Err(format!("JNI local frame failed: {err}"))
        }
    }
}

/// Calls `NativeRustBridge.cancelYtDlpProcessFromNative(processId)` using the pre-resolved
/// `JStaticMethodID` inside `with_local_frame(16, ...)`.
pub fn cancel_ytdlp_download_from_native(task_id: &str) -> bool {
    let Ok((mut env, bridge_ref, callbacks)) = get_cached_env_and_callbacks() else {
        return false;
    };

    let process_id = if task_id.starts_with("dl_") {
        task_id.to_string()
    } else {
        format!("dl_{task_id}")
    };

    let outcome = env.with_local_frame(16, |env| -> jni::errors::Result<bool> {
        let local_obj = env.new_local_ref(bridge_ref.as_obj())?;
        let bridge_class = JClass::from(local_obj);
        let j_proc_id = env.new_string(&process_id)?;
        let args = [jvalue { l: j_proc_id.as_raw() }];
        let call_res = unsafe {
            env.call_static_method_unchecked(
                &bridge_class,
                callbacks.cancel_ytdlp_process,
                ReturnType::Primitive(Primitive::Void),
                &args,
            )
        };
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
            return Ok(false);
        }
        Ok(call_res.is_ok())
    });

    match outcome {
        Ok(ok) => ok,
        Err(_) => {
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
            warn!("cancelYtDlpProcessFromNative local frame error for {process_id}");
            false
        }
    }
}

/// Calls `NativeRustBridge.setYtDlpVideoPinnedFromNative(videoId, pinned)` using the pre-resolved
/// `JStaticMethodID` inside `with_local_frame(16, ...)`.
pub fn set_ytdlp_video_pinned_from_native(video_id: &str, pinned: bool) {
    let clean_vid = video_id.trim();
    if clean_vid.is_empty() {
        return;
    }
    let Ok((mut env, bridge_ref, callbacks)) = get_cached_env_and_callbacks() else {
        return;
    };

    let outcome = env.with_local_frame(16, |env| -> jni::errors::Result<()> {
        let local_obj = env.new_local_ref(bridge_ref.as_obj())?;
        let bridge_class = JClass::from(local_obj);
        let j_vid = env.new_string(clean_vid)?;
        let j_pinned: jboolean = if pinned { JNI_TRUE } else { JNI_FALSE };
        let args = [
            jvalue { l: j_vid.as_raw() },
            jvalue { z: j_pinned },
        ];
        let _ = unsafe {
            env.call_static_method_unchecked(
                &bridge_class,
                callbacks.set_ytdlp_video_pinned,
                ReturnType::Primitive(Primitive::Void),
                &args,
            )
        };
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        Ok(())
    });

    if outcome.is_err() && env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
}

/// Deserialized response returned by `NativeRustBridge.fetchUrlViaAndroidHttpFromNative`
/// (Android Conscrypt/BoringSSL `HttpURLConnection` fallback).
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AndroidHttpFallbackResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub status: u16,
    #[serde(default)]
    pub final_url: String,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub error: String,
}

/// Panic-safe reverse-JNI bridge into Android's Conscrypt/BoringSSL `HttpURLConnection`
/// (`NativeRustBridge.fetchUrlViaAndroidHttpFromNative(url, headersJson, followRedirects)`).
/// Uses the cached `JavaVM`, RAII `AttachGuard`, and `with_local_frame(16, ...)` with zero
/// `.unwrap()`/`.expect()` on FFI paths.
pub fn invoke_android_http_fallback(
    url: &str,
    headers: &std::collections::HashMap<String, String>,
    follow_redirects: bool,
) -> Result<AndroidHttpFallbackResponse, String> {
    let clean_url = url.trim();
    if clean_url.is_empty() {
        return Err("empty_url".to_string());
    }
    let headers_json = serde_json::to_string(headers).unwrap_or_else(|_| "{}".to_string());

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (mut env, bridge_ref, callbacks) = get_cached_env_and_callbacks()?;
        let Some(method_id) = callbacks.fetch_url_via_android_http else {
            return Err("android_http_callback_unavailable".to_string());
        };

        let outcome = env.with_local_frame(16, |env| -> jni::errors::Result<Result<String, String>> {
            let local_obj = env.new_local_ref(bridge_ref.as_obj())?;
            let bridge_class = JClass::from(local_obj);
            let j_url = env.new_string(clean_url)?;
            let j_headers = env.new_string(&headers_json)?;
            let j_follow: jboolean = if follow_redirects { JNI_TRUE } else { JNI_FALSE };
            let args = [
                jvalue { l: j_url.as_raw() },
                jvalue { l: j_headers.as_raw() },
                jvalue { z: j_follow },
            ];
            let call_res = unsafe {
                env.call_static_method_unchecked(
                    &bridge_class,
                    method_id,
                    ReturnType::Object,
                    &args,
                )
            };
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
                return Ok(Err("java_exception_in_android_http_fallback".to_string()));
            }
            let val = match call_res {
                Ok(v) => v,
                Err(err) => return Ok(Err(format!("jni_static_call_failed:{err}"))),
            };
            let obj: JObject = match val.l() {
                Ok(o) => o,
                Err(err) => return Ok(Err(format!("jni_result_cast_failed:{err}"))),
            };
            if obj.is_null() {
                return Ok(Err("android_http_fallback_returned_null".to_string()));
            }
            let jstr = JString::from(obj);
            let out: String = env.get_string(&jstr).map(|s| s.into()).unwrap_or_default();
            if out.trim().is_empty() {
                return Ok(Err("android_http_fallback_returned_empty".to_string()));
            }
            Ok(Ok(out))
        });

        match outcome {
            Ok(Ok(raw_json)) => serde_json::from_str::<AndroidHttpFallbackResponse>(&raw_json)
                .map_err(|e| format!("android_http_json_parse:{e}")),
            Ok(Err(e)) => Err(e),
            Err(err) => {
                if env.exception_check().unwrap_or(false) {
                    let _ = env.exception_clear();
                }
                Err(format!("jni_local_frame_failed:{err}"))
            }
        }
    }));

    match res {
        Ok(inner) => inner,
        Err(_) => Err("panic_in_android_http_fallback".to_string()),
    }
}

/// JSON response payload returned by `NativeRustBridge.conscryptDownloadToFileFromNative`.
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConscryptDownloadResult {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub status: u16,
    #[serde(default)]
    pub final_url: String,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub bytes_written: u64,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub error: String,
}

/// Panic-safe reverse-JNI bridge streaming a non-YouTube HTTP resource directly to `dest_path`
/// via Android's platform BoringSSL/Conscrypt `HttpURLConnection`, strictly honoring `force_tor`
/// (local Orbot proxy when true, `Proxy.NO_PROXY` when false).
pub fn invoke_conscrypt_download_to_file(
    task_id: &str,
    url: &str,
    headers: &std::collections::HashMap<String, String>,
    dest_path: &str,
    resume_offset: u64,
    force_tor: bool,
) -> Result<ConscryptDownloadResult, String> {
    let clean_url = url.trim();
    if clean_url.is_empty() || dest_path.trim().is_empty() {
        return Err("empty_url_or_dest".to_string());
    }
    let headers_json = serde_json::to_string(headers).unwrap_or_else(|_| "{}".to_string());

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (mut env, bridge_ref, callbacks) = get_cached_env_and_callbacks()?;
        let Some(method_id) = callbacks.conscrypt_download_to_file else {
            return Err("conscrypt_download_callback_unavailable".to_string());
        };

        let outcome = env.with_local_frame(16, |env| -> jni::errors::Result<Result<String, String>> {
            let local_obj = env.new_local_ref(bridge_ref.as_obj())?;
            let bridge_class = JClass::from(local_obj);
            let j_task_id = env.new_string(task_id)?;
            let j_url = env.new_string(clean_url)?;
            let j_headers = env.new_string(&headers_json)?;
            let j_dest = env.new_string(dest_path)?;
            let j_offset: jlong = resume_offset.min(i64::MAX as u64) as jlong;
            let j_tor: jboolean = if force_tor { JNI_TRUE } else { JNI_FALSE };
            let args = [
                jvalue { l: j_task_id.as_raw() },
                jvalue { l: j_url.as_raw() },
                jvalue { l: j_headers.as_raw() },
                jvalue { l: j_dest.as_raw() },
                jvalue { j: j_offset },
                jvalue { z: j_tor },
            ];
            let call_res = unsafe {
                env.call_static_method_unchecked(
                    &bridge_class,
                    method_id,
                    ReturnType::Object,
                    &args,
                )
            };
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
                return Ok(Err("java_exception_in_conscrypt_download".to_string()));
            }
            let val = match call_res {
                Ok(v) => v,
                Err(err) => return Ok(Err(format!("jni_static_call_failed:{err}"))),
            };
            let obj: JObject = match val.l() {
                Ok(o) => o,
                Err(err) => return Ok(Err(format!("jni_result_cast_failed:{err}"))),
            };
            if obj.is_null() {
                return Ok(Err("conscrypt_download_returned_null".to_string()));
            }
            let jstr = JString::from(obj);
            let out: String = env.get_string(&jstr).map(|s| s.into()).unwrap_or_default();
            if out.trim().is_empty() {
                return Ok(Err("conscrypt_download_returned_empty".to_string()));
            }
            Ok(Ok(out))
        });

        match outcome {
            Ok(Ok(raw_json)) => serde_json::from_str::<ConscryptDownloadResult>(&raw_json)
                .map_err(|e| format!("conscrypt_download_json_parse:{e}")),
            Ok(Err(e)) => Err(e),
            Err(err) => {
                if env.exception_check().unwrap_or(false) {
                    let _ = env.exception_clear();
                }
                Err(format!("jni_local_frame_failed:{err}"))
            }
        }
    }));

    match res {
        Ok(inner) => inner,
        Err(_) => Err("panic_in_conscrypt_download".to_string()),
    }
}

/// Non-blocking fire-and-forget Rust -> Kotlin callback requesting a one-shot background EJS
/// bundle pre-warm for an already-cached local `player.js`. Safe to invoke from Tokio workers.
pub fn invoke_prewarm_ejs_bundle(player_hash: &str, player_js_path: &str) {
    let clean_hash = player_hash.trim();
    let clean_path = player_js_path.trim();
    if clean_hash.is_empty() || clean_path.is_empty() {
        return;
    }

    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Ok((mut env, bridge_ref, callbacks)) = get_cached_env_and_callbacks() else {
            return;
        };
        let Some(method_id) = callbacks.prewarm_ejs_bundle else {
            return;
        };
        let res = env.with_local_frame(8, |env| -> jni::errors::Result<()> {
            let local_obj = env.new_local_ref(bridge_ref.as_obj())?;
            let bridge_class = JClass::from(local_obj);
            let j_hash = env.new_string(clean_hash)?;
            let j_path = env.new_string(clean_path)?;
            let args = [
                jvalue { l: j_hash.as_raw() },
                jvalue { l: j_path.as_raw() },
            ];
            let _ = unsafe {
                env.call_static_method_unchecked(
                    &bridge_class,
                    method_id,
                    ReturnType::Primitive(Primitive::Void),
                    &args,
                )
            };
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
            Ok(())
        });
        if res.is_err() && env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
    }));
}

/// Lightweight fire-and-forget notification telling Kotlin to run `MediaScannerConnection.scanFile`
/// after Rust/FFmpeg 8.1.4 finishes writing a final media file.
pub fn notify_download_file_completed(task_id: &str, final_path: &str, mime_type: &str) {
    let clean_path = final_path.trim();
    if clean_path.is_empty() {
        return;
    }

    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Ok((mut env, bridge_ref, callbacks)) = get_cached_env_and_callbacks() else {
            return;
        };
        let Some(method_id) = callbacks.on_download_file_completed else {
            return;
        };
        let res = env.with_local_frame(12, |env| -> jni::errors::Result<()> {
            let local_obj = env.new_local_ref(bridge_ref.as_obj())?;
            let bridge_class = JClass::from(local_obj);
            let j_task_id = env.new_string(task_id)?;
            let j_path = env.new_string(clean_path)?;
            let j_mime = env.new_string(mime_type)?;
            let args = [
                jvalue {
                    l: j_task_id.as_raw(),
                },
                jvalue { l: j_path.as_raw() },
                jvalue { l: j_mime.as_raw() },
            ];
            let _ = unsafe {
                env.call_static_method_unchecked(
                    &bridge_class,
                    method_id,
                    ReturnType::Primitive(Primitive::Void),
                    &args,
                )
            };
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
            Ok(())
        });
        if res.is_err() && env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
    }));
}

// ============================================================================
// Shared JNI Conversion Helpers
// ============================================================================

#[inline]
pub(crate) fn read_jstring(env: &mut JNIEnv, input: &JString) -> Option<String> {
    if input.is_null() {
        return None;
    }
    env.get_string(input).ok().map(|s| s.into())
}

#[inline]
pub(crate) fn vec_to_jbyte_array(env: &JNIEnv, bytes: &[u8]) -> jbyteArray {
    match env.byte_array_from_slice(bytes) {
        Ok(arr) => arr.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[inline]
pub(crate) fn str_to_jstring(env: &JNIEnv, text: &str) -> jstring {
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}
