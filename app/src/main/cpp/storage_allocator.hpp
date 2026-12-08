#pragma once

#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <shared_mutex>
#include <string>
#include <unistd.h>

namespace oneforall {

// RAII owner for a POSIX file descriptor; never copies, always closes on destruction.
class UniqueFd {
 public:
  UniqueFd() noexcept = default;
  explicit UniqueFd(int fd) noexcept : fd_(fd) {}
  ~UniqueFd() noexcept { Reset(); }

  UniqueFd(const UniqueFd&) = delete;
  UniqueFd& operator=(const UniqueFd&) = delete;

  UniqueFd(UniqueFd&& other) noexcept : fd_(other.Release()) {}
  UniqueFd& operator=(UniqueFd&& other) noexcept {
    if (this != &other) {
      Reset(other.Release());
    }
    return *this;
  }

  int get() const noexcept { return fd_; }
  bool valid() const noexcept { return fd_ >= 0; }

  int Release() noexcept {
    int old = fd_;
    fd_ = -1;
    return old;
  }

  void Reset(int new_fd = -1) noexcept {
    if (fd_ >= 0) {
      ::close(fd_);
    }
    fd_ = new_fd;
  }

 private:
  int fd_ = -1;
};

enum class PreallocateMode : int32_t {
  kNone = 0,
  kFallocate = 1,
  kPosixFallocate = 2,
  kSparseFtruncate = 3,
};

struct StorageOpenResult {
  int64_t handle_id = -1;
  int32_t err_code = 0;  // 0 on success, negative errno on failure
  PreallocateMode mode = PreallocateMode::kNone;
};

// High-concurrency direct byte-offset file allocator with permanent in-place pre-allocation.
// Uses a shared_mutex for non-blocking parallel fd-table reads across up to 32 segment workers
// while executing pwrite64/pread64 completely lock-free outside the table lock.
// Supports files >4 GB via 64-bit offsets (off64_t / int64_t) across arm64-v8a and armeabi-v7a.
class StorageAllocator {
 public:
  static constexpr size_t kMaxOpenFiles = 512;
  static constexpr const char* kDefaultDownloadDir = "/storage/emulated/0/Download/One for all";

  static StorageAllocator& Instance() noexcept;

  StorageAllocator() noexcept = default;
  ~StorageAllocator() noexcept;

  StorageAllocator(const StorageAllocator&) = delete;
  StorageAllocator& operator=(const StorageAllocator&) = delete;

  // Opens or creates target path (creating missing parent directories) and permanently
  // pre-allocates total_size bytes in-place (fallocate -> posix_fallocate -> ftruncate64).
  StorageOpenResult OpenAndPreallocate(const std::string& path, int64_t total_size) noexcept;

  // Attaches an Android SAF / ContentResolver POSIX fd (duplicating with FD_CLOEXEC unless
  // take_ownership is true) and permanently pre-allocates total_size bytes in-place.
  StorageOpenResult AttachFdAndPreallocate(int raw_fd, bool take_ownership,
                                           int64_t total_size) noexcept;

  // Thread-safe direct byte-offset write via pwrite64 with zero exclusive mutex contention.
  // Returns bytes written (>= 0) or negative errno on error.
  int64_t PwriteOffset(int64_t handle_id, int64_t offset, const uint8_t* data,
                       size_t len) noexcept;

  // Thread-safe direct byte-offset read via pread64 with zero exclusive mutex contention.
  // Returns bytes read (>= 0, 0 on EOF) or negative errno on error.
  int64_t PreadOffset(int64_t handle_id, int64_t offset, uint8_t* buffer,
                      size_t len) noexcept;

  // Flushes file metadata and data blocks to storage without closing the handle.
  int32_t FsyncHandle(int64_t handle_id) noexcept;

  // Drains active concurrent I/O operations on handle_id, fsyncs, and closes the fd via RAII.
  int32_t CloseHandle(int64_t handle_id) noexcept;

  // Queries current file size via fstat64 on an open handle. Returns size >= 0 or negative errno.
  int64_t GetHandleFileSize(int64_t handle_id) noexcept;

  // Closes all open handles (called during process shutdown/teardown).
  void CloseAll() noexcept;

 private:
  static constexpr uint32_t kClosingBit = 0x80000000u;
  static constexpr uint32_t kActiveMask = 0x7FFFFFFFu;

  struct alignas(64) Slot {
    std::atomic<uint32_t> state{0};        // 0 = free, 1 = initializing, 2 = active
    std::atomic<uint32_t> generation{1};   // monotonic ABA guard
    std::atomic<uint32_t> active_ops{0};   // high bit = closing, low 31 bits = in-flight ops
    std::atomic<int> fd{-1};
    std::atomic<int64_t> total_size{0};
  };

  class ScopedSlotPin {
   public:
    ScopedSlotPin(Slot* slot, int fd) noexcept : slot_(slot), fd_(fd) {}
    ~ScopedSlotPin() noexcept {
      if (slot_ != nullptr) {
        slot_->active_ops.fetch_sub(1, std::memory_order_release);
      }
    }
    ScopedSlotPin(const ScopedSlotPin&) = delete;
    ScopedSlotPin& operator=(const ScopedSlotPin&) = delete;

    bool valid() const noexcept { return slot_ != nullptr && fd_ >= 0; }
    int fd() const noexcept { return fd_; }

   private:
    Slot* slot_ = nullptr;
    int fd_ = -1;
  };

  ScopedSlotPin AcquireHandle(int64_t handle_id) noexcept;
  StorageOpenResult RegisterFdAndPreallocate(UniqueFd fd, int64_t total_size) noexcept;
  static void ApplySequentialFadvise(int fd, int64_t total_size) noexcept;
  static int32_t PreallocateFd(int fd, int64_t total_size, PreallocateMode& out_mode) noexcept;
  static int32_t EnsureParentDirectories(const std::string& file_path) noexcept;
  static int64_t EncodeHandle(uint32_t generation, size_t slot_index) noexcept;
  static bool DecodeHandle(int64_t handle_id, uint32_t& out_gen, size_t& out_slot) noexcept;

  mutable std::shared_mutex table_mutex_;
  std::array<Slot, kMaxOpenFiles> slots_{};
};

}  // namespace oneforall
