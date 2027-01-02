#include "hash_engine.hpp"
#include "storage_allocator.hpp"
#include "tool_supervisor.hpp"

#include <android/log.h>
#include <atomic>
#include <cerrno>
#include <cstdint>
#include <cstring>
#include <dlfcn.h>
#include <jni.h>
#include <mutex>
#include <string>
#include <unistd.h>
#include <vector>

#define OFA_EXPORT __attribute__((visibility("default")))

namespace {

constexpr const char* kTag = "OneForAllCppBridge";
std::atomic<JavaVM*> g_java_vm{nullptr};

// RAII JavaVM thread attach/detach guard for native callbacks into JVM.
class JvmThreadScope {
 public:
  explicit JvmThreadScope(JavaVM* vm) noexcept : vm_(vm) {
    if (vm_ == nullptr) return;
    const jint status = vm_->GetEnv(reinterpret_cast<void**>(&env_), JNI_VERSION_1_6);
    if (status == JNI_EDETACHED) {
      JavaVMAttachArgs args{JNI_VERSION_1_6, "oneforall_cpp_jni", nullptr};
      if (vm_->AttachCurrentThread(&env_, &args) == JNI_OK) {
        attached_ = true;
      } else {
        env_ = nullptr;
      }
    } else if (status != JNI_OK) {
      env_ = nullptr;
    }
  }

  ~JvmThreadScope() noexcept {
    if (attached_ && vm_ != nullptr) {
      vm_->DetachCurrentThread();
    }
  }

  JvmThreadScope(const JvmThreadScope&) = delete;
  JvmThreadScope& operator=(const JvmThreadScope&) = delete;

  JNIEnv* env() const noexcept { return env_; }

 private:
  JavaVM* vm_ = nullptr;
  JNIEnv* env_ = nullptr;
  bool attached_ = false;
};

// RAII wrapper for JNI PushLocalFrame / PopLocalFrame.
class ScopedLocalFrame {
 public:
  ScopedLocalFrame(JNIEnv* env, jint capacity) noexcept : env_(env) {
    if (env_ != nullptr) {
      pushed_ = (env_->PushLocalFrame(capacity) == JNI_OK);
    }
  }

  ~ScopedLocalFrame() noexcept {
    if (pushed_ && env_ != nullptr) {
      env_->PopLocalFrame(nullptr);
    }
  }

  ScopedLocalFrame(const ScopedLocalFrame&) = delete;
  ScopedLocalFrame& operator=(const ScopedLocalFrame&) = delete;

  bool ok() const noexcept { return pushed_; }

  jobject PopWithResult(jobject result) noexcept {
    if (pushed_ && env_ != nullptr) {
      pushed_ = false;
      return env_->PopLocalFrame(result);
    }
    return result;
  }

 private:
  JNIEnv* env_ = nullptr;
  bool pushed_ = false;
};

// RAII wrapper for JNI GetStringUTFChars / ReleaseStringUTFChars with null safety.
class ScopedUtf8String {
 public:
  ScopedUtf8String(JNIEnv* env, jstring jstr) noexcept : env_(env), jstr_(jstr) {
    if (env_ != nullptr && jstr_ != nullptr) {
      chars_ = env_->GetStringUTFChars(jstr_, nullptr);
      if (chars_ != nullptr) {
        byte_len_ = env_->GetStringUTFLength(jstr_);
      }
    }
  }

  ~ScopedUtf8String() noexcept {
    if (env_ != nullptr && jstr_ != nullptr && chars_ != nullptr) {
      env_->ReleaseStringUTFChars(jstr_, chars_);
    }
  }

  ScopedUtf8String(const ScopedUtf8String&) = delete;
  ScopedUtf8String& operator=(const ScopedUtf8String&) = delete;

  bool valid() const noexcept { return chars_ != nullptr; }
  bool non_empty() const noexcept { return chars_ != nullptr && byte_len_ > 0; }
  std::string ToString() const {
    return chars_ != nullptr ? std::string(chars_, static_cast<size_t>(byte_len_)) : std::string();
  }

 private:
  JNIEnv* env_ = nullptr;
  jstring jstr_ = nullptr;
  const char* chars_ = nullptr;
  jsize byte_len_ = 0;
};

// RAII wrapper for JNI byte[] pinning.
class ScopedByteArray {
 public:
  ScopedByteArray(JNIEnv* env, jbyteArray array, jint release_mode) noexcept
      : env_(env), array_(array), release_mode_(release_mode) {
    if (env_ != nullptr && array_ != nullptr) {
      length_ = env_->GetArrayLength(array_);
      data_ = env_->GetByteArrayElements(array_, nullptr);
    }
  }

  ~ScopedByteArray() noexcept {
    if (env_ != nullptr && array_ != nullptr && data_ != nullptr) {
      env_->ReleaseByteArrayElements(array_, data_, release_mode_);
    }
  }

  ScopedByteArray(const ScopedByteArray&) = delete;
  ScopedByteArray& operator=(const ScopedByteArray&) = delete;

  bool valid() const noexcept { return data_ != nullptr; }
  jsize length() const noexcept { return length_; }
  jbyte* data() const noexcept { return data_; }

 private:
  JNIEnv* env_ = nullptr;
  jbyteArray array_ = nullptr;
  jint release_mode_ = JNI_ABORT;
  jsize length_ = 0;
  jbyte* data_ = nullptr;
};

int32_t CopyDigestToBuffer(const std::string& digest, char* out_buf, size_t out_cap) noexcept {
  if (out_buf == nullptr || out_cap <= digest.size()) {
    return -ENOSPC;
  }
  std::memcpy(out_buf, digest.data(), digest.size());
  out_buf[digest.size()] = '\0';
  return static_cast<int32_t>(digest.size());
}

using FfmpegMuxFn = int32_t (*)(const char*, const char*, const char*, const char*, int32_t,
                                void (*)(void*, double, int64_t, int64_t),
                                int (*)(void*), void*, void*);

FfmpegMuxFn ResolveFfmpegMuxFn() noexcept {
  static std::once_flag s_once;
  static FfmpegMuxFn s_fn = nullptr;
  std::call_once(s_once, []() noexcept {
    void* handle = ::dlopen("liboneforall_ffmpeg.so", RTLD_NOW | RTLD_LOCAL);
    if (handle != nullptr) {
      s_fn = reinterpret_cast<FfmpegMuxFn>(::dlsym(handle, "ofa_ffmpeg_mux_adaptive"));
    }
    if (s_fn == nullptr) {
      __android_log_print(ANDROID_LOG_WARN, kTag,
                          "liboneforall_ffmpeg.so / ofa_ffmpeg_mux_adaptive unavailable: %s",
                          ::dlerror());
    }
  });
  return s_fn;
}

}  // namespace

// ============================================================================
// Direct C-ABI Exports for Rust (liboneforall_rust.so) — Zero JVM Round-Trip
// ============================================================================
extern "C" {

OFA_EXPORT int64_t ofa_preallocate_file(const char* path, int64_t total_size) {
  try {
    if (path == nullptr || path[0] == '\0' || total_size < 0) {
      return -EINVAL;
    }
    const auto res =
        oneforall::StorageAllocator::Instance().OpenAndPreallocate(std::string(path), total_size);
    return res.err_code == 0 ? res.handle_id : static_cast<int64_t>(res.err_code);
  } catch (...) {
    return -EIO;
  }
}

OFA_EXPORT int64_t ofa_attach_fd_preallocate(int32_t raw_fd, int32_t take_ownership,
                                             int64_t total_size) {
  try {
    if (raw_fd < 0 || total_size < 0) {
      return -EINVAL;
    }
    const auto res = oneforall::StorageAllocator::Instance().AttachFdAndPreallocate(
        raw_fd, take_ownership != 0, total_size);
    return res.err_code == 0 ? res.handle_id : static_cast<int64_t>(res.err_code);
  } catch (...) {
    return -EIO;
  }
}

OFA_EXPORT int64_t ofa_pwrite_offset(int64_t handle_id, int64_t offset, const uint8_t* data,
                                     size_t len) {
  try {
    return oneforall::StorageAllocator::Instance().PwriteOffset(handle_id, offset, data, len);
  } catch (...) {
    return -EIO;
  }
}

OFA_EXPORT int64_t ofa_pread_offset(int64_t handle_id, int64_t offset, uint8_t* out_buf,
                                    size_t len) {
  try {
    return oneforall::StorageAllocator::Instance().PreadOffset(handle_id, offset, out_buf, len);
  } catch (...) {
    return -EIO;
  }
}

OFA_EXPORT int32_t ofa_fsync_file(int64_t handle_id) {
  try {
    return oneforall::StorageAllocator::Instance().FsyncHandle(handle_id);
  } catch (...) {
    return -EIO;
  }
}

OFA_EXPORT int32_t ofa_close_file(int64_t handle_id) {
  try {
    return oneforall::StorageAllocator::Instance().CloseHandle(handle_id);
  } catch (...) {
    return -EIO;
  }
}

OFA_EXPORT int32_t ofa_hash_range(int64_t handle_id, int64_t offset, int64_t length,
                                  int32_t algorithm, char* out_hex_buf, size_t out_hex_cap) {
  try {
    oneforall::HashAlgorithm alg{};
    if (!oneforall::HashEngine::TryParseAlgorithm(algorithm, alg)) {
      return -EINVAL;
    }
    const auto res = oneforall::HashEngine::HashHandleRange(
        oneforall::StorageAllocator::Instance(), handle_id, offset, length, alg);
    if (res.err_code != 0) {
      return res.err_code;
    }
    return CopyDigestToBuffer(res.hex_digest, out_hex_buf, out_hex_cap);
  } catch (...) {
    return -EIO;
  }
}

OFA_EXPORT int32_t ofa_hash_file(const char* path, int64_t offset, int64_t length,
                                 int32_t algorithm, char* out_hex_buf, size_t out_hex_cap) {
  try {
    if (path == nullptr || path[0] == '\0') {
      return -EINVAL;
    }
    oneforall::HashAlgorithm alg{};
    if (!oneforall::HashEngine::TryParseAlgorithm(algorithm, alg)) {
      return -EINVAL;
    }
    const auto res =
        oneforall::HashEngine::HashFileRange(std::string(path), offset, length, alg);
    if (res.err_code != 0) {
      return res.err_code;
    }
    return CopyDigestToBuffer(res.hex_digest, out_hex_buf, out_hex_cap);
  } catch (...) {
    return -EIO;
  }
}

OFA_EXPORT int32_t ofa_mmap_stream_hash(const char* path, int64_t offset, int64_t length,
                                        int32_t algorithm, char* out_hex_buf, size_t out_hex_cap) {
  try {
    if (path == nullptr || path[0] == '\0') {
      return -EINVAL;
    }
    oneforall::HashAlgorithm alg{};
    if (!oneforall::HashEngine::TryParseAlgorithm(algorithm, alg)) {
      return -EINVAL;
    }
    const auto res =
        oneforall::HashEngine::MmapStreamHashFile(std::string(path), offset, length, alg);
    if (res.err_code != 0) {
      return res.err_code;
    }
    return CopyDigestToBuffer(res.hex_digest, out_hex_buf, out_hex_cap);
  } catch (...) {
    return -EIO;
  }
}

OFA_EXPORT int32_t ofa_verify_hash_range(int64_t handle_id, int64_t offset, int64_t length,
                                         int32_t algorithm, const char* expected_hex) {
  try {
    if (expected_hex == nullptr || expected_hex[0] == '\0') {
      return -EINVAL;
    }
    oneforall::HashAlgorithm alg{};
    if (!oneforall::HashEngine::TryParseAlgorithm(algorithm, alg)) {
      return -EINVAL;
    }
    const auto res = oneforall::HashEngine::HashHandleRange(
        oneforall::StorageAllocator::Instance(), handle_id, offset, length, alg);
    if (res.err_code != 0) {
      return res.err_code;
    }
    return oneforall::HashEngine::ConstantTimeHexEquals(res.hex_digest, expected_hex) ? 1 : 0;
  } catch (...) {
    return -EIO;
  }
}

OFA_EXPORT uint32_t ofa_crc32c_buffer(const uint8_t* data, size_t len, uint32_t initial_crc) {
  try {
    return oneforall::HashEngine::Crc32cBuffer(data, len, initial_crc);
  } catch (...) {
    return initial_crc;
  }
}

OFA_EXPORT uint32_t ofa_crc32c_combine(uint32_t crc1, uint32_t crc2, uint64_t len2) {
  try {
    return oneforall::HashEngine::Crc32cCombine(crc1, crc2, len2);
  } catch (...) {
    return crc1 ^ crc2;
  }
}

OFA_EXPORT int64_t ofa_spawn_tool(const char* executable, const char* const* argv, size_t argc,
                                  const char* working_dir, int32_t use_orbot_proxy,
                                  uint16_t orbot_socks_port, uint16_t orbot_http_port) {
  try {
    if (executable == nullptr || executable[0] == '\0') {
      return -EINVAL;
    }
    oneforall::ToolSpawnRequest req{};
    req.executable_path = executable;
    if (argv != nullptr && argc > 0) {
      req.args.reserve(argc);
      for (size_t i = 0; i < argc; ++i) {
        if (argv[i] != nullptr) {
          req.args.emplace_back(argv[i]);
        }
      }
    }
    if (working_dir != nullptr && working_dir[0] != '\0') {
      req.working_dir = working_dir;
    }
    req.use_orbot_proxy = (use_orbot_proxy != 0);
    req.orbot_socks_port = orbot_socks_port > 0 ? orbot_socks_port : 9050;
    req.orbot_http_port = orbot_http_port > 0 ? orbot_http_port : 8118;

    return oneforall::ToolSupervisor::Instance().SpawnTool(req);
  } catch (...) {
    return -EIO;
  }
}

OFA_EXPORT int32_t ofa_poll_tool_output(int64_t proc_id, char* out_buf, size_t out_cap) {
  try {
    if (out_buf == nullptr || out_cap == 0) {
      return -EINVAL;
    }
    std::string drained;
    const int32_t rc =
        oneforall::ToolSupervisor::Instance().PollOutput(proc_id, drained, out_cap - 1);
    if (rc < 0) {
      return rc;
    }
    const size_t copy_len = drained.size() < (out_cap - 1) ? drained.size() : (out_cap - 1);
    if (copy_len > 0) {
      std::memcpy(out_buf, drained.data(), copy_len);
    }
    out_buf[copy_len] = '\0';
    return static_cast<int32_t>(copy_len);
  } catch (...) {
    return -EIO;
  }
}

OFA_EXPORT int32_t ofa_get_tool_status(int64_t proc_id, int32_t* out_running,
                                       int32_t* out_exit_code) {
  try {
    const auto status = oneforall::ToolSupervisor::Instance().GetStatus(proc_id);
    if (!status.exists) {
      return -ESRCH;
    }
    if (out_running != nullptr) {
      *out_running = status.running ? 1 : 0;
    }
    if (out_exit_code != nullptr) {
      *out_exit_code = status.exit_code;
    }
    return 0;
  } catch (...) {
    return -EIO;
  }
}

OFA_EXPORT int32_t ofa_cancel_tool(int64_t proc_id, int32_t grace_timeout_ms) {
  try {
    return oneforall::ToolSupervisor::Instance().CancelTool(proc_id, grace_timeout_ms);
  } catch (...) {
    return -EIO;
  }
}

OFA_EXPORT int32_t ofa_reap_tool(int64_t proc_id) {
  try {
    return oneforall::ToolSupervisor::Instance().ReapAndForget(proc_id);
  } catch (...) {
    return -EIO;
  }
}

OFA_EXPORT void ofa_cancel_all_tools(void) {
  try {
    oneforall::ToolSupervisor::Instance().CancelAll(1000);
  } catch (...) {
    // Never propagate exceptions across C ABI
  }
}

OFA_EXPORT int64_t ofa_get_page_size(void) {
  try {
    const long ps = ::sysconf(_SC_PAGESIZE);
    return ps > 0 ? static_cast<int64_t>(ps) : 16384;
  } catch (...) {
    return 16384;
  }
}

OFA_EXPORT int32_t ofa_mux_adaptive_files(const char* video_path, const char* audio_path,
                                          const char* output_path, int32_t /*is_webm*/) {
  try {
    if (video_path == nullptr || video_path[0] == '\0' || audio_path == nullptr ||
        audio_path[0] == '\0' || output_path == nullptr || output_path[0] == '\0') {
      return -EINVAL;
    }
    const FfmpegMuxFn fn = ResolveFfmpegMuxFn();
    if (fn == nullptr) {
      return -ENOSYS;
    }
    return fn(video_path, audio_path, output_path, nullptr, 1, nullptr, nullptr, nullptr, nullptr);
  } catch (...) {
    return -EIO;
  }
}

// ============================================================================
// JNI Lifecycle & Exports for com.oneforall.oneforall.nativebridge.NativeCppBridge
// ============================================================================

JNIEXPORT jint JNICALL JNI_OnLoad(JavaVM* vm, void* /*reserved*/) {
  try {
    if (vm == nullptr) {
      return JNI_ERR;
    }
    g_java_vm.store(vm, std::memory_order_release);
    JvmThreadScope scope(vm);
    if (scope.env() == nullptr) {
      return JNI_ERR;
    }
    __android_log_print(ANDROID_LOG_INFO, kTag,
                        "liboneforall_cpp loaded (C++20, page_size=%ld bytes)",
                        ::sysconf(_SC_PAGESIZE));
    return JNI_VERSION_1_6;
  } catch (...) {
    return JNI_ERR;
  }
}

JNIEXPORT void JNICALL JNI_OnUnload(JavaVM* /*vm*/, void* /*reserved*/) {
  try {
    oneforall::ToolSupervisor::Instance().CancelAll(500);
    oneforall::StorageAllocator::Instance().CloseAll();
    g_java_vm.store(nullptr, std::memory_order_release);
  } catch (...) {
    // Ignore teardown exceptions
  }
}

JNIEXPORT jlong JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativePreallocateFile(
    JNIEnv* env, jclass /*clazz*/, jstring jpath, jlong total_bytes) {
  try {
    if (env == nullptr || jpath == nullptr || total_bytes < 0) {
      return -EINVAL;
    }
    ScopedLocalFrame frame(env, 8);
    if (!frame.ok()) return -ENOMEM;

    ScopedUtf8String path(env, jpath);
    if (!path.non_empty()) {
      return -EINVAL;
    }

    const auto res = oneforall::StorageAllocator::Instance().OpenAndPreallocate(
        path.ToString(), static_cast<int64_t>(total_bytes));
    return res.err_code == 0 ? static_cast<jlong>(res.handle_id)
                             : static_cast<jlong>(res.err_code);
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Exception in nativePreallocateFile");
    return -EIO;
  }
}

JNIEXPORT jlong JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativeAttachFdPreallocate(
    JNIEnv* /*env*/, jclass /*clazz*/, jint raw_fd, jboolean take_ownership, jlong total_bytes) {
  try {
    if (raw_fd < 0 || total_bytes < 0) {
      return -EINVAL;
    }
    const auto res = oneforall::StorageAllocator::Instance().AttachFdAndPreallocate(
        static_cast<int>(raw_fd), take_ownership == JNI_TRUE, static_cast<int64_t>(total_bytes));
    return res.err_code == 0 ? static_cast<jlong>(res.handle_id)
                             : static_cast<jlong>(res.err_code);
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Exception in nativeAttachFdPreallocate");
    return -EIO;
  }
}

JNIEXPORT jlong JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativePwriteOffset(
    JNIEnv* env, jclass /*clazz*/, jlong handle_id, jlong offset, jbyteArray jdata, jint data_offset,
    jint length) {
  try {
    if (env == nullptr || jdata == nullptr || offset < 0 || data_offset < 0 || length < 0) {
      return -EINVAL;
    }
    if (length == 0) {
      return 0;
    }
    ScopedByteArray bytes(env, jdata, JNI_ABORT);
    if (!bytes.valid() || data_offset > bytes.length() || length > (bytes.length() - data_offset)) {
      return -EINVAL;
    }

    const auto* ptr = reinterpret_cast<const uint8_t*>(bytes.data() + data_offset);
    return static_cast<jlong>(oneforall::StorageAllocator::Instance().PwriteOffset(
        static_cast<int64_t>(handle_id), static_cast<int64_t>(offset), ptr,
        static_cast<size_t>(length)));
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Exception in nativePwriteOffset");
    return -EIO;
  }
}

JNIEXPORT jlong JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativePreadOffset(
    JNIEnv* env, jclass /*clazz*/, jlong handle_id, jlong offset, jbyteArray jbuffer,
    jint buffer_offset, jint length) {
  try {
    if (env == nullptr || jbuffer == nullptr || offset < 0 || buffer_offset < 0 || length < 0) {
      return -EINVAL;
    }
    if (length == 0) {
      return 0;
    }
    ScopedByteArray bytes(env, jbuffer, 0);
    if (!bytes.valid() || buffer_offset > bytes.length() ||
        length > (bytes.length() - buffer_offset)) {
      return -EINVAL;
    }

    auto* ptr = reinterpret_cast<uint8_t*>(bytes.data() + buffer_offset);
    return static_cast<jlong>(oneforall::StorageAllocator::Instance().PreadOffset(
        static_cast<int64_t>(handle_id), static_cast<int64_t>(offset), ptr,
        static_cast<size_t>(length)));
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Exception in nativePreadOffset");
    return -EIO;
  }
}

JNIEXPORT jint JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativeFsyncFile(
    JNIEnv* /*env*/, jclass /*clazz*/, jlong handle_id) {
  try {
    return static_cast<jint>(
        oneforall::StorageAllocator::Instance().FsyncHandle(static_cast<int64_t>(handle_id)));
  } catch (...) {
    return -EIO;
  }
}

JNIEXPORT jint JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativeCloseFile(
    JNIEnv* /*env*/, jclass /*clazz*/, jlong handle_id) {
  try {
    return static_cast<jint>(
        oneforall::StorageAllocator::Instance().CloseHandle(static_cast<int64_t>(handle_id)));
  } catch (...) {
    return -EIO;
  }
}

JNIEXPORT jstring JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativeHashHandleRange(
    JNIEnv* env, jclass /*clazz*/, jlong handle_id, jlong offset, jlong length, jint algorithm) {
  try {
    if (env == nullptr || offset < 0) {
      return nullptr;
    }
    oneforall::HashAlgorithm alg{};
    if (!oneforall::HashEngine::TryParseAlgorithm(static_cast<int32_t>(algorithm), alg)) {
      return nullptr;
    }

    ScopedLocalFrame frame(env, 8);
    if (!frame.ok()) return nullptr;

    const auto res = oneforall::HashEngine::HashHandleRange(
        oneforall::StorageAllocator::Instance(), static_cast<int64_t>(handle_id),
        static_cast<int64_t>(offset), static_cast<int64_t>(length), alg);
    if (res.err_code != 0) {
      return nullptr;
    }

    jstring out = env->NewStringUTF(res.hex_digest.c_str());
    return static_cast<jstring>(frame.PopWithResult(out));
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Exception in nativeHashHandleRange");
    return nullptr;
  }
}

JNIEXPORT jstring JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativeHashFile(
    JNIEnv* env, jclass /*clazz*/, jstring jpath, jlong offset, jlong length, jint algorithm) {
  try {
    if (env == nullptr || jpath == nullptr || offset < 0) {
      return nullptr;
    }
    oneforall::HashAlgorithm alg{};
    if (!oneforall::HashEngine::TryParseAlgorithm(static_cast<int32_t>(algorithm), alg)) {
      return nullptr;
    }

    ScopedLocalFrame frame(env, 8);
    if (!frame.ok()) return nullptr;

    ScopedUtf8String path(env, jpath);
    if (!path.non_empty()) {
      return nullptr;
    }

    const auto res = oneforall::HashEngine::HashFileRange(
        path.ToString(), static_cast<int64_t>(offset), static_cast<int64_t>(length), alg);
    if (res.err_code != 0) {
      return nullptr;
    }

    jstring out = env->NewStringUTF(res.hex_digest.c_str());
    return static_cast<jstring>(frame.PopWithResult(out));
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Exception in nativeHashFile");
    return nullptr;
  }
}

JNIEXPORT jboolean JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativeVerifyFileChecksum(
    JNIEnv* env, jclass /*clazz*/, jstring jpath, jint algorithm, jstring jexpected_hex) {
  try {
    if (env == nullptr || jpath == nullptr || jexpected_hex == nullptr) {
      return JNI_FALSE;
    }
    oneforall::HashAlgorithm alg{};
    if (!oneforall::HashEngine::TryParseAlgorithm(static_cast<int32_t>(algorithm), alg)) {
      return JNI_FALSE;
    }

    ScopedLocalFrame frame(env, 8);
    if (!frame.ok()) return JNI_FALSE;

    ScopedUtf8String path(env, jpath);
    ScopedUtf8String expected(env, jexpected_hex);
    if (!path.non_empty() || !expected.non_empty()) {
      return JNI_FALSE;
    }

    const auto res = oneforall::HashEngine::HashFileRange(path.ToString(), 0, -1, alg);
    if (res.err_code != 0) {
      return JNI_FALSE;
    }
    return oneforall::HashEngine::ConstantTimeHexEquals(res.hex_digest, expected.ToString())
               ? JNI_TRUE
               : JNI_FALSE;
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Exception in nativeVerifyFileChecksum");
    return JNI_FALSE;
  }
}

JNIEXPORT jint JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativeCrc32cBuffer(
    JNIEnv* env, jclass /*clazz*/, jbyteArray jdata, jint data_offset, jint length,
    jint initial_crc) {
  try {
    if (env == nullptr || jdata == nullptr || data_offset < 0 || length < 0) {
      return initial_crc;
    }
    if (length == 0) {
      return initial_crc;
    }
    ScopedByteArray bytes(env, jdata, JNI_ABORT);
    if (!bytes.valid() || data_offset > bytes.length() || length > (bytes.length() - data_offset)) {
      return initial_crc;
    }
    const auto* ptr = reinterpret_cast<const uint8_t*>(bytes.data() + data_offset);
    const uint32_t out = oneforall::HashEngine::Crc32cBuffer(
        ptr, static_cast<size_t>(length), static_cast<uint32_t>(initial_crc));
    return static_cast<jint>(out);
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Exception in nativeCrc32cBuffer");
    return initial_crc;
  }
}

JNIEXPORT jint JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativeCrc32cCombine(
    JNIEnv* /*env*/, jclass /*clazz*/, jint crc1, jint crc2, jlong len2) {
  try {
    if (len2 <= 0) {
      return crc1;
    }
    const uint32_t combined = oneforall::HashEngine::Crc32cCombine(
        static_cast<uint32_t>(crc1), static_cast<uint32_t>(crc2), static_cast<uint64_t>(len2));
    return static_cast<jint>(combined);
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Exception in nativeCrc32cCombine");
    return crc1;
  }
}

JNIEXPORT jstring JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativeMmapStreamHash(
    JNIEnv* env, jclass /*clazz*/, jstring jpath, jlong offset, jlong length, jint algorithm) {
  try {
    if (env == nullptr || jpath == nullptr || offset < 0) {
      return nullptr;
    }
    oneforall::HashAlgorithm alg{};
    if (!oneforall::HashEngine::TryParseAlgorithm(algorithm, alg)) {
      return nullptr;
    }
    ScopedUtf8String path(env, jpath);
    if (!path.non_empty()) {
      return nullptr;
    }
    const auto res = oneforall::HashEngine::MmapStreamHashFile(
        path.ToString(), static_cast<int64_t>(offset), static_cast<int64_t>(length), alg);
    if (res.err_code != 0) {
      return nullptr;
    }
    return env->NewStringUTF(res.hex_digest.c_str());
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Exception in nativeMmapStreamHash");
    return nullptr;
  }
}

JNIEXPORT jlong JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativeSpawnTool(
    JNIEnv* env, jclass /*clazz*/, jstring jexecutable, jobjectArray jargs, jstring jworking_dir,
    jboolean use_orbot_proxy, jint orbot_socks_port, jint orbot_http_port) {
  try {
    if (env == nullptr || jexecutable == nullptr) {
      return -EINVAL;
    }

    ScopedLocalFrame frame(env, 32);
    if (!frame.ok()) return -ENOMEM;

    ScopedUtf8String exe(env, jexecutable);
    if (!exe.non_empty()) {
      return -EINVAL;
    }

    oneforall::ToolSpawnRequest req{};
    req.executable_path = exe.ToString();

    if (jargs != nullptr) {
      const jsize count = env->GetArrayLength(jargs);
      req.args.reserve(static_cast<size_t>(count));
      for (jsize i = 0; i < count; ++i) {
        jobject elem = env->GetObjectArrayElement(jargs, i);
        if (elem != nullptr) {
          auto jarg = static_cast<jstring>(elem);
          ScopedUtf8String arg_utf8(env, jarg);
          if (arg_utf8.valid()) {
            req.args.push_back(arg_utf8.ToString());
          }
          env->DeleteLocalRef(elem);
        }
      }
    }

    if (jworking_dir != nullptr) {
      ScopedUtf8String workdir(env, jworking_dir);
      if (workdir.non_empty()) {
        req.working_dir = workdir.ToString();
      }
    }

    req.use_orbot_proxy = (use_orbot_proxy == JNI_TRUE);
    req.orbot_socks_port =
        (orbot_socks_port > 0 && orbot_socks_port <= 65535)
            ? static_cast<uint16_t>(orbot_socks_port)
            : 9050;
    req.orbot_http_port =
        (orbot_http_port > 0 && orbot_http_port <= 65535)
            ? static_cast<uint16_t>(orbot_http_port)
            : 8118;

    return static_cast<jlong>(oneforall::ToolSupervisor::Instance().SpawnTool(req));
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Exception in nativeSpawnTool");
    return -EIO;
  }
}

JNIEXPORT jstring JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativePollToolOutput(
    JNIEnv* env, jclass /*clazz*/, jlong proc_id, jint max_bytes) {
  try {
    if (env == nullptr || max_bytes <= 0) {
      return nullptr;
    }
    ScopedLocalFrame frame(env, 8);
    if (!frame.ok()) return nullptr;

    std::string drained;
    const int32_t rc = oneforall::ToolSupervisor::Instance().PollOutput(
        static_cast<int64_t>(proc_id), drained, static_cast<size_t>(max_bytes));
    if (rc < 0) {
      return nullptr;
    }

    jstring out = env->NewStringUTF(drained.c_str());
    return static_cast<jstring>(frame.PopWithResult(out));
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Exception in nativePollToolOutput");
    return nullptr;
  }
}

JNIEXPORT jint JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativeGetToolExitCode(
    JNIEnv* /*env*/, jclass /*clazz*/, jlong proc_id) {
  try {
    const auto status =
        oneforall::ToolSupervisor::Instance().GetStatus(static_cast<int64_t>(proc_id));
    if (!status.exists) {
      return -ESRCH;
    }
    if (status.running) {
      return -EAGAIN;  // Still running
    }
    return static_cast<jint>(status.exit_code);
  } catch (...) {
    return -EIO;
  }
}

JNIEXPORT jint JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativeCancelTool(
    JNIEnv* /*env*/, jclass /*clazz*/, jlong proc_id, jint grace_timeout_ms) {
  try {
    return static_cast<jint>(oneforall::ToolSupervisor::Instance().CancelTool(
        static_cast<int64_t>(proc_id), static_cast<int32_t>(grace_timeout_ms)));
  } catch (...) {
    return -EIO;
  }
}

JNIEXPORT jint JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativeReapTool(
    JNIEnv* /*env*/, jclass /*clazz*/, jlong proc_id) {
  try {
    return static_cast<jint>(
        oneforall::ToolSupervisor::Instance().ReapAndForget(static_cast<int64_t>(proc_id)));
  } catch (...) {
    return -EIO;
  }
}

JNIEXPORT void JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativeCancelAllTools(
    JNIEnv* /*env*/, jclass /*clazz*/) {
  try {
    oneforall::ToolSupervisor::Instance().CancelAll(1000);
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Exception in nativeCancelAllTools");
  }
}

JNIEXPORT jlong JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativeGetPageSizeBytes(
    JNIEnv* /*env*/, jclass /*clazz*/) {
  try {
    const long ps = ::sysconf(_SC_PAGESIZE);
    return ps > 0 ? static_cast<jlong>(ps) : 16384;
  } catch (...) {
    return 16384;
  }
}

JNIEXPORT jint JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeCppBridge_nativeMuxAdaptiveFiles(
    JNIEnv* env, jclass /*clazz*/, jstring jvideo_path, jstring jaudio_path, jstring joutput_path,
    jboolean /*is_webm*/) {
  try {
    if (env == nullptr || jvideo_path == nullptr || jaudio_path == nullptr ||
        joutput_path == nullptr) {
      return -EINVAL;
    }
    ScopedLocalFrame frame(env, 8);
    if (!frame.ok()) {
      return -ENOMEM;
    }

    ScopedUtf8String video_path(env, jvideo_path);
    ScopedUtf8String audio_path(env, jaudio_path);
    ScopedUtf8String output_path(env, joutput_path);
    if (!video_path.non_empty() || !audio_path.non_empty() || !output_path.non_empty()) {
      return -EINVAL;
    }

    const FfmpegMuxFn fn = ResolveFfmpegMuxFn();
    if (fn == nullptr) {
      return -ENOSYS;
    }
    return static_cast<jint>(fn(
        video_path.ToString().c_str(),
        audio_path.ToString().c_str(),
        output_path.ToString().c_str(),
        nullptr,
        1,
        nullptr,
        nullptr,
        nullptr,
        nullptr));
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Exception in nativeMuxAdaptiveFiles");
    return -EIO;
  }
}

}  // extern "C"
