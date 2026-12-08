#include "storage_allocator.hpp"

#include <android/log.h>
#include <cerrno>
#include <cstring>
#include <fcntl.h>
#include <mutex>
#include <sys/stat.h>
#include <thread>

namespace oneforall {

namespace {
constexpr const char* kTag = "OneForAllStorage";

int RetryFsync(int fd) noexcept {
  while (true) {
    if (::fsync(fd) == 0) {
      return 0;
    }
    if (errno == EINTR) {
      continue;
    }
    return -errno;
  }
}
}  // namespace

StorageAllocator& StorageAllocator::Instance() noexcept {
  static StorageAllocator instance;
  return instance;
}

StorageAllocator::~StorageAllocator() noexcept {
  CloseAll();
}

int64_t StorageAllocator::EncodeHandle(uint32_t generation, size_t slot_index) noexcept {
  return (static_cast<int64_t>(generation) << 16) | static_cast<int64_t>(slot_index & 0xFFFFu);
}

bool StorageAllocator::DecodeHandle(int64_t handle_id, uint32_t& out_gen,
                                    size_t& out_slot) noexcept {
  if (handle_id <= 0) {
    return false;
  }
  const size_t slot = static_cast<size_t>(handle_id & 0xFFFF);
  const uint32_t gen = static_cast<uint32_t>(static_cast<uint64_t>(handle_id) >> 16);
  if (slot >= kMaxOpenFiles || gen == 0) {
    return false;
  }
  out_slot = slot;
  out_gen = gen;
  return true;
}

int32_t StorageAllocator::EnsureParentDirectories(const std::string& file_path) noexcept {
  const size_t last_slash = file_path.find_last_of('/');
  if (last_slash == std::string::npos || last_slash == 0) {
    return 0;
  }

  std::string dir_path = file_path.substr(0, last_slash);
  std::string current;
  current.reserve(dir_path.size());

  size_t pos = 0;
  if (dir_path[0] == '/') {
    current.push_back('/');
    pos = 1;
  }

  while (pos < dir_path.size()) {
    const size_t next = dir_path.find('/', pos);
    const std::string segment =
        (next == std::string::npos) ? dir_path.substr(pos) : dir_path.substr(pos, next - pos);
    if (!segment.empty()) {
      if (!current.empty() && current.back() != '/') {
        current.push_back('/');
      }
      current.append(segment);
      if (::mkdir(current.c_str(), 0755) != 0 && errno != EEXIST) {
        // Ignore EACCES/EROFS on upper root mounts like /storage/emulated where parent exists
        struct stat st {};
        if (::stat(current.c_str(), &st) != 0 || !S_ISDIR(st.st_mode)) {
          return -errno;
        }
      }
    }
    if (next == std::string::npos) {
      break;
    }
    pos = next + 1;
  }
  return 0;
}

int32_t StorageAllocator::PreallocateFd(int fd, int64_t total_size,
                                        PreallocateMode& out_mode) noexcept {
  out_mode = PreallocateMode::kNone;
  if (fd < 0 || total_size < 0) {
    return -EINVAL;
  }
  if (total_size == 0) {
    out_mode = PreallocateMode::kSparseFtruncate;
    return 0;
  }

  const auto target_off = static_cast<off64_t>(total_size);

  // 1. Primary path: Linux fallocate64 (ext4/f2fs instant extent pre-allocation)
  int rc = 0;
  do {
    rc = ::fallocate64(fd, 0, 0, target_off);
  } while (rc != 0 && errno == EINTR);

  if (rc == 0) {
    out_mode = PreallocateMode::kFallocate;
    return 0;
  }

  const int fallocate_err = errno;
  if (fallocate_err == ENOSPC || fallocate_err == EDQUOT || fallocate_err == EFBIG) {
    return -fallocate_err;
  }

  // 2. Secondary path: posix_fallocate64 (handles mounts without direct fallocate syscall)
  const int posix_rc = ::posix_fallocate64(fd, 0, target_off);
  if (posix_rc == 0) {
    out_mode = PreallocateMode::kPosixFallocate;
    return 0;
  }
  if (posix_rc == ENOSPC || posix_rc == EDQUOT || posix_rc == EFBIG) {
    return -posix_rc;
  }

  // 3. Universal fallback: sparse ftruncate64 for FAT32/exFAT/FUSE/sdcardfs mounts
  int trunc_rc = 0;
  do {
    trunc_rc = ::ftruncate64(fd, target_off);
  } while (trunc_rc != 0 && errno == EINTR);

  if (trunc_rc == 0) {
    out_mode = PreallocateMode::kSparseFtruncate;
    return 0;
  }

  return -errno;
}

void StorageAllocator::ApplySequentialFadvise(int fd, int64_t total_size) noexcept {
#if defined(POSIX_FADV_SEQUENTIAL)
  if (fd >= 0) {
    const off64_t advise_len = total_size > 0 ? static_cast<off64_t>(total_size) : 0;
    (void)::posix_fadvise64(fd, 0, advise_len, POSIX_FADV_SEQUENTIAL);
  }
#else
  (void)fd;
  (void)total_size;
#endif
}

StorageOpenResult StorageAllocator::RegisterFdAndPreallocate(UniqueFd fd,
                                                             int64_t total_size) noexcept {
  StorageOpenResult result{};
  if (!fd.valid() || total_size < 0) {
    result.err_code = -EINVAL;
    return result;
  }

  // Hint sequential access pattern to the kernel page cache for optimal readahead/writeback.
  ApplySequentialFadvise(fd.get(), total_size);

  // Permanent in-place pre-allocation: always runs before returning a handle.
  PreallocateMode mode = PreallocateMode::kNone;
  const int32_t prealloc_rc = PreallocateFd(fd.get(), total_size, mode);
  if (prealloc_rc != 0) {
    __android_log_print(ANDROID_LOG_ERROR, kTag,
                        "Pre-allocation failed for %lld bytes (err=%d)",
                        static_cast<long long>(total_size), prealloc_rc);
    result.err_code = prealloc_rc;
    return result;
  }

  std::unique_lock<std::shared_mutex> write_lock(table_mutex_);
  for (size_t i = 0; i < kMaxOpenFiles; ++i) {
    if (slots_[i].state.load(std::memory_order_relaxed) == 0) {
      uint32_t gen = slots_[i].generation.load(std::memory_order_relaxed);
      if (gen == 0) {
        gen = 1;
        slots_[i].generation.store(gen, std::memory_order_relaxed);
      }
      slots_[i].active_ops.store(0, std::memory_order_relaxed);
      slots_[i].total_size.store(total_size, std::memory_order_relaxed);
      slots_[i].fd.store(fd.Release(), std::memory_order_release);
      slots_[i].state.store(2, std::memory_order_release);

      result.handle_id = EncodeHandle(gen, i);
      result.err_code = 0;
      result.mode = mode;
      return result;
    }
  }

  result.err_code = -EMFILE;
  return result;
}

StorageOpenResult StorageAllocator::OpenAndPreallocate(const std::string& path,
                                                       int64_t total_size) noexcept {
  StorageOpenResult result{};
  if (path.empty() || total_size < 0) {
    result.err_code = -EINVAL;
    return result;
  }

  const int32_t mkdir_rc = EnsureParentDirectories(path);
  if (mkdir_rc != 0) {
    result.err_code = mkdir_rc;
    return result;
  }

  int raw_fd = -1;
  do {
    raw_fd = ::open(path.c_str(), O_RDWR | O_CREAT | O_CLOEXEC, 0644);
  } while (raw_fd < 0 && errno == EINTR);

  if (raw_fd < 0) {
    result.err_code = -errno;
    return result;
  }

  return RegisterFdAndPreallocate(UniqueFd(raw_fd), total_size);
}

StorageOpenResult StorageAllocator::AttachFdAndPreallocate(int raw_fd, bool take_ownership,
                                                           int64_t total_size) noexcept {
  StorageOpenResult result{};
  if (raw_fd < 0 || total_size < 0) {
    result.err_code = -EINVAL;
    return result;
  }

  UniqueFd managed_fd;
  if (take_ownership) {
    ::fcntl(raw_fd, F_SETFD, FD_CLOEXEC);
    managed_fd.Reset(raw_fd);
  } else {
    const int dup_fd = ::fcntl(raw_fd, F_DUPFD_CLOEXEC, 0);
    if (dup_fd < 0) {
      result.err_code = -errno;
      return result;
    }
    managed_fd.Reset(dup_fd);
  }

  return RegisterFdAndPreallocate(std::move(managed_fd), total_size);
}

StorageAllocator::ScopedSlotPin StorageAllocator::AcquireHandle(int64_t handle_id) noexcept {
  uint32_t gen = 0;
  size_t slot_idx = 0;
  if (!DecodeHandle(handle_id, gen, slot_idx)) {
    return ScopedSlotPin(nullptr, -1);
  }

  // Concurrent shared read lock allows up to 32 segment workers to resolve handles in parallel,
  // releasing the lock before executing pwrite64/pread64 syscalls.
  std::shared_lock<std::shared_mutex> read_lock(table_mutex_);
  Slot& slot = slots_[slot_idx];
  if (slot.state.load(std::memory_order_acquire) != 2 ||
      slot.generation.load(std::memory_order_acquire) != gen) {
    return ScopedSlotPin(nullptr, -1);
  }

  uint32_t ops = slot.active_ops.load(std::memory_order_acquire);
  while (true) {
    if ((ops & kClosingBit) != 0) {
      return ScopedSlotPin(nullptr, -1);
    }
    if (slot.active_ops.compare_exchange_weak(ops, ops + 1, std::memory_order_acq_rel,
                                              std::memory_order_acquire)) {
      break;
    }
  }

  const int fd = slot.fd.load(std::memory_order_acquire);
  if (fd < 0) {
    slot.active_ops.fetch_sub(1, std::memory_order_release);
    return ScopedSlotPin(nullptr, -1);
  }

  return ScopedSlotPin(&slot, fd);
}

int64_t StorageAllocator::PwriteOffset(int64_t handle_id, int64_t offset, const uint8_t* data,
                                       size_t len) noexcept {
  if (offset < 0 || (len > 0 && data == nullptr)) {
    return -EINVAL;
  }
  if (len == 0) {
    return 0;
  }

  ScopedSlotPin pin = AcquireHandle(handle_id);
  if (!pin.valid()) {
    return -EBADF;
  }

  const uint8_t* cursor = data;
  size_t remaining = len;
  auto current_offset = static_cast<off64_t>(offset);
  int64_t total_written = 0;

  while (remaining > 0) {
    const ssize_t written = ::pwrite64(pin.fd(), cursor, remaining, current_offset);
    if (written < 0) {
      if (errno == EINTR) {
        continue;
      }
      return -errno;
    }
    if (written == 0) {
      break;
    }
    cursor += written;
    remaining -= static_cast<size_t>(written);
    current_offset += written;
    total_written += written;
  }

  return total_written;
}

int64_t StorageAllocator::PreadOffset(int64_t handle_id, int64_t offset, uint8_t* buffer,
                                      size_t len) noexcept {
  if (offset < 0 || (len > 0 && buffer == nullptr)) {
    return -EINVAL;
  }
  if (len == 0) {
    return 0;
  }

  ScopedSlotPin pin = AcquireHandle(handle_id);
  if (!pin.valid()) {
    return -EBADF;
  }

  uint8_t* cursor = buffer;
  size_t remaining = len;
  auto current_offset = static_cast<off64_t>(offset);
  int64_t total_read = 0;

  while (remaining > 0) {
    const ssize_t bytes = ::pread64(pin.fd(), cursor, remaining, current_offset);
    if (bytes < 0) {
      if (errno == EINTR) {
        continue;
      }
      return -errno;
    }
    if (bytes == 0) {
      break;
    }
    cursor += bytes;
    remaining -= static_cast<size_t>(bytes);
    current_offset += bytes;
    total_read += bytes;
  }

  return total_read;
}

int32_t StorageAllocator::FsyncHandle(int64_t handle_id) noexcept {
  ScopedSlotPin pin = AcquireHandle(handle_id);
  if (!pin.valid()) {
    return -EBADF;
  }
  return RetryFsync(pin.fd());
}

int64_t StorageAllocator::GetHandleFileSize(int64_t handle_id) noexcept {
  ScopedSlotPin pin = AcquireHandle(handle_id);
  if (!pin.valid()) {
    return -EBADF;
  }
  struct stat64 st {};
  if (::fstat64(pin.fd(), &st) != 0) {
    return -errno;
  }
  return static_cast<int64_t>(st.st_size);
}

int32_t StorageAllocator::CloseHandle(int64_t handle_id) noexcept {
  uint32_t gen = 0;
  size_t slot_idx = 0;
  if (!DecodeHandle(handle_id, gen, slot_idx)) {
    return -EBADF;
  }

  Slot& slot = slots_[slot_idx];
  {
    std::unique_lock<std::shared_mutex> write_lock(table_mutex_);
    if (slot.state.load(std::memory_order_acquire) != 2 ||
        slot.generation.load(std::memory_order_acquire) != gen) {
      return -EBADF;
    }

    // Mark slot closing atomically under unique_lock; only one thread wins close ownership.
    uint32_t ops = slot.active_ops.load(std::memory_order_acquire);
    while (true) {
      if ((ops & kClosingBit) != 0) {
        return -EBADF;
      }
      if (slot.active_ops.compare_exchange_weak(ops, ops | kClosingBit, std::memory_order_acq_rel,
                                                std::memory_order_acquire)) {
        break;
      }
    }
  }

  // Wait outside table_mutex_ for all in-flight lock-free pwrite64/pread64 operations to complete.
  while ((slot.active_ops.load(std::memory_order_acquire) & kActiveMask) != 0) {
    std::this_thread::yield();
  }

  UniqueFd owned_fd(slot.fd.exchange(-1, std::memory_order_acq_rel));
  int32_t sync_rc = 0;
  if (owned_fd.valid()) {
    sync_rc = RetryFsync(owned_fd.get());
    owned_fd.Reset();
  }

  {
    std::unique_lock<std::shared_mutex> write_lock(table_mutex_);
    uint32_t next_gen = gen + 1;
    if (next_gen == 0) {
      next_gen = 1;
    }
    slot.total_size.store(0, std::memory_order_relaxed);
    slot.generation.store(next_gen, std::memory_order_release);
    slot.active_ops.store(0, std::memory_order_release);
    slot.state.store(0, std::memory_order_release);
  }
  return sync_rc;
}

void StorageAllocator::CloseAll() noexcept {
  for (size_t i = 0; i < kMaxOpenFiles; ++i) {
    int64_t handle = -1;
    {
      std::shared_lock<std::shared_mutex> read_lock(table_mutex_);
      if (slots_[i].state.load(std::memory_order_acquire) == 2) {
        const uint32_t gen = slots_[i].generation.load(std::memory_order_acquire);
        handle = EncodeHandle(gen, i);
      }
    }
    if (handle > 0) {
      CloseHandle(handle);
    }
  }
}

}  // namespace oneforall
