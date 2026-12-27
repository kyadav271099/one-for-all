#include "media_muxer.hpp"
#include "storage_allocator.hpp"

#include <algorithm>
#include <android/log.h>
#include <cerrno>
#include <chrono>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <fcntl.h>
#include <limits>
#include <media/NdkMediaCodec.h>
#include <media/NdkMediaExtractor.h>
#include <media/NdkMediaFormat.h>
#include <media/NdkMediaMuxer.h>
#include <memory>
#include <new>
#include <strings.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>
#include <vector>

namespace oneforall {

namespace {

constexpr const char* kTag = "OneForAllMediaMuxer";
// 8 MiB sliding mmap window per track (safe on 64-bit arm64-v8a and 32-bit armeabi-v7a, >4 GB files).
constexpr size_t kMmapWindowBytes = 8u * 1024u * 1024u;
// 8 MiB contiguous output write buffer (~36 write() syscalls for 289 MB, ~153 for 1.22 GB).
constexpr size_t kOutputBufferBytes = 8u * 1024u * 1024u;
// Maximum contiguous run coalesced per ReadRange() inside the 8 MiB sliding mmap window.
constexpr size_t kMaxCoalesceReadBytes = 4u * 1024u * 1024u;
// 4 MiB contiguous heap ring buffer fallback if mmap64 is unavailable on the underlying filesystem.
constexpr size_t kFallbackRingBytes = 4u * 1024u * 1024u;
// 1.5-second PTS-aligned track runs minimize seek distance and MPEG4Writer mutex contention.
constexpr int64_t kInterleaveChunkUs = 1'500'000;
constexpr size_t kMinSampleBufferBytes = 2u * 1024u * 1024u;   // 2 MiB baseline for extractor fallback
constexpr size_t kMaxSampleBufferBytes = 64u * 1024u * 1024u;  // 64 MiB per-sample safety cap
constexpr size_t kMaxMetadataBoxBytes = 128u * 1024u * 1024u;  // 128 MiB moov/moof safety cap
constexpr size_t kMaxStsdBoxBytes = 16u * 1024u * 1024u;       // 16 MiB raw stsd safety cap
constexpr size_t kMaxElstEntries = 64u;                        // Edit list entry safety cap
constexpr size_t kMaxSamplesPerTrack = 10'000'000u;            // Malformed-file OOM guard
constexpr size_t kMinValidPageBytes = size_t{1} << 12;         // Runtime page-size sanity floor
constexpr size_t kFallbackAlignmentBytes = 16384u;             // 16 KB Android alignment fallback
constexpr uint16_t kDefaultMdhdLanguageUnd = 0x55C4u;          // Packed ISO-639-2/T "und"

// Matches android.media.MediaExtractor.SAMPLE_FLAG_PARTIAL_FRAME (absent from NdkMediaExtractor.h).
constexpr uint32_t kExtractorSampleFlagPartialFrame = 4u;

// ISO/IEC 14496-12 §8.8.3.1 sample_flags bit 16 (sample_is_non_sync_sample).
constexpr uint32_t kIsoSampleFlagNonSync = 0x00010000u;

constexpr int32_t kErrCreateExtractor = -1001;
constexpr int32_t kErrVideoDataSource = -1002;
constexpr int32_t kErrAudioDataSource = -1003;
constexpr int32_t kErrNoVideoTrack = -1004;
constexpr int32_t kErrNoAudioTrack = -1005;
constexpr int32_t kErrCreateMuxer = -1006;
constexpr int32_t kErrAddTrack = -1007;
constexpr int32_t kErrStartMuxer = -1008;
constexpr int32_t kErrWriteSample = -1009;
constexpr int32_t kErrStopMuxer = -1010;
constexpr int32_t kErrNoSamples = -1011;

constexpr uint32_t FourCC(char a, char b, char c, char d) noexcept {
  return (static_cast<uint32_t>(static_cast<uint8_t>(a)) << 24) |
         (static_cast<uint32_t>(static_cast<uint8_t>(b)) << 16) |
         (static_cast<uint32_t>(static_cast<uint8_t>(c)) << 8) |
         static_cast<uint32_t>(static_cast<uint8_t>(d));
}

constexpr uint32_t kBoxFtyp = FourCC('f', 't', 'y', 'p');
constexpr uint32_t kBoxMdat = FourCC('m', 'd', 'a', 't');
constexpr uint32_t kBoxMoov = FourCC('m', 'o', 'o', 'v');
constexpr uint32_t kBoxMvhd = FourCC('m', 'v', 'h', 'd');
constexpr uint32_t kBoxTrak = FourCC('t', 'r', 'a', 'k');
constexpr uint32_t kBoxTkhd = FourCC('t', 'k', 'h', 'd');
constexpr uint32_t kBoxEdts = FourCC('e', 'd', 't', 's');
constexpr uint32_t kBoxElst = FourCC('e', 'l', 's', 't');
constexpr uint32_t kBoxMdia = FourCC('m', 'd', 'i', 'a');
constexpr uint32_t kBoxMdhd = FourCC('m', 'd', 'h', 'd');
constexpr uint32_t kBoxHdlr = FourCC('h', 'd', 'l', 'r');
constexpr uint32_t kBoxMinf = FourCC('m', 'i', 'n', 'f');
constexpr uint32_t kBoxVmhd = FourCC('v', 'm', 'h', 'd');
constexpr uint32_t kBoxSmhd = FourCC('s', 'm', 'h', 'd');
constexpr uint32_t kBoxDinf = FourCC('d', 'i', 'n', 'f');
constexpr uint32_t kBoxDref = FourCC('d', 'r', 'e', 'f');
constexpr uint32_t kBoxUrl = FourCC('u', 'r', 'l', ' ');
constexpr uint32_t kBoxStbl = FourCC('s', 't', 'b', 'l');
constexpr uint32_t kBoxStsd = FourCC('s', 't', 's', 'd');
constexpr uint32_t kBoxStts = FourCC('s', 't', 't', 's');
constexpr uint32_t kBoxCtts = FourCC('c', 't', 't', 's');
constexpr uint32_t kBoxStss = FourCC('s', 't', 's', 's');
constexpr uint32_t kBoxStsc = FourCC('s', 't', 's', 'c');
constexpr uint32_t kBoxStsz = FourCC('s', 't', 's', 'z');
constexpr uint32_t kBoxStz2 = FourCC('s', 't', 'z', '2');
constexpr uint32_t kBoxStco = FourCC('s', 't', 'c', 'o');
constexpr uint32_t kBoxCo64 = FourCC('c', 'o', '6', '4');
constexpr uint32_t kBoxMvex = FourCC('m', 'v', 'e', 'x');
constexpr uint32_t kBoxTrex = FourCC('t', 'r', 'e', 'x');
constexpr uint32_t kBoxMoof = FourCC('m', 'o', 'o', 'f');
constexpr uint32_t kBoxTraf = FourCC('t', 'r', 'a', 'f');
constexpr uint32_t kBoxTfhd = FourCC('t', 'f', 'h', 'd');
constexpr uint32_t kBoxTfdt = FourCC('t', 'f', 'd', 't');
constexpr uint32_t kBoxTrun = FourCC('t', 'r', 'u', 'n');
constexpr uint32_t kBoxUuid = FourCC('u', 'u', 'i', 'd');
constexpr uint32_t kBoxAvcC = FourCC('a', 'v', 'c', 'C');
constexpr uint32_t kBoxHvcC = FourCC('h', 'v', 'c', 'C');
constexpr uint32_t kBoxAv01 = FourCC('a', 'v', '0', '1');
constexpr uint32_t kBoxVp09 = FourCC('v', 'p', '0', '9');
constexpr uint32_t kBoxAvc1 = FourCC('a', 'v', 'c', '1');
constexpr uint32_t kBoxAvc2 = FourCC('a', 'v', 'c', '2');
constexpr uint32_t kBoxAvc3 = FourCC('a', 'v', 'c', '3');
constexpr uint32_t kBoxAvc4 = FourCC('a', 'v', 'c', '4');
constexpr uint32_t kBoxHvc1 = FourCC('h', 'v', 'c', '1');
constexpr uint32_t kBoxHev1 = FourCC('h', 'e', 'v', '1');
constexpr uint32_t kBoxMp4a = FourCC('m', 'p', '4', 'a');
constexpr uint32_t kBoxOpus = FourCC('O', 'p', 'u', 's');
constexpr uint32_t kBoxFlac = FourCC('f', 'L', 'a', 'C');
constexpr uint32_t kBoxAc3 = FourCC('a', 'c', '-', '3');
constexpr uint32_t kBoxEc3 = FourCC('e', 'c', '-', '3');
constexpr uint32_t kBrandIsom = FourCC('i', 's', 'o', 'm');
constexpr uint32_t kBrandIso2 = FourCC('i', 's', 'o', '2');
constexpr uint32_t kBrandMp41 = FourCC('m', 'p', '4', '1');
constexpr uint32_t kHandlerVide = FourCC('v', 'i', 'd', 'e');
constexpr uint32_t kHandlerSoun = FourCC('s', 'o', 'u', 'n');

inline uint16_t ReadU16BE(const uint8_t* p) noexcept {
  return static_cast<uint16_t>((static_cast<uint16_t>(p[0]) << 8) |
                               static_cast<uint16_t>(p[1]));
}

inline int16_t ReadI16BE(const uint8_t* p) noexcept {
  return static_cast<int16_t>(ReadU16BE(p));
}

inline uint32_t ReadU32BE(const uint8_t* p) noexcept {
  return (static_cast<uint32_t>(p[0]) << 24) |
         (static_cast<uint32_t>(p[1]) << 16) |
         (static_cast<uint32_t>(p[2]) << 8) |
         static_cast<uint32_t>(p[3]);
}

inline int32_t ReadI32BE(const uint8_t* p) noexcept {
  return static_cast<int32_t>(ReadU32BE(p));
}

inline uint64_t ReadU64BE(const uint8_t* p) noexcept {
  return (static_cast<uint64_t>(ReadU32BE(p)) << 32) |
         static_cast<uint64_t>(ReadU32BE(p + 4));
}

inline int64_t ReadI64BE(const uint8_t* p) noexcept {
  return static_cast<int64_t>(ReadU64BE(p));
}

inline void WriteU32BEAt(uint8_t* p, uint32_t v) noexcept {
  p[0] = static_cast<uint8_t>((v >> 24) & 0xFFu);
  p[1] = static_cast<uint8_t>((v >> 16) & 0xFFu);
  p[2] = static_cast<uint8_t>((v >> 8) & 0xFFu);
  p[3] = static_cast<uint8_t>(v & 0xFFu);
}

inline void WriteU64BEAt(uint8_t* p, uint64_t v) noexcept {
  WriteU32BEAt(p, static_cast<uint32_t>((v >> 32) & 0xFFFFFFFFull));
  WriteU32BEAt(p + 4, static_cast<uint32_t>(v & 0xFFFFFFFFull));
}

inline bool CheckedAdd(uint64_t a, uint64_t b, uint64_t& out) noexcept {
  if (b > std::numeric_limits<uint64_t>::max() - a) {
    return false;
  }
  out = a + b;
  return true;
}

inline bool CheckedAddSigned(uint64_t base, int64_t delta, uint64_t& out) noexcept {
  if (delta >= 0) {
    return CheckedAdd(base, static_cast<uint64_t>(delta), out);
  }
  const uint64_t mag = static_cast<uint64_t>(-(delta + 1)) + 1u;
  if (mag > base) {
    return false;
  }
  out = base - mag;
  return true;
}

inline int64_t AddPtsClamped(int64_t base_us, int64_t delta_us) noexcept {
  if (delta_us > 0 && base_us > std::numeric_limits<int64_t>::max() - delta_us) {
    return std::numeric_limits<int64_t>::max();
  }
  return base_us + delta_us;
}

// Overflow-free portable conversion for both arm64-v8a and 32-bit armeabi-v7a (no __int128).
inline int64_t ScaleTicksToUs(int64_t ticks, uint32_t timescale) noexcept {
  if (timescale == 0u || ticks == 0) {
    return 0;
  }
  const bool negative = ticks < 0;
  const uint64_t abs_ticks =
      negative ? (static_cast<uint64_t>(-(ticks + 1)) + 1u) : static_cast<uint64_t>(ticks);
  const uint64_t ts = static_cast<uint64_t>(timescale);
  const uint64_t q = abs_ticks / ts;
  const uint64_t r = abs_ticks % ts;
  constexpr uint64_t kMaxSafeRemainderTs = std::numeric_limits<uint64_t>::max() / 1'000'000ull;

  uint64_t us = 0;
  if (q > static_cast<uint64_t>(std::numeric_limits<int64_t>::max()) / 1'000'000ull) {
    us = static_cast<uint64_t>(std::numeric_limits<int64_t>::max());
  } else {
    const uint64_t whole = q * 1'000'000ull;
    uint64_t frac = 0;
    if (ts <= kMaxSafeRemainderTs) {
      frac = (r * 1'000'000ull) / ts;
    } else {
      frac = static_cast<uint64_t>(
          (static_cast<long double>(r) * 1'000'000.0L) / static_cast<long double>(ts));
    }
    const uint64_t sum = whole + frac;
    us = std::min<uint64_t>(sum, static_cast<uint64_t>(std::numeric_limits<int64_t>::max()));
  }

  if (negative) {
    return -static_cast<int64_t>(us);
  }
  return static_cast<int64_t>(us);
}

// Overflow-free portable tick rescaler (src_timescale -> dst_timescale) for arm64-v8a & armeabi-v7a.
inline uint64_t ScaleTicksBetween(uint64_t ticks, uint32_t src_ts, uint32_t dst_ts) noexcept {
  if (ticks == 0u || src_ts == 0u || dst_ts == 0u) {
    return 0u;
  }
  if (src_ts == dst_ts) {
    return ticks;
  }
  const uint64_t q = ticks / src_ts;
  const uint64_t r = ticks % src_ts;
  const uint64_t dst = static_cast<uint64_t>(dst_ts);
  const uint64_t src = static_cast<uint64_t>(src_ts);
  if (q > std::numeric_limits<uint64_t>::max() / dst) {
    return std::numeric_limits<uint64_t>::max();
  }
  const uint64_t whole = q * dst;
  uint64_t frac = 0u;
  if (r <= std::numeric_limits<uint64_t>::max() / dst) {
    frac = (r * dst) / src;
  } else {
    frac = static_cast<uint64_t>((static_cast<long double>(r) * static_cast<long double>(dst)) /
                                 static_cast<long double>(src));
  }
  uint64_t sum = 0u;
  return CheckedAdd(whole, frac, sum) ? sum : std::numeric_limits<uint64_t>::max();
}

struct ExtractorDeleter {
  void operator()(AMediaExtractor* ptr) const noexcept {
    if (ptr != nullptr) {
      AMediaExtractor_delete(ptr);
    }
  }
};

struct MediaFormatDeleter {
  void operator()(AMediaFormat* ptr) const noexcept {
    if (ptr != nullptr) {
      AMediaFormat_delete(ptr);
    }
  }
};

using UniqueExtractor = std::unique_ptr<AMediaExtractor, ExtractorDeleter>;
using UniqueMediaFormat = std::unique_ptr<AMediaFormat, MediaFormatDeleter>;

// RAII wrapper guaranteeing AMediaMuxer_stop() is called at most ONCE before AMediaMuxer_delete().
class ScopedMuxer {
 public:
  ScopedMuxer() noexcept = default;
  explicit ScopedMuxer(AMediaMuxer* muxer) noexcept : muxer_(muxer) {}

  ~ScopedMuxer() noexcept { Reset(); }

  ScopedMuxer(const ScopedMuxer&) = delete;
  ScopedMuxer& operator=(const ScopedMuxer&) = delete;

  AMediaMuxer* get() const noexcept { return muxer_; }
  bool valid() const noexcept { return muxer_ != nullptr; }
  bool started() const noexcept { return started_; }

  media_status_t Start() noexcept {
    if (muxer_ == nullptr) {
      return AMEDIA_ERROR_INVALID_OBJECT;
    }
    const media_status_t st = AMediaMuxer_start(muxer_);
    if (st == AMEDIA_OK) {
      started_ = true;
    }
    return st;
  }

  media_status_t StopOnce() noexcept {
    if (muxer_ == nullptr || !started_) {
      return AMEDIA_OK;
    }
    started_ = false;
    return AMediaMuxer_stop(muxer_);
  }

  void Reset() noexcept {
    if (muxer_ != nullptr) {
      if (started_) {
        started_ = false;
        (void)AMediaMuxer_stop(muxer_);
      }
      AMediaMuxer_delete(muxer_);
      muxer_ = nullptr;
    }
  }

 private:
  AMediaMuxer* muxer_ = nullptr;
  bool started_ = false;
};

size_t QueryRuntimePageSize() noexcept {
  const long sys_page = ::sysconf(_SC_PAGESIZE);
  if (sys_page > 0) {
    const size_t ps = static_cast<size_t>(sys_page);
    if (ps >= kMinValidPageBytes && (ps & (ps - 1u)) == 0u) {
      return ps;
    }
  }
  return kFallbackAlignmentBytes;
}

size_t AlignUp(size_t value, size_t alignment) noexcept {
  if (alignment == 0u) {
    return value;
  }
  const size_t rem = value % alignment;
  return rem == 0u ? value : (value + (alignment - rem));
}

inline uint64_t AlignDownPage(uint64_t offset, size_t page_size) noexcept {
  return offset & ~static_cast<uint64_t>(page_size - 1u);
}

// Reusable page-aligned native buffer allocated via runtime sysconf(_SC_PAGESIZE) + posix_memalign.
class PageAlignedBuffer {
 public:
  explicit PageAlignedBuffer(size_t page_size) noexcept
      : page_size_(std::max(page_size, sizeof(void*))) {}

  ~PageAlignedBuffer() noexcept {
    if (data_ != nullptr) {
      std::free(data_);
      data_ = nullptr;
    }
  }

  PageAlignedBuffer(const PageAlignedBuffer&) = delete;
  PageAlignedBuffer& operator=(const PageAlignedBuffer&) = delete;

  bool EnsureCapacity(size_t requested_bytes, size_t max_bytes = kMaxSampleBufferBytes) noexcept {
    if (requested_bytes > max_bytes) {
      return false;
    }
    const size_t aligned = AlignUp(std::max(requested_bytes, page_size_), page_size_);
    if (aligned <= capacity_ && data_ != nullptr) {
      return true;
    }
    void* new_ptr = nullptr;
    if (::posix_memalign(&new_ptr, page_size_, aligned) != 0 || new_ptr == nullptr) {
      return false;
    }
    if (data_ != nullptr) {
      std::free(data_);
    }
    data_ = static_cast<uint8_t*>(new_ptr);
    capacity_ = aligned;
    return true;
  }

  uint8_t* data() noexcept { return data_; }
  const uint8_t* data() const noexcept { return data_; }
  size_t capacity() const noexcept { return capacity_; }
  size_t page_size() const noexcept { return page_size_; }

 private:
  size_t page_size_ = kFallbackAlignmentBytes;
  uint8_t* data_ = nullptr;
  size_t capacity_ = 0;
};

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

bool PreadExact(int fd, uint64_t offset, uint8_t* dst, size_t len, uint64_t file_size) noexcept {
  if (len == 0u) {
    return true;
  }
  if (offset > file_size || len > file_size - offset) {
    return false;
  }
  size_t done = 0u;
  while (done < len) {
    const off64_t cur_off = static_cast<off64_t>(offset + done);
    const ssize_t n = ::pread64(fd, dst + done, len - done, cur_off);
    if (n > 0) {
      done += static_cast<size_t>(n);
    } else if (n < 0 && errno == EINTR) {
      continue;
    } else {
      return false;
    }
  }
  return true;
}

// RAII zero-copy sliding 8 MiB mmap64 window reader aligned strictly to runtime sysconf(_SC_PAGESIZE).
// Automatically falls back to a 4 MiB contiguous heap ring buffer (POSIX_FADV_SEQUENTIAL) if mmap64
// fails on any mount (e.g., FUSE/SAF). Safe for 32-bit armeabi-v7a and >4 GB files.
class SequentialSampleReader {
 public:
  SequentialSampleReader(int fd, uint64_t file_size, size_t page_size) noexcept
      : fd_(fd),
        file_size_(file_size),
        page_size_(std::max(page_size, kMinValidPageBytes)),
        ring_buf_(page_size_),
        overflow_buf_(page_size_) {}

  ~SequentialSampleReader() noexcept { UnmapWindow(); }

  SequentialSampleReader(const SequentialSampleReader&) = delete;
  SequentialSampleReader& operator=(const SequentialSampleReader&) = delete;

  bool Init() noexcept {
    window_bytes_ = AlignUp(std::max(kMmapWindowBytes, page_size_), page_size_);
    fallback_ring_bytes_ = AlignUp(std::max(kFallbackRingBytes, page_size_), page_size_);
    (void)::posix_fadvise(fd_, 0, 0, POSIX_FADV_SEQUENTIAL);
    if (file_size_ == 0u) {
      return false;
    }
    if (TryMapWindowAt(0u)) {
      return true;
    }
    return EnableRingFallback();
  }

  // Returned pointer remains valid until the next ReadRange() call on this reader.
  // When the requested range fits within the active mmap window, zero syscalls and zero copies occur.
  const uint8_t* ReadRange(uint64_t offset, size_t len, bool& out_ok) noexcept {
    out_ok = false;
    if (len == 0u || offset > file_size_ || static_cast<uint64_t>(len) > file_size_ - offset) {
      return nullptr;
    }
    uint64_t end_off = 0u;
    if (!CheckedAdd(offset, len, end_off)) {
      return nullptr;
    }

    // Fast path: wholly resident inside the active 8 MiB mmap window (0 syscalls, 0 copies).
    if (!mmap_disabled_ && mapped_ != nullptr && offset >= map_offset_ &&
        end_off <= map_offset_ + map_len_) {
      out_ok = true;
      return mapped_ + static_cast<size_t>(offset - map_offset_);
    }

    // Sliding mmap path: advance the page-aligned 8 MiB window to cover [offset, end_off).
    if (!mmap_disabled_) {
      if (len <= window_bytes_) {
        const uint64_t aligned_off = AlignDownPage(offset, page_size_);
        const size_t rel_off = static_cast<size_t>(offset - aligned_off);
        if (rel_off <= window_bytes_ && len <= window_bytes_ - rel_off) {
          if (TryMapWindowAt(aligned_off)) {
            if (rel_off <= map_len_ && len <= map_len_ - rel_off) {
              out_ok = true;
              return mapped_ + rel_off;
            }
            return nullptr;
          }
          // Mount rejected mmap mid-stream: seamlessly drop to the 4 MiB ring buffer.
          if (!EnableRingFallback()) {
            return nullptr;
          }
        } else {
          // Rare tail-straddle where rel_off + len exceeds the 8 MiB window: use overflow buffer.
          if (!overflow_buf_.EnsureCapacity(len, kMaxMetadataBoxBytes)) {
            return nullptr;
          }
          if (!PreadExact(fd_, offset, overflow_buf_.data(), len, file_size_)) {
            return nullptr;
          }
          out_ok = true;
          return overflow_buf_.data();
        }
      } else {
        // Oversized single read (>8 MiB, e.g., huge 4K/8K IDR frame or massive moov box).
        if (!overflow_buf_.EnsureCapacity(len, kMaxMetadataBoxBytes)) {
          return nullptr;
        }
        if (!PreadExact(fd_, offset, overflow_buf_.data(), len, file_size_)) {
          return nullptr;
        }
        out_ok = true;
        return overflow_buf_.data();
      }
    }

    // Fallback 4 MiB contiguous heap ring buffer path.
    return ReadRangeFromRing(offset, len, end_off, out_ok);
  }

  uint64_t file_size() const noexcept { return file_size_; }
  size_t active_window_bytes() const noexcept {
    return mmap_disabled_ ? ring_buf_.capacity() : window_bytes_;
  }
  bool using_mmap() const noexcept { return !mmap_disabled_; }
  uint64_t window_advances() const noexcept { return window_advances_; }

 private:
  void UnmapWindow() noexcept {
    if (mapped_ != nullptr) {
      (void)::munmap(mapped_, map_len_);
      mapped_ = nullptr;
      map_offset_ = 0u;
      map_len_ = 0u;
    }
  }

  bool TryMapWindowAt(uint64_t aligned_off) noexcept {
    if (aligned_off >= file_size_) {
      return false;
    }
    const size_t new_len =
        static_cast<size_t>(std::min<uint64_t>(window_bytes_, file_size_ - aligned_off));
    if (new_len == 0u) {
      return false;
    }
    UnmapWindow();
    void* addr = ::mmap64(nullptr, new_len, PROT_READ, MAP_PRIVATE, fd_,
                          static_cast<off64_t>(aligned_off));
    if (addr == MAP_FAILED || addr == nullptr) {
      return false;
    }
    // Issue sequential + willneed advisories separately (Linux madvise advice is not a bitmask).
    (void)::madvise(addr, new_len, MADV_SEQUENTIAL);
    (void)::madvise(addr, new_len, MADV_WILLNEED);
    mapped_ = static_cast<uint8_t*>(addr);
    map_offset_ = aligned_off;
    map_len_ = new_len;
    ++window_advances_;
    return true;
  }

  bool EnableRingFallback() noexcept {
    UnmapWindow();
    mmap_disabled_ = true;
    buf_file_offset_ = 0u;
    buf_valid_len_ = 0u;
    (void)::posix_fadvise(fd_, 0, 0, POSIX_FADV_SEQUENTIAL);
    return ring_buf_.EnsureCapacity(fallback_ring_bytes_, fallback_ring_bytes_);
  }

  const uint8_t* ReadRangeFromRing(uint64_t offset, size_t len, uint64_t end_off,
                                   bool& out_ok) noexcept {
    out_ok = false;
    if (buf_valid_len_ > 0u && offset >= buf_file_offset_ &&
        end_off <= buf_file_offset_ + buf_valid_len_) {
      out_ok = true;
      return ring_buf_.data() + static_cast<size_t>(offset - buf_file_offset_);
    }

    if (len > ring_buf_.capacity()) {
      if (!overflow_buf_.EnsureCapacity(len, kMaxMetadataBoxBytes)) {
        return nullptr;
      }
      if (!PreadExact(fd_, offset, overflow_buf_.data(), len, file_size_)) {
        return nullptr;
      }
      out_ok = true;
      return overflow_buf_.data();
    }

    const uint64_t aligned_off = AlignDownPage(offset, page_size_);
    const size_t rel_off = static_cast<size_t>(offset - aligned_off);
    if (rel_off <= ring_buf_.capacity() && len <= ring_buf_.capacity() - rel_off) {
      const size_t to_read =
          static_cast<size_t>(std::min<uint64_t>(ring_buf_.capacity(), file_size_ - aligned_off));
      if (!PreadExact(fd_, aligned_off, ring_buf_.data(), to_read, file_size_)) {
        buf_valid_len_ = 0u;
        return nullptr;
      }
      buf_file_offset_ = aligned_off;
      buf_valid_len_ = to_read;
      ++window_advances_;
      if (rel_off <= buf_valid_len_ && len <= buf_valid_len_ - rel_off) {
        out_ok = true;
        return ring_buf_.data() + rel_off;
      }
      return nullptr;
    }

    const size_t to_read =
        static_cast<size_t>(std::min<uint64_t>(ring_buf_.capacity(), file_size_ - offset));
    if (!PreadExact(fd_, offset, ring_buf_.data(), to_read, file_size_)) {
      buf_valid_len_ = 0u;
      return nullptr;
    }
    buf_file_offset_ = offset;
    buf_valid_len_ = to_read;
    ++window_advances_;
    out_ok = (len <= buf_valid_len_);
    return out_ok ? ring_buf_.data() : nullptr;
  }

  int fd_ = -1;
  uint64_t file_size_ = 0u;
  size_t page_size_ = kFallbackAlignmentBytes;
  size_t window_bytes_ = kMmapWindowBytes;
  size_t fallback_ring_bytes_ = kFallbackRingBytes;

  // Sliding mmap window state.
  uint8_t* mapped_ = nullptr;
  uint64_t map_offset_ = 0u;
  size_t map_len_ = 0u;
  bool mmap_disabled_ = false;

  // Fallback ring + oversized sample buffer.
  PageAlignedBuffer ring_buf_;
  PageAlignedBuffer overflow_buf_;
  uint64_t buf_file_offset_ = 0u;
  size_t buf_valid_len_ = 0u;
  uint64_t window_advances_ = 0u;
};

UniqueFd OpenReadOnlyCloexec(const std::string& path, int64_t& out_size,
                             int32_t& out_err) noexcept {
  const int raw_fd = ::open(path.c_str(), O_RDONLY | O_CLOEXEC);
  if (raw_fd < 0) {
    out_err = -errno;
    return UniqueFd{};
  }
  UniqueFd fd(raw_fd);
  struct stat st {};
  if (::fstat(fd.get(), &st) != 0) {
    out_err = -errno;
    return UniqueFd{};
  }
  if (st.st_size <= 0) {
    out_err = -EINVAL;
    return UniqueFd{};
  }
  (void)::posix_fadvise(fd.get(), 0, st.st_size, POSIX_FADV_SEQUENTIAL);
  out_size = static_cast<int64_t>(st.st_size);
  out_err = 0;
  return fd;
}

UniqueFd OpenOutputCloexec(const std::string& path, int32_t& out_err) noexcept {
  const int raw_fd =
      ::open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC | O_CLOEXEC, static_cast<mode_t>(0600));
  if (raw_fd < 0) {
    out_err = -errno;
    return UniqueFd{};
  }
  out_err = 0;
  return UniqueFd(raw_fd);
}

struct SelectedTrack {
  int32_t index = -1;
  UniqueMediaFormat format;
  int32_t max_input_size = 0;
  bool is_avc_or_hevc = false;
};

bool SelectFirstTrack(AMediaExtractor* extractor, const char* mime_prefix,
                      SelectedTrack& out_track) noexcept {
  const size_t prefix_len = std::strlen(mime_prefix);
  const size_t track_count = AMediaExtractor_getTrackCount(extractor);
  for (size_t i = 0; i < track_count; ++i) {
    UniqueMediaFormat fmt(AMediaExtractor_getTrackFormat(extractor, i));
    if (!fmt) {
      continue;
    }
    const char* mime = nullptr;
    if (!AMediaFormat_getString(fmt.get(), AMEDIAFORMAT_KEY_MIME, &mime) || mime == nullptr) {
      continue;
    }
    if (::strncasecmp(mime, mime_prefix, prefix_len) == 0) {
      if (AMediaExtractor_selectTrack(extractor, i) != AMEDIA_OK) {
        return false;
      }
      int32_t max_in = 0;
      if (AMediaFormat_getInt32(fmt.get(), AMEDIAFORMAT_KEY_MAX_INPUT_SIZE, &max_in) && max_in > 0) {
        out_track.max_input_size = max_in;
      }
      out_track.is_avc_or_hevc =
          (::strcasecmp(mime, "video/avc") == 0) || (::strcasecmp(mime, "video/hevc") == 0);
      out_track.index = static_cast<int32_t>(i);
      out_track.format = std::move(fmt);
      return true;
    }
  }
  return false;
}

// ============================================================================
// In-Process Zero-Binder-IPC ISO-BMFF Sample Table Reader (Standard + fMP4)
// ============================================================================

struct BoxHeader {
  uint32_t type = 0;
  uint64_t offset = 0;
  uint64_t total_size = 0;
  uint64_t payload_offset = 0;
  uint64_t payload_size = 0;
};

// Reads top-level ISO-BMFF box headers directly from the 8 MiB sliding mmap window (zero pread syscalls).
bool ReadBoxHeaderFromReader(SequentialSampleReader& reader, uint64_t offset,
                             BoxHeader& out) noexcept {
  const uint64_t file_size = reader.file_size();
  if (offset > file_size || file_size - offset < 8u) {
    return false;
  }
  bool ok = false;
  const uint8_t* hdr = reader.ReadRange(offset, 8u, ok);
  if (!ok || hdr == nullptr) {
    return false;
  }
  const uint32_t size32 = ReadU32BE(hdr);
  const uint32_t type = ReadU32BE(hdr + 4);
  uint64_t header_size = 8u;
  uint64_t total_size = size32;

  if (size32 == 1u) {
    if (file_size - offset < 16u) {
      return false;
    }
    const uint8_t* ext = reader.ReadRange(offset + 8u, 8u, ok);
    if (!ok || ext == nullptr) {
      return false;
    }
    total_size = ReadU64BE(ext);
    header_size = 16u;
  } else if (size32 == 0u) {
    total_size = file_size - offset;
  }

  if (type == kBoxUuid) {
    if (file_size - offset < header_size + 16u) {
      return false;
    }
    header_size += 16u;
  }

  if (total_size < header_size || total_size > file_size - offset) {
    return false;
  }

  out.type = type;
  out.offset = offset;
  out.total_size = total_size;
  out.payload_offset = offset + header_size;
  out.payload_size = total_size - header_size;
  return true;
}

bool ReadBoxHeaderMem(const uint8_t* buf, size_t buf_len, size_t offset, size_t end,
                      BoxHeader& out) noexcept {
  if (end > buf_len || offset > end || end - offset < 8u) {
    return false;
  }
  const uint32_t size32 = ReadU32BE(buf + offset);
  const uint32_t type = ReadU32BE(buf + offset + 4);
  uint64_t header_size = 8u;
  uint64_t total_size = size32;

  if (size32 == 1u) {
    if (end - offset < 16u) {
      return false;
    }
    total_size = ReadU64BE(buf + offset + 8);
    header_size = 16u;
  } else if (size32 == 0u) {
    total_size = static_cast<uint64_t>(end - offset);
  }

  if (type == kBoxUuid) {
    if (end - offset < header_size + 16u) {
      return false;
    }
    header_size += 16u;
  }

  if (total_size < header_size || total_size > static_cast<uint64_t>(end - offset)) {
    return false;
  }

  out.type = type;
  out.offset = static_cast<uint64_t>(offset);
  out.total_size = total_size;
  out.payload_offset = static_cast<uint64_t>(offset) + header_size;
  out.payload_size = total_size - header_size;
  return true;
}

struct ElstSegment {
  uint64_t segment_duration = 0u;  // In source movie_timescale ticks (0 = unspecified/full track)
  int64_t media_time = 0;          // In track media timescale (-1 = empty edit)
  int16_t media_rate_int = 1;
  int16_t media_rate_frac = 0;
};

struct SampleEntry {
  uint64_t file_offset = 0;
  uint32_t size = 0;
  int64_t pts_us = 0;
  uint32_t flags = 0;
  uint32_t duration_ticks = 0;  // Exact sample delta in track timescale
  int32_t cto_ticks = 0;        // Exact signed composition time offset (ctts v1)
};

struct TrackSampleIndex {
  std::vector<SampleEntry> samples;
  uint8_t nal_length_size = 0;  // 1..4 for AVCC/HVCC, 0 for raw frames (AV1/VP9/AAC/Opus)
  bool is_fragmented = false;
  uint32_t max_sample_size = 0;
  uint32_t timescale = 0;
  uint32_t movie_timescale = 0;
  uint32_t handler_type = 0;
  uint32_t stsd_entry_type = 0;
  uint32_t tkhd_width = 0;       // 16.16 fixed-point display width
  uint32_t tkhd_height = 0;      // 16.16 fixed-point display height
  uint16_t tkhd_alternate_group = 0;
  uint16_t tkhd_volume = 0;
  bool has_tkhd_matrix = false;
  uint8_t tkhd_matrix[36]{};
  uint16_t mdhd_language = kDefaultMdhdLanguageUnd;
  std::vector<uint8_t> raw_stsd;  // Complete verbatim stsd box bytes (including 8-byte header)
  std::vector<ElstSegment> elst_segments;
  uint64_t total_duration_ticks = 0;
  bool has_non_zero_cto = false;
  bool has_non_sync_sample = false;
  uint32_t sync_sample_count = 0;
  bool stsd_valid = false;
};

inline void ReserveSamplesGeometric(std::vector<SampleEntry>& vec, size_t add_count) {
  if (add_count == 0u) {
    return;
  }
  const size_t cur_size = vec.size();
  const size_t needed = cur_size + add_count;
  if (needed > vec.capacity()) {
    const size_t cur_cap = vec.capacity();
    const size_t grown = cur_cap + (cur_cap / 2u) + 4096u;
    const size_t next_cap = std::min<size_t>(kMaxSamplesPerTrack, std::max(needed, grown));
    vec.reserve(next_cap);
  }
}

struct TrexDefaults {
  uint32_t track_id = 0;
  uint32_t default_sample_duration = 0;
  uint32_t default_sample_size = 0;
  uint32_t default_sample_flags = 0;
};

struct SttsEntry {
  uint32_t sample_count = 0;
  uint32_t sample_delta = 0;
};

struct CttsEntry {
  uint32_t sample_count = 0;
  int32_t sample_offset = 0;
};

struct StscEntry {
  uint32_t first_chunk = 0;
  uint32_t samples_per_chunk = 0;
};

struct MoovTrackInfo {
  bool found = false;
  bool is_avc_or_hevc = false;
  bool has_stz2 = false;
  bool stsd_valid = false;
  uint8_t nal_length_size = 0;
  uint32_t track_id = 0;
  uint32_t timescale = 0;
  uint32_t movie_timescale = 0;
  uint32_t handler_type = 0;
  uint32_t stsd_entry_type = 0;
  uint32_t tkhd_width = 0;
  uint32_t tkhd_height = 0;
  uint16_t tkhd_alternate_group = 0;
  uint16_t tkhd_volume = 0;
  bool has_tkhd_matrix = false;
  uint8_t tkhd_matrix[36]{};
  uint16_t mdhd_language = kDefaultMdhdLanguageUnd;
  std::vector<uint8_t> raw_stsd;
  std::vector<ElstSegment> elst_segments;
  int64_t elst_media_time_ticks = 0;
  uint64_t elst_empty_delay_movie_ticks = 0;
  bool has_elst = false;
  bool has_stss = false;
  uint32_t constant_sample_size = 0;
  uint32_t sample_count = 0;
  std::vector<SttsEntry> stts;
  std::vector<CttsEntry> ctts;
  std::vector<uint32_t> stss;
  std::vector<StscEntry> stsc;
  std::vector<uint32_t> stsz_sizes;
  std::vector<uint64_t> chunk_offsets;
};

bool ParseMvhdTimescale(const uint8_t* p, size_t len, uint32_t& out_timescale) noexcept {
  if (len < 16u) {
    return false;
  }
  const uint8_t version = p[0];
  if (version == 0u) {
    out_timescale = ReadU32BE(p + 12);
    return out_timescale > 0u;
  }
  if (version == 1u) {
    if (len < 24u) {
      return false;
    }
    out_timescale = ReadU32BE(p + 20);
    return out_timescale > 0u;
  }
  return false;
}

bool ParseMvexTrex(const uint8_t* buf, size_t buf_len, size_t start, size_t end,
                   std::vector<TrexDefaults>& out_trex) {
  size_t off = start;
  while (off < end) {
    BoxHeader hdr{};
    if (!ReadBoxHeaderMem(buf, buf_len, off, end, hdr)) {
      return false;
    }
    if (hdr.type == kBoxTrex && hdr.payload_size >= 24u) {
      const uint8_t* p = buf + static_cast<size_t>(hdr.payload_offset);
      TrexDefaults t{};
      t.track_id = ReadU32BE(p + 4);
      t.default_sample_duration = ReadU32BE(p + 12);
      t.default_sample_size = ReadU32BE(p + 16);
      t.default_sample_flags = ReadU32BE(p + 20);
      out_trex.push_back(t);
    }
    off = static_cast<size_t>(hdr.offset + hdr.total_size);
  }
  return true;
}

bool ParseStsdMetadata(const uint8_t* p, size_t len, bool& out_is_avc_or_hevc,
                       uint8_t& out_nal_len_size, uint32_t& out_entry_type,
                       uint32_t& out_fallback_w_16_16, uint32_t& out_fallback_h_16_16,
                       bool& out_stsd_valid) noexcept {
  out_stsd_valid = false;
  out_entry_type = 0u;
  if (len < 8u) {
    return false;
  }
  const uint32_t entry_count = ReadU32BE(p + 4);
  if (entry_count == 0u) {
    return true;
  }
  BoxHeader entry{};
  if (!ReadBoxHeaderMem(p, len, 8u, len, entry)) {
    return false;
  }
  out_entry_type = entry.type;
  out_stsd_valid = true;

  const bool is_avc = (entry.type == kBoxAvc1 || entry.type == kBoxAvc2 ||
                       entry.type == kBoxAvc3 || entry.type == kBoxAvc4);
  const bool is_hevc = (entry.type == kBoxHvc1 || entry.type == kBoxHev1);
  const bool is_visual = is_avc || is_hevc || entry.type == kBoxAv01 || entry.type == kBoxVp09;
  if (is_visual && entry.payload_size >= 28u) {
    const uint8_t* ep = p + static_cast<size_t>(entry.payload_offset);
    const uint16_t vw = ReadU16BE(ep + 24);
    const uint16_t vh = ReadU16BE(ep + 26);
    if (vw > 0u && vh > 0u) {
      out_fallback_w_16_16 = static_cast<uint32_t>(vw) << 16;
      out_fallback_h_16_16 = static_cast<uint32_t>(vh) << 16;
    }
  }
  if (!is_avc && !is_hevc) {
    return true;
  }
  out_is_avc_or_hevc = true;

  // VisualSampleEntry fixed fields occupy 78 bytes before child boxes (avcC / hvcC).
  constexpr size_t kVisualSampleEntryHeaderBytes = 78u;
  if (entry.payload_size <= kVisualSampleEntryHeaderBytes) {
    return false;
  }
  const size_t entry_end = static_cast<size_t>(entry.payload_offset + entry.payload_size);
  size_t off = static_cast<size_t>(entry.payload_offset) + kVisualSampleEntryHeaderBytes;
  while (off < entry_end) {
    BoxHeader child{};
    if (!ReadBoxHeaderMem(p, len, off, entry_end, child)) {
      return false;
    }
    const uint8_t* cp = p + static_cast<size_t>(child.payload_offset);
    if (child.type == kBoxAvcC && child.payload_size >= 5u) {
      out_nal_len_size = static_cast<uint8_t>((cp[4] & 0x03u) + 1u);
      return true;
    }
    if (child.type == kBoxHvcC && child.payload_size >= 22u) {
      out_nal_len_size = static_cast<uint8_t>((cp[21] & 0x03u) + 1u);
      return true;
    }
    off = static_cast<size_t>(child.offset + child.total_size);
  }
  return true;
}

bool ParseStbl(const uint8_t* buf, size_t buf_len, size_t start, size_t end,
               MoovTrackInfo& info) {
  size_t off = start;
  while (off < end) {
    BoxHeader hdr{};
    if (!ReadBoxHeaderMem(buf, buf_len, off, end, hdr)) {
      return false;
    }
    const uint8_t* p = buf + static_cast<size_t>(hdr.payload_offset);
    const size_t plen = static_cast<size_t>(hdr.payload_size);

    switch (hdr.type) {
      case kBoxStsd: {
        uint32_t fb_w = 0u;
        uint32_t fb_h = 0u;
        if (!ParseStsdMetadata(p, plen, info.is_avc_or_hevc, info.nal_length_size,
                               info.stsd_entry_type, fb_w, fb_h, info.stsd_valid)) {
          return false;
        }
        if (info.tkhd_width == 0u || info.tkhd_height == 0u) {
          info.tkhd_width = fb_w;
          info.tkhd_height = fb_h;
        }
        // Capture complete raw stsd box bytes verbatim (lossless av1C/avcC/hvcC/colr/esds/dOps).
        if (info.stsd_valid && hdr.total_size >= 16u && hdr.total_size <= kMaxStsdBoxBytes &&
            hdr.offset + hdr.total_size <= buf_len) {
          const uint8_t* box_start = buf + static_cast<size_t>(hdr.offset);
          const size_t box_len = static_cast<size_t>(hdr.total_size);
          info.raw_stsd.assign(box_start, box_start + box_len);
        } else {
          info.raw_stsd.clear();
          info.stsd_valid = false;
        }
        break;
      }
      case kBoxStts: {
        if (plen < 8u) return false;
        const uint32_t count = ReadU32BE(p + 4);
        if (static_cast<uint64_t>(count) > static_cast<uint64_t>(plen - 8u) / 8u) {
          return false;
        }
        info.stts.clear();
        info.stts.reserve(count);
        for (uint32_t i = 0; i < count; ++i) {
          const uint8_t* e = p + 8u + static_cast<size_t>(i) * 8u;
          info.stts.push_back(SttsEntry{ReadU32BE(e), ReadU32BE(e + 4)});
        }
        break;
      }
      case kBoxCtts: {
        if (plen < 8u) return false;
        const uint8_t version = p[0];
        if (version > 1u) return false;
        const uint32_t count = ReadU32BE(p + 4);
        if (static_cast<uint64_t>(count) > static_cast<uint64_t>(plen - 8u) / 8u) {
          return false;
        }
        info.ctts.clear();
        info.ctts.reserve(count);
        for (uint32_t i = 0; i < count; ++i) {
          const uint8_t* e = p + 8u + static_cast<size_t>(i) * 8u;
          const int32_t cto =
              (version == 0u) ? static_cast<int32_t>(ReadU32BE(e + 4)) : ReadI32BE(e + 4);
          info.ctts.push_back(CttsEntry{ReadU32BE(e), cto});
        }
        break;
      }
      case kBoxStss: {
        if (plen < 8u) return false;
        const uint32_t count = ReadU32BE(p + 4);
        if (static_cast<uint64_t>(count) > static_cast<uint64_t>(plen - 8u) / 4u) {
          return false;
        }
        info.has_stss = true;
        info.stss.clear();
        info.stss.reserve(count);
        for (uint32_t i = 0; i < count; ++i) {
          info.stss.push_back(ReadU32BE(p + 8u + static_cast<size_t>(i) * 4u));
        }
        break;
      }
      case kBoxStsc: {
        if (plen < 8u) return false;
        const uint32_t count = ReadU32BE(p + 4);
        if (static_cast<uint64_t>(count) > static_cast<uint64_t>(plen - 8u) / 12u) {
          return false;
        }
        info.stsc.clear();
        info.stsc.reserve(count);
        for (uint32_t i = 0; i < count; ++i) {
          const uint8_t* e = p + 8u + static_cast<size_t>(i) * 12u;
          info.stsc.push_back(StscEntry{ReadU32BE(e), ReadU32BE(e + 4)});
        }
        break;
      }
      case kBoxStsz: {
        if (plen < 12u) return false;
        const uint32_t const_sz = ReadU32BE(p + 4);
        const uint32_t count = ReadU32BE(p + 8);
        if (count > kMaxSamplesPerTrack) {
          return false;
        }
        info.constant_sample_size = const_sz;
        info.sample_count = count;
        info.stsz_sizes.clear();
        if (const_sz == 0u && count > 0u) {
          if (static_cast<uint64_t>(count) > static_cast<uint64_t>(plen - 12u) / 4u) {
            return false;
          }
          info.stsz_sizes.reserve(count);
          for (uint32_t i = 0; i < count; ++i) {
            info.stsz_sizes.push_back(ReadU32BE(p + 12u + static_cast<size_t>(i) * 4u));
          }
        }
        break;
      }
      case kBoxStz2:
        info.has_stz2 = true;
        return false;
      case kBoxStco: {
        if (plen < 8u) return false;
        const uint32_t count = ReadU32BE(p + 4);
        if (static_cast<uint64_t>(count) > static_cast<uint64_t>(plen - 8u) / 4u) {
          return false;
        }
        info.chunk_offsets.clear();
        info.chunk_offsets.reserve(count);
        for (uint32_t i = 0; i < count; ++i) {
          info.chunk_offsets.push_back(
              static_cast<uint64_t>(ReadU32BE(p + 8u + static_cast<size_t>(i) * 4u)));
        }
        break;
      }
      case kBoxCo64: {
        if (plen < 8u) return false;
        const uint32_t count = ReadU32BE(p + 4);
        if (static_cast<uint64_t>(count) > static_cast<uint64_t>(plen - 8u) / 8u) {
          return false;
        }
        info.chunk_offsets.clear();
        info.chunk_offsets.reserve(count);
        for (uint32_t i = 0; i < count; ++i) {
          info.chunk_offsets.push_back(ReadU64BE(p + 8u + static_cast<size_t>(i) * 8u));
        }
        break;
      }
      default:
        break;
    }

    off = static_cast<size_t>(hdr.offset + hdr.total_size);
  }
  return true;
}

bool ParseElst(const uint8_t* p, size_t plen, MoovTrackInfo& info) {
  if (plen < 8u) {
    return false;
  }
  const uint8_t version = p[0];
  const uint32_t count = ReadU32BE(p + 4);
  if (count == 0u) {
    return true;
  }
  const size_t entry_bytes = (version == 1u) ? 20u : 12u;
  if (version > 1u ||
      static_cast<uint64_t>(count) > static_cast<uint64_t>(plen - 8u) / entry_bytes) {
    return false;
  }

  info.elst_segments.clear();
  bool captured_media_time = false;
  const uint32_t safe_count = std::min<uint32_t>(count, static_cast<uint32_t>(kMaxElstEntries));
  info.elst_segments.reserve(safe_count);
  for (uint32_t i = 0; i < safe_count; ++i) {
    const uint8_t* e = p + 8u + static_cast<size_t>(i) * entry_bytes;
    const uint64_t seg_dur = (version == 1u) ? ReadU64BE(e) : static_cast<uint64_t>(ReadU32BE(e));
    const int64_t media_time =
        (version == 1u) ? ReadI64BE(e + 8) : static_cast<int64_t>(ReadI32BE(e + 4));
    const size_t rate_off = (version == 1u) ? 16u : 8u;
    ElstSegment seg{};
    seg.segment_duration = seg_dur;
    seg.media_time = media_time;
    seg.media_rate_int = ReadI16BE(e + rate_off);
    seg.media_rate_frac = ReadI16BE(e + rate_off + 2u);
    info.elst_segments.push_back(seg);

    if (media_time == -1) {
      if (i == 0u) {
        info.elst_empty_delay_movie_ticks = seg_dur;
      }
    } else if (!captured_media_time) {
      info.has_elst = true;
      info.elst_media_time_ticks = media_time;
      captured_media_time = true;
    }
  }
  return true;
}

bool ParseTrak(const uint8_t* buf, size_t buf_len, size_t start, size_t end,
               uint32_t target_handler, uint32_t movie_timescale, MoovTrackInfo& out_info) {
  MoovTrackInfo candidate{};
  candidate.movie_timescale = movie_timescale;
  uint32_t handler_type = 0u;
  size_t stbl_start = 0u;
  size_t stbl_end = 0u;
  bool has_stbl = false;

  size_t off = start;
  while (off < end) {
    BoxHeader hdr{};
    if (!ReadBoxHeaderMem(buf, buf_len, off, end, hdr)) {
      return false;
    }
    const uint8_t* p = buf + static_cast<size_t>(hdr.payload_offset);
    const size_t plen = static_cast<size_t>(hdr.payload_size);

    if (hdr.type == kBoxTkhd) {
      if (plen >= 16u) {
        const uint8_t version = p[0];
        if (version == 0u) {
          candidate.track_id = ReadU32BE(p + 12);
          if (plen >= 84u) {
            candidate.tkhd_alternate_group = ReadU16BE(p + 34);
            candidate.tkhd_volume = ReadU16BE(p + 36);
            std::memcpy(candidate.tkhd_matrix, p + 40, 36u);
            candidate.has_tkhd_matrix = true;
            const uint32_t tw = ReadU32BE(p + 76);
            const uint32_t th = ReadU32BE(p + 80);
            if (tw > 0u) candidate.tkhd_width = tw;
            if (th > 0u) candidate.tkhd_height = th;
          }
        } else if (version == 1u && plen >= 24u) {
          candidate.track_id = ReadU32BE(p + 20);
          if (plen >= 96u) {
            candidate.tkhd_alternate_group = ReadU16BE(p + 46);
            candidate.tkhd_volume = ReadU16BE(p + 48);
            std::memcpy(candidate.tkhd_matrix, p + 52, 36u);
            candidate.has_tkhd_matrix = true;
            const uint32_t tw = ReadU32BE(p + 88);
            const uint32_t th = ReadU32BE(p + 92);
            if (tw > 0u) candidate.tkhd_width = tw;
            if (th > 0u) candidate.tkhd_height = th;
          }
        }
      }
    } else if (hdr.type == kBoxEdts) {
      size_t eoff = static_cast<size_t>(hdr.payload_offset);
      const size_t eend = static_cast<size_t>(hdr.payload_offset + hdr.payload_size);
      while (eoff < eend) {
        BoxHeader eh{};
        if (!ReadBoxHeaderMem(buf, buf_len, eoff, eend, eh)) {
          break;
        }
        if (eh.type == kBoxElst) {
          (void)ParseElst(buf + static_cast<size_t>(eh.payload_offset),
                          static_cast<size_t>(eh.payload_size), candidate);
        }
        eoff = static_cast<size_t>(eh.offset + eh.total_size);
      }
    } else if (hdr.type == kBoxMdia) {
      size_t moff = static_cast<size_t>(hdr.payload_offset);
      const size_t mend = static_cast<size_t>(hdr.payload_offset + hdr.payload_size);
      while (moff < mend) {
        BoxHeader mh{};
        if (!ReadBoxHeaderMem(buf, buf_len, moff, mend, mh)) {
          return false;
        }
        const uint8_t* mp = buf + static_cast<size_t>(mh.payload_offset);
        const size_t mplen = static_cast<size_t>(mh.payload_size);
        if (mh.type == kBoxMdhd) {
          if (mplen >= 16u && mp[0] == 0u) {
            candidate.timescale = ReadU32BE(mp + 12);
            if (mplen >= 22u) {
              candidate.mdhd_language = ReadU16BE(mp + 20);
            }
          } else if (mplen >= 24u && mp[0] == 1u) {
            candidate.timescale = ReadU32BE(mp + 20);
            if (mplen >= 34u) {
              candidate.mdhd_language = ReadU16BE(mp + 32);
            }
          }
        } else if (mh.type == kBoxHdlr) {
          if (mplen >= 12u) {
            handler_type = ReadU32BE(mp + 8);
          }
        } else if (mh.type == kBoxMinf) {
          size_t noff = static_cast<size_t>(mh.payload_offset);
          const size_t nend = static_cast<size_t>(mh.payload_offset + mh.payload_size);
          while (noff < nend) {
            BoxHeader nh{};
            if (!ReadBoxHeaderMem(buf, buf_len, noff, nend, nh)) {
              return false;
            }
            if (nh.type == kBoxStbl) {
              stbl_start = static_cast<size_t>(nh.payload_offset);
              stbl_end = static_cast<size_t>(nh.payload_offset + nh.payload_size);
              has_stbl = true;
            }
            noff = static_cast<size_t>(nh.offset + nh.total_size);
          }
        }
        moff = static_cast<size_t>(mh.offset + mh.total_size);
      }
    }

    off = static_cast<size_t>(hdr.offset + hdr.total_size);
  }

  if (handler_type != target_handler || !has_stbl || candidate.timescale == 0u) {
    return true;  // Not the track we want; keep searching.
  }

  candidate.handler_type = handler_type;
  if (!ParseStbl(buf, buf_len, stbl_start, stbl_end, candidate)) {
    return false;
  }
  candidate.found = true;
  out_info = std::move(candidate);
  return true;
}

int64_t ComputeElstDelayUs(const MoovTrackInfo& info) noexcept {
  if (info.elst_empty_delay_movie_ticks == 0u || info.movie_timescale == 0u) {
    return 0;
  }
  const int64_t ticks = static_cast<int64_t>(
      std::min<uint64_t>(info.elst_empty_delay_movie_ticks,
                         static_cast<uint64_t>(std::numeric_limits<int64_t>::max())));
  return ScaleTicksToUs(ticks, info.movie_timescale);
}

void RebaseNegativePts(std::vector<SampleEntry>& samples) noexcept {
  if (samples.empty()) {
    return;
  }
  int64_t min_pts = samples.front().pts_us;
  for (const auto& s : samples) {
    if (s.pts_us < min_pts) {
      min_pts = s.pts_us;
    }
  }
  if (min_pts < 0) {
    for (auto& s : samples) {
      if (s.pts_us <= std::numeric_limits<int64_t>::max() + min_pts) {
        s.pts_us -= min_pts;
      } else {
        s.pts_us = std::numeric_limits<int64_t>::max();
      }
    }
  }
}

bool ValidateAvccSampleBounds(SequentialSampleReader& reader, const SampleEntry& sample,
                              uint8_t nal_len_size) noexcept {
  if (nal_len_size < 1u || nal_len_size > 4u) {
    return false;
  }
  if (sample.size == 0u || sample.size > kMaxSampleBufferBytes) {
    return false;
  }
  // Inspect first sample directly through the sliding mmap window (zero heap allocation).
  if (sample.size > 256u * 1024u) {
    bool ok = false;
    const uint8_t* prefix = reader.ReadRange(sample.file_offset, nal_len_size, ok);
    if (!ok || prefix == nullptr) {
      return false;
    }
    uint32_t nal_len = 0u;
    for (uint8_t i = 0u; i < nal_len_size; ++i) {
      nal_len = (nal_len << 8) | prefix[i];
    }
    return nal_len <= sample.size - nal_len_size;
  }
  bool ok = false;
  const uint8_t* data = reader.ReadRange(sample.file_offset, sample.size, ok);
  if (!ok || data == nullptr) {
    return false;
  }
  size_t pos = 0u;
  while (pos + nal_len_size <= sample.size) {
    uint32_t nal_len = 0u;
    for (uint8_t i = 0u; i < nal_len_size; ++i) {
      nal_len = (nal_len << 8) | data[pos + i];
    }
    pos += nal_len_size;
    if (nal_len > sample.size - pos) {
      return false;
    }
    pos += nal_len;
  }
  return pos == sample.size;
}

void CopyTrackMetadataToIndex(const MoovTrackInfo& info, TrackSampleIndex& out_index) {
  out_index.nal_length_size = info.nal_length_size;
  out_index.timescale = info.timescale;
  out_index.movie_timescale = info.movie_timescale;
  out_index.handler_type = info.handler_type;
  out_index.stsd_entry_type = info.stsd_entry_type;
  out_index.tkhd_width = info.tkhd_width;
  out_index.tkhd_height = info.tkhd_height;
  out_index.tkhd_alternate_group = info.tkhd_alternate_group;
  out_index.tkhd_volume = info.tkhd_volume;
  out_index.has_tkhd_matrix = info.has_tkhd_matrix;
  if (info.has_tkhd_matrix) {
    std::memcpy(out_index.tkhd_matrix, info.tkhd_matrix, 36u);
  }
  out_index.mdhd_language = info.mdhd_language;
  out_index.raw_stsd = info.raw_stsd;
  out_index.elst_segments = info.elst_segments;
  out_index.stsd_valid = info.stsd_valid;
}

bool ExpandStandardStbl(const MoovTrackInfo& info, uint64_t file_size, bool want_video,
                        TrackSampleIndex& out_index) {
  if (info.sample_count == 0u || info.sample_count > kMaxSamplesPerTrack ||
      info.chunk_offsets.empty() || info.stsc.empty()) {
    return false;
  }

  const uint32_t total_samples = info.sample_count;
  const int64_t empty_delay_us = ComputeElstDelayUs(info);
  const int64_t elst_media_time = info.has_elst ? info.elst_media_time_ticks : 0;

  out_index.samples.clear();
  out_index.samples.reserve(total_samples);
  CopyTrackMetadataToIndex(info, out_index);
  out_index.is_fragmented = false;
  out_index.max_sample_size = 0u;
  out_index.total_duration_ticks = 0u;
  out_index.has_non_zero_cto = false;
  out_index.has_non_sync_sample = false;
  out_index.sync_sample_count = 0u;

  size_t stts_idx = 0u;
  uint32_t stts_rem = info.stts.empty() ? 0u : info.stts[0].sample_count;
  uint32_t stts_delta = info.stts.empty() ? 0u : info.stts[0].sample_delta;

  size_t ctts_idx = 0u;
  uint32_t ctts_rem = info.ctts.empty() ? 0u : info.ctts[0].sample_count;
  int32_t ctts_off = info.ctts.empty() ? 0 : info.ctts[0].sample_offset;

  size_t stss_idx = 0u;
  size_t stsc_idx = 0u;
  uint64_t dts_ticks = 0u;
  uint32_t sample_idx = 0u;

  for (size_t chunk_idx = 0; chunk_idx < info.chunk_offsets.size() && sample_idx < total_samples;
       ++chunk_idx) {
    const uint32_t chunk_1based = static_cast<uint32_t>(chunk_idx + 1u);
    while (stsc_idx + 1u < info.stsc.size() &&
           chunk_1based >= info.stsc[stsc_idx + 1u].first_chunk) {
      ++stsc_idx;
    }
    if (chunk_1based < info.stsc[stsc_idx].first_chunk) {
      return false;
    }
    const uint32_t samples_in_chunk = info.stsc[stsc_idx].samples_per_chunk;
    if (samples_in_chunk == 0u) {
      return false;
    }

    uint64_t cursor_off = info.chunk_offsets[chunk_idx];
    for (uint32_t k = 0; k < samples_in_chunk && sample_idx < total_samples; ++k) {
      const uint32_t sample_size =
          (info.constant_sample_size > 0u)
              ? info.constant_sample_size
              : ((sample_idx < info.stsz_sizes.size()) ? info.stsz_sizes[sample_idx] : 0u);
      if (sample_size == 0u || sample_size > kMaxSampleBufferBytes) {
        return false;
      }
      uint64_t sample_end = 0u;
      if (!CheckedAdd(cursor_off, sample_size, sample_end) || sample_end > file_size) {
        return false;
      }

      while (stts_rem == 0u && stts_idx + 1u < info.stts.size()) {
        ++stts_idx;
        stts_rem = info.stts[stts_idx].sample_count;
        stts_delta = info.stts[stts_idx].sample_delta;
      }
      const uint32_t cur_delta = (stts_rem > 0u) ? stts_delta : 0u;
      if (stts_rem > 0u) {
        --stts_rem;
      }

      while (ctts_rem == 0u && ctts_idx + 1u < info.ctts.size()) {
        ++ctts_idx;
        ctts_rem = info.ctts[ctts_idx].sample_count;
        ctts_off = info.ctts[ctts_idx].sample_offset;
      }
      const int32_t cur_cto = (ctts_rem > 0u) ? ctts_off : 0;
      if (ctts_rem > 0u) {
        --ctts_rem;
      }

      bool is_key = true;
      if (want_video && info.has_stss) {
        const uint32_t sample_1based = sample_idx + 1u;
        while (stss_idx < info.stss.size() && info.stss[stss_idx] < sample_1based) {
          ++stss_idx;
        }
        is_key = (stss_idx < info.stss.size() && info.stss[stss_idx] == sample_1based);
        if (info.stss.empty() && sample_idx == 0u) {
          is_key = true;
        }
      }

      if (cur_cto != 0) {
        out_index.has_non_zero_cto = true;
      }
      if (is_key) {
        ++out_index.sync_sample_count;
      } else {
        out_index.has_non_sync_sample = true;
      }

      const int64_t pts_ticks =
          static_cast<int64_t>(dts_ticks) + static_cast<int64_t>(cur_cto) - elst_media_time;
      const int64_t pts_us = ScaleTicksToUs(pts_ticks, info.timescale) + empty_delay_us;

      SampleEntry entry{};
      entry.file_offset = cursor_off;
      entry.size = sample_size;
      entry.pts_us = pts_us;
      entry.flags = is_key ? AMEDIACODEC_BUFFER_FLAG_KEY_FRAME : 0u;
      entry.duration_ticks = cur_delta;
      entry.cto_ticks = cur_cto;
      out_index.samples.push_back(entry);

      if (sample_size > out_index.max_sample_size) {
        out_index.max_sample_size = sample_size;
      }
      uint64_t next_dur = 0u;
      if (!CheckedAdd(out_index.total_duration_ticks, cur_delta, next_dur)) {
        return false;
      }
      out_index.total_duration_ticks = next_dur;
      cursor_off = sample_end;
      dts_ticks += cur_delta;
      ++sample_idx;
    }
  }

  if (out_index.samples.size() != total_samples) {
    return false;
  }

  RebaseNegativePts(out_index.samples);
  return true;
}

bool ParseMoofBox(const uint8_t* buf, size_t buf_len, uint64_t moof_offset, uint64_t file_size,
                  const MoovTrackInfo& info, const TrexDefaults& trex, bool want_video,
                  uint64_t& running_decode_time, bool& has_decode_time,
                  TrackSampleIndex& out_index) {
  uint64_t prev_traf_end = moof_offset;
  size_t off = 0u;
  while (off < buf_len) {
    BoxHeader hdr{};
    if (!ReadBoxHeaderMem(buf, buf_len, off, buf_len, hdr)) {
      return false;
    }
    if (hdr.type == kBoxTraf) {
      const size_t tstart = static_cast<size_t>(hdr.payload_offset);
      const size_t tend = static_cast<size_t>(hdr.payload_offset + hdr.payload_size);

      bool has_tfhd = false;
      uint32_t tf_track_id = 0u;
      uint64_t base_data_offset = prev_traf_end;
      uint32_t def_duration = trex.default_sample_duration;
      uint32_t def_size = trex.default_sample_size;
      uint32_t def_flags = trex.default_sample_flags;
      bool duration_is_empty = false;
      bool has_tfdt = false;
      uint64_t tfdt_time = 0u;

      size_t toff = tstart;
      while (toff < tend) {
        BoxHeader th{};
        if (!ReadBoxHeaderMem(buf, buf_len, toff, tend, th)) {
          return false;
        }
        const uint8_t* tp = buf + static_cast<size_t>(th.payload_offset);
        const size_t tlen = static_cast<size_t>(th.payload_size);

        if (th.type == kBoxTfhd) {
          if (tlen < 8u) return false;
          const uint32_t flags =
              (static_cast<uint32_t>(tp[1]) << 16) |
              (static_cast<uint32_t>(tp[2]) << 8) |
              static_cast<uint32_t>(tp[3]);
          tf_track_id = ReadU32BE(tp + 4);
          size_t cur = 8u;
          if ((flags & 0x000001u) != 0u) {
            if (cur + 8u > tlen) return false;
            base_data_offset = ReadU64BE(tp + cur);
            cur += 8u;
          } else if ((flags & 0x020000u) != 0u) {
            base_data_offset = moof_offset;
          } else {
            base_data_offset = prev_traf_end;
          }
          if ((flags & 0x000002u) != 0u) {
            if (cur + 4u > tlen) return false;
            cur += 4u;
          }
          if ((flags & 0x000008u) != 0u) {
            if (cur + 4u > tlen) return false;
            def_duration = ReadU32BE(tp + cur);
            cur += 4u;
          }
          if ((flags & 0x000010u) != 0u) {
            if (cur + 4u > tlen) return false;
            def_size = ReadU32BE(tp + cur);
            cur += 4u;
          }
          if ((flags & 0x000020u) != 0u) {
            if (cur + 4u > tlen) return false;
            def_flags = ReadU32BE(tp + cur);
            cur += 4u;
          }
          duration_is_empty = (flags & 0x010000u) != 0u;
          has_tfhd = true;
        } else if (th.type == kBoxTfdt) {
          if (tlen < 8u) return false;
          const uint8_t version = tp[0];
          if (version == 0u) {
            tfdt_time = static_cast<uint64_t>(ReadU32BE(tp + 4));
            has_tfdt = true;
          } else if (version == 1u) {
            if (tlen < 12u) return false;
            tfdt_time = ReadU64BE(tp + 4);
            has_tfdt = true;
          } else {
            return false;
          }
        }
        toff = static_cast<size_t>(th.offset + th.total_size);
      }

      if (has_tfhd && tf_track_id == info.track_id) {
        if (has_tfdt) {
          running_decode_time = tfdt_time;
          has_decode_time = true;
        } else if (!has_decode_time) {
          running_decode_time = 0u;
          has_decode_time = true;
        }

        const int64_t empty_delay_us = ComputeElstDelayUs(info);
        const int64_t elst_media_time = info.has_elst ? info.elst_media_time_ticks : 0;
        uint64_t cursor_off = base_data_offset;

        toff = tstart;
        while (toff < tend) {
          BoxHeader th{};
          if (!ReadBoxHeaderMem(buf, buf_len, toff, tend, th)) {
            return false;
          }
          if (th.type == kBoxTrun) {
            const uint8_t* tp = buf + static_cast<size_t>(th.payload_offset);
            const size_t tlen = static_cast<size_t>(th.payload_size);
            if (tlen < 8u) return false;
            const uint8_t version = tp[0];
            const uint32_t flags =
                (static_cast<uint32_t>(tp[1]) << 16) |
                (static_cast<uint32_t>(tp[2]) << 8) |
                static_cast<uint32_t>(tp[3]);
            const uint32_t sample_count = ReadU32BE(tp + 4);
            if (sample_count > kMaxSamplesPerTrack ||
                sample_count > kMaxSamplesPerTrack - out_index.samples.size()) {
              return false;
            }
            size_t cur = 8u;
            if ((flags & 0x000001u) != 0u) {
              if (cur + 4u > tlen) return false;
              const int32_t data_offset = ReadI32BE(tp + cur);
              cur += 4u;
              if (!CheckedAddSigned(base_data_offset, static_cast<int64_t>(data_offset),
                                    cursor_off)) {
                return false;
              }
            }
            bool has_first_flags = false;
            uint32_t first_sample_flags = 0u;
            if ((flags & 0x000004u) != 0u) {
              if (cur + 4u > tlen) return false;
              first_sample_flags = ReadU32BE(tp + cur);
              has_first_flags = true;
              cur += 4u;
            }

            const bool has_dur = (flags & 0x000100u) != 0u;
            const bool has_sz = (flags & 0x000200u) != 0u;
            const bool has_fl = (flags & 0x000400u) != 0u;
            const bool has_cto = (flags & 0x000800u) != 0u;
            const size_t per_sample_bytes =
                (has_dur ? 4u : 0u) + (has_sz ? 4u : 0u) +
                (has_fl ? 4u : 0u) + (has_cto ? 4u : 0u);
            if (static_cast<uint64_t>(sample_count) * per_sample_bytes >
                static_cast<uint64_t>(tlen - cur)) {
              return false;
            }

            if (!duration_is_empty) {
              ReserveSamplesGeometric(out_index.samples, sample_count);
              for (uint32_t s = 0; s < sample_count; ++s) {
                uint32_t dur = def_duration;
                if (has_dur) {
                  dur = ReadU32BE(tp + cur);
                  cur += 4u;
                }
                uint32_t sz = def_size;
                if (has_sz) {
                  sz = ReadU32BE(tp + cur);
                  cur += 4u;
                }
                uint32_t sflags = (s == 0u && has_first_flags) ? first_sample_flags : def_flags;
                if (has_fl) {
                  sflags = ReadU32BE(tp + cur);
                  cur += 4u;
                }
                int32_t cto = 0;
                if (has_cto) {
                  cto = (version == 0u) ? static_cast<int32_t>(ReadU32BE(tp + cur))
                                        : ReadI32BE(tp + cur);
                  cur += 4u;
                }

                if (sz == 0u || sz > kMaxSampleBufferBytes) {
                  return false;
                }
                uint64_t sample_end = 0u;
                if (!CheckedAdd(cursor_off, sz, sample_end) || sample_end > file_size) {
                  return false;
                }

                const bool is_key = !want_video || ((sflags & kIsoSampleFlagNonSync) == 0u);
                const int64_t pts_ticks =
                    static_cast<int64_t>(running_decode_time) + static_cast<int64_t>(cto) -
                    elst_media_time;
                const int64_t pts_us = ScaleTicksToUs(pts_ticks, info.timescale) + empty_delay_us;

                if (cto != 0) {
                  out_index.has_non_zero_cto = true;
                }
                if (is_key) {
                  ++out_index.sync_sample_count;
                } else {
                  out_index.has_non_sync_sample = true;
                }

                SampleEntry entry{};
                entry.file_offset = cursor_off;
                entry.size = sz;
                entry.pts_us = pts_us;
                entry.flags = is_key ? AMEDIACODEC_BUFFER_FLAG_KEY_FRAME : 0u;
                entry.duration_ticks = dur;
                entry.cto_ticks = cto;
                out_index.samples.push_back(entry);

                if (sz > out_index.max_sample_size) {
                  out_index.max_sample_size = sz;
                }
                uint64_t next_dur = 0u;
                if (!CheckedAdd(out_index.total_duration_ticks, dur, next_dur)) {
                  return false;
                }
                out_index.total_duration_ticks = next_dur;
                cursor_off = sample_end;
                running_decode_time += dur;
              }
            }
          }
          toff = static_cast<size_t>(th.offset + th.total_size);
        }
        prev_traf_end = cursor_off;
      }
    }
    off = static_cast<size_t>(hdr.offset + hdr.total_size);
  }
  return true;
}

bool BuildIsoBmffSampleIndex(SequentialSampleReader& reader, bool want_video,
                             bool expect_avc_or_hevc, TrackSampleIndex& out_index) {
  out_index = TrackSampleIndex{};
  const uint64_t file_size = reader.file_size();
  const uint32_t target_handler = want_video ? kHandlerVide : kHandlerSoun;

  MoovTrackInfo track_info{};
  std::vector<TrexDefaults> trex_list;
  bool found_moov = false;
  bool has_moof = false;
  uint64_t running_decode_time = 0u;
  bool has_decode_time = false;

  uint64_t offset = 0u;
  while (offset < file_size) {
    BoxHeader hdr{};
    if (!ReadBoxHeaderFromReader(reader, offset, hdr)) {
      return false;
    }

    if (hdr.type == kBoxMoov) {
      if (hdr.payload_size == 0u || hdr.payload_size > kMaxMetadataBoxBytes) {
        return false;
      }
      bool ok = false;
      const uint8_t* meta_ptr =
          reader.ReadRange(hdr.payload_offset, static_cast<size_t>(hdr.payload_size), ok);
      if (!ok || meta_ptr == nullptr) {
        return false;
      }
      const size_t meta_len = static_cast<size_t>(hdr.payload_size);
      found_moov = true;

      uint32_t movie_timescale = 1000u;
      size_t moff = 0u;
      while (moff < meta_len) {
        BoxHeader ch{};
        if (!ReadBoxHeaderMem(meta_ptr, meta_len, moff, meta_len, ch)) {
          return false;
        }
        if (ch.type == kBoxMvhd) {
          (void)ParseMvhdTimescale(meta_ptr + static_cast<size_t>(ch.payload_offset),
                                   static_cast<size_t>(ch.payload_size), movie_timescale);
        } else if (ch.type == kBoxMvex) {
          if (!ParseMvexTrex(meta_ptr, meta_len, static_cast<size_t>(ch.payload_offset),
                             static_cast<size_t>(ch.payload_offset + ch.payload_size),
                             trex_list)) {
            return false;
          }
        }
        moff = static_cast<size_t>(ch.offset + ch.total_size);
      }

      moff = 0u;
      while (moff < meta_len && !track_info.found) {
        BoxHeader ch{};
        if (!ReadBoxHeaderMem(meta_ptr, meta_len, moff, meta_len, ch)) {
          return false;
        }
        if (ch.type == kBoxTrak) {
          if (!ParseTrak(meta_ptr, meta_len, static_cast<size_t>(ch.payload_offset),
                         static_cast<size_t>(ch.payload_offset + ch.payload_size), target_handler,
                         movie_timescale, track_info)) {
            return false;
          }
        }
        moff = static_cast<size_t>(ch.offset + ch.total_size);
      }

      if (!track_info.found || track_info.has_stz2) {
        return false;
      }
      if ((expect_avc_or_hevc || track_info.is_avc_or_hevc) &&
          (track_info.nal_length_size < 1u || track_info.nal_length_size > 4u)) {
        return false;
      }

      if (track_info.sample_count > 0u) {
        if (!ExpandStandardStbl(track_info, file_size, want_video, out_index)) {
          return false;
        }
        if (out_index.nal_length_size > 0u && !out_index.samples.empty()) {
          if (!ValidateAvccSampleBounds(reader, out_index.samples.front(),
                                        out_index.nal_length_size)) {
            return false;
          }
        }
        return true;
      }

      CopyTrackMetadataToIndex(track_info, out_index);
      out_index.is_fragmented = true;
    } else if (hdr.type == kBoxMoof) {
      if (!found_moov || !track_info.found) {
        return false;
      }
      if (hdr.payload_size == 0u || hdr.payload_size > kMaxMetadataBoxBytes) {
        return false;
      }
      has_moof = true;
      bool ok = false;
      const uint8_t* meta_ptr =
          reader.ReadRange(hdr.payload_offset, static_cast<size_t>(hdr.payload_size), ok);
      if (!ok || meta_ptr == nullptr) {
        return false;
      }
      const size_t meta_len = static_cast<size_t>(hdr.payload_size);
      TrexDefaults trex{};
      for (const auto& t : trex_list) {
        if (t.track_id == track_info.track_id) {
          trex = t;
          break;
        }
      }
      if (!ParseMoofBox(meta_ptr, meta_len, hdr.offset, file_size, track_info, trex, want_video,
                        running_decode_time, has_decode_time, out_index)) {
        return false;
      }
    }

    offset = hdr.offset + hdr.total_size;
  }

  if (!found_moov || !track_info.found || !has_moof || out_index.samples.empty()) {
    return false;
  }

  RebaseNegativePts(out_index.samples);

  if (out_index.nal_length_size > 0u && !out_index.samples.empty()) {
    if (!ValidateAvccSampleBounds(reader, out_index.samples.front(), out_index.nal_length_size)) {
      return false;
    }
  }
  return true;
}

// Fast raw-pointer AVCC/HVCC length-prefixed -> Annex-B (00 00 00 01) converter.
// Zero heap allocations per sample when out_buf is pre-sized before the mux loop.
bool ConvertLengthPrefixedToAnnexB(const uint8_t* src, size_t src_len, uint8_t nal_len_size,
                                   std::vector<uint8_t>& out_buf, size_t& out_len) {
  out_len = 0u;
  if (nal_len_size < 1u || nal_len_size > 4u || src_len < nal_len_size) {
    return false;
  }

  static constexpr uint8_t kStartCode[4] = {0x00u, 0x00u, 0x00u, 0x01u};

  // Common fast path: 4-byte NALU prefixes yield output length <= input length strictly.
  if (nal_len_size == 4u) {
    if (out_buf.size() < src_len) {
      out_buf.resize(src_len);
    }
    uint8_t* dst = out_buf.data();
    size_t pos = 0u;
    size_t written = 0u;
    while (pos + 4u <= src_len) {
      const uint32_t nal_len = ReadU32BE(src + pos);
      pos += 4u;
      if (nal_len > src_len - pos) {
        return false;
      }
      if (nal_len == 0u) {
        continue;
      }
      std::memcpy(dst + written, kStartCode, 4u);
      written += 4u;
      std::memcpy(dst + written, src + pos, nal_len);
      written += nal_len;
      pos += nal_len;
    }
    if (written == 0u || pos != src_len) {
      return false;
    }
    out_len = written;
    return true;
  }

  // General path for 1/2/3-byte prefixes: validate and compute exact output byte count first.
  size_t pos = 0u;
  size_t total_out = 0u;
  while (pos + nal_len_size <= src_len) {
    uint32_t nal_len = 0u;
    for (uint8_t i = 0u; i < nal_len_size; ++i) {
      nal_len = (nal_len << 8) | src[pos + i];
    }
    pos += nal_len_size;
    if (nal_len > src_len - pos) {
      return false;
    }
    if (nal_len > 0u) {
      if (total_out > kMaxSampleBufferBytes - 4u || nal_len > kMaxSampleBufferBytes - 4u - total_out) {
        return false;
      }
      total_out += 4u + nal_len;
    }
    pos += nal_len;
  }
  if (total_out == 0u || pos != src_len) {
    return false;
  }
  if (out_buf.size() < total_out) {
    out_buf.resize(total_out);
  }
  uint8_t* dst = out_buf.data();
  pos = 0u;
  size_t written = 0u;
  while (pos + nal_len_size <= src_len) {
    uint32_t nal_len = 0u;
    for (uint8_t i = 0u; i < nal_len_size; ++i) {
      nal_len = (nal_len << 8) | src[pos + i];
    }
    pos += nal_len_size;
    if (nal_len == 0u) {
      continue;
    }
    std::memcpy(dst + written, kStartCode, 4u);
    written += 4u;
    std::memcpy(dst + written, src + pos, nal_len);
    written += nal_len;
    pos += nal_len;
  }
  out_len = written;
  return true;
}

inline int32_t WriteZeroIpcVideoSample(SequentialSampleReader& video_reader,
                                       const TrackSampleIndex& video_idx, size_t vi,
                                       size_t mux_video_track, AMediaMuxer* muxer,
                                       std::vector<uint8_t>& annexb_buf) {
  const SampleEntry& s = video_idx.samples[vi];
  bool ok = false;
  const uint8_t* ptr = video_reader.ReadRange(s.file_offset, s.size, ok);
  if (!ok || ptr == nullptr) {
    __android_log_print(ANDROID_LOG_ERROR, kTag,
                        "Zero-IPC video read failed (idx=%zu, off=%llu, size=%u)", vi,
                        static_cast<unsigned long long>(s.file_offset), s.size);
    return -EIO;
  }

  const uint8_t* write_ptr = ptr;
  size_t write_len = s.size;
  if (video_idx.nal_length_size > 0u) {
    if (!ConvertLengthPrefixedToAnnexB(ptr, s.size, video_idx.nal_length_size, annexb_buf,
                                       write_len)) {
      __android_log_print(ANDROID_LOG_ERROR, kTag,
                          "AVCC/HVCC -> Annex-B conversion failed (idx=%zu, size=%u, lenSz=%u)", vi,
                          s.size, static_cast<unsigned>(video_idx.nal_length_size));
      return kErrWriteSample;
    }
    write_ptr = annexb_buf.data();
  }

  AMediaCodecBufferInfo info{};
  info.offset = 0;
  info.size = static_cast<int32_t>(write_len);
  info.presentationTimeUs = s.pts_us;
  info.flags = s.flags;
  const media_status_t st = AMediaMuxer_writeSampleData(muxer, mux_video_track, write_ptr, &info);
  if (st != AMEDIA_OK) {
    __android_log_print(
        ANDROID_LOG_ERROR, kTag,
        "AMediaMuxer_writeSampleData failed (status=%d, track=video, pts=%lld, size=%zu)",
        static_cast<int>(st), static_cast<long long>(s.pts_us), write_len);
    return kErrWriteSample;
  }
  return 0;
}

inline int32_t WriteZeroIpcAudioSample(SequentialSampleReader& audio_reader,
                                       const TrackSampleIndex& audio_idx, size_t ai,
                                       size_t mux_audio_track, AMediaMuxer* muxer) {
  const SampleEntry& s = audio_idx.samples[ai];
  bool ok = false;
  const uint8_t* ptr = audio_reader.ReadRange(s.file_offset, s.size, ok);
  if (!ok || ptr == nullptr) {
    __android_log_print(ANDROID_LOG_ERROR, kTag,
                        "Zero-IPC audio read failed (idx=%zu, off=%llu, size=%u)", ai,
                        static_cast<unsigned long long>(s.file_offset), s.size);
    return -EIO;
  }

  AMediaCodecBufferInfo info{};
  info.offset = 0;
  info.size = static_cast<int32_t>(s.size);
  info.presentationTimeUs = s.pts_us;
  info.flags = s.flags;
  const media_status_t st = AMediaMuxer_writeSampleData(muxer, mux_audio_track, ptr, &info);
  if (st != AMEDIA_OK) {
    __android_log_print(
        ANDROID_LOG_ERROR, kTag,
        "AMediaMuxer_writeSampleData failed (status=%d, track=audio, pts=%lld, size=%u)",
        static_cast<int>(st), static_cast<long long>(s.pts_us), s.size);
    return kErrWriteSample;
  }
  return 0;
}

// Writes samples in 1.5-second PTS-aligned track runs directly from sliding 8 MiB mmap windows.
int32_t MuxChunkedZeroIpc(SequentialSampleReader& video_reader, const TrackSampleIndex& video_idx,
                          size_t mux_video_track, SequentialSampleReader& audio_reader,
                          const TrackSampleIndex& audio_idx, size_t mux_audio_track,
                          AMediaMuxer* muxer, uint64_t& out_video_samples,
                          uint64_t& out_audio_samples, uint64_t& out_runs) {
  std::vector<uint8_t> annexb_buf;
  if (video_idx.nal_length_size > 0u) {
    const size_t base_cap = video_idx.max_sample_size;
    const size_t pre_size =
        (video_idx.nal_length_size == 4u)
            ? base_cap
            : std::min<size_t>(base_cap + std::max<size_t>(base_cap / 2u, 256u),
                               kMaxSampleBufferBytes);
    annexb_buf.resize(pre_size);
  }

  size_t vi = 0u;
  size_t ai = 0u;
  uint64_t runs = 0u;
  const size_t v_total = video_idx.samples.size();
  const size_t a_total = audio_idx.samples.size();

  while (vi < v_total || ai < a_total) {
    int64_t anchor_pts = 0;
    if (vi < v_total && ai < a_total) {
      anchor_pts = std::min(video_idx.samples[vi].pts_us, audio_idx.samples[ai].pts_us);
    } else if (vi < v_total) {
      anchor_pts = video_idx.samples[vi].pts_us;
    } else {
      anchor_pts = audio_idx.samples[ai].pts_us;
    }
    const int64_t bucket_end_us = AddPtsClamped(anchor_pts, kInterleaveChunkUs);

    // Run 1: consecutive video samples within the 1.5s PTS bucket (zero-copy for AV1/VP9).
    const size_t vi_start = vi;
    while (vi < v_total) {
      const SampleEntry& s = video_idx.samples[vi];
      if (s.pts_us >= bucket_end_us && (vi > vi_start || ai < a_total)) {
        break;
      }
      const int32_t rc = WriteZeroIpcVideoSample(video_reader, video_idx, vi, mux_video_track,
                                                 muxer, annexb_buf);
      if (rc != 0) {
        return rc;
      }
      ++vi;
    }
    if (vi > vi_start) {
      ++runs;
    }

    // Run 2: consecutive audio samples within the 1.5s PTS bucket (zero-copy mmap pointer).
    const size_t ai_start = ai;
    while (ai < a_total) {
      const SampleEntry& s = audio_idx.samples[ai];
      if (s.pts_us >= bucket_end_us && (ai > ai_start || vi < v_total)) {
        break;
      }
      const int32_t rc =
          WriteZeroIpcAudioSample(audio_reader, audio_idx, ai, mux_audio_track, muxer);
      if (rc != 0) {
        return rc;
      }
      ++ai;
    }
    if (ai > ai_start) {
      ++runs;
    }

    // Strict forward-progress guarantee even on extreme INT64_MAX PTS outliers.
    if (vi == vi_start && ai == ai_start) {
      if (vi < v_total) {
        const int32_t rc = WriteZeroIpcVideoSample(video_reader, video_idx, vi, mux_video_track,
                                                   muxer, annexb_buf);
        if (rc != 0) {
          return rc;
        }
        ++vi;
        ++runs;
      } else if (ai < a_total) {
        const int32_t rc =
            WriteZeroIpcAudioSample(audio_reader, audio_idx, ai, mux_audio_track, muxer);
        if (rc != 0) {
          return rc;
        }
        ++ai;
        ++runs;
      }
    }
  }

  out_video_samples = vi;
  out_audio_samples = ai;
  out_runs = runs;
  return (vi > 0u && ai > 0u) ? 0 : kErrNoSamples;
}

// ============================================================================
// Pure C++20 Direct Fast-Start MP4 ISOBMFF Remuxer (Zero AMediaMuxer/MPEG4Writer)
// ============================================================================

enum class DirectMuxStatus {
  kOk,
  kFallback,
  kFatalIoError,
};

struct DirectMuxStats {
  uint64_t video_samples = 0u;
  uint64_t audio_samples = 0u;
  uint64_t chunks = 0u;
  size_t moov_bytes = 0u;
  uint64_t mdat_bytes = 0u;
  bool used_mmap = false;
  int32_t error_code = 0;
};

int32_t WriteExactFd(int fd, const uint8_t* src, size_t len) noexcept {
  size_t done = 0u;
  while (done < len) {
    const ssize_t n = ::write(fd, src + done, len - done);
    if (n > 0) {
      done += static_cast<size_t>(n);
    } else if (n < 0 && errno == EINTR) {
      continue;
    } else {
      return (errno != 0) ? -errno : -EIO;
    }
  }
  return 0;
}

// Contiguous 8 MiB page-aligned sequential writer (runtime sysconf(_SC_PAGESIZE)).
// Flushes large blocks directly via write(), eliminating per-sample syscalls and locks.
class BufferedFileWriter {
 public:
  BufferedFileWriter(int fd, size_t page_size) noexcept : fd_(fd), buffer_(page_size) {}

  bool Init() noexcept {
    const size_t target = AlignUp(std::max(kOutputBufferBytes, buffer_.page_size()),
                                  buffer_.page_size());
    return buffer_.EnsureCapacity(target, target);
  }

  int32_t WriteAll(const uint8_t* src, size_t len) noexcept {
    if (len == 0u) {
      return 0;
    }
    if (src == nullptr) {
      return -EINVAL;
    }
    const size_t cap = buffer_.capacity();
    if (cap == 0u || buffer_.data() == nullptr) {
      return -ENOMEM;
    }

    size_t remaining = len;
    const uint8_t* ptr = src;

    if (used_ > 0u) {
      const size_t space = cap - used_;
      if (remaining < space) {
        std::memcpy(buffer_.data() + used_, ptr, remaining);
        used_ += remaining;
        total_written_ += remaining;
        return 0;
      }
      std::memcpy(buffer_.data() + used_, ptr, space);
      used_ += space;
      ptr += space;
      remaining -= space;
      total_written_ += space;
      const int32_t rc = Flush();
      if (rc != 0) {
        return rc;
      }
    }

    if (remaining >= cap) {
      const int32_t rc = WriteExactFd(fd_, ptr, remaining);
      if (rc != 0) {
        return rc;
      }
      total_written_ += remaining;
      return 0;
    }

    if (remaining > 0u) {
      std::memcpy(buffer_.data(), ptr, remaining);
      used_ = remaining;
      total_written_ += remaining;
    }
    return 0;
  }

  int32_t Flush() noexcept {
    if (used_ == 0u) {
      return 0;
    }
    const int32_t rc = WriteExactFd(fd_, buffer_.data(), used_);
    if (rc != 0) {
      return rc;
    }
    used_ = 0u;
    return 0;
  }

  uint64_t total_written() const noexcept { return total_written_; }

 private:
  int fd_ = -1;
  PageAlignedBuffer buffer_;
  size_t used_ = 0u;
  uint64_t total_written_ = 0u;
};

class IsoBoxWriter {
 public:
  explicit IsoBoxWriter(size_t reserve_bytes = 0u) {
    if (reserve_bytes > 0u) {
      buf_.reserve(std::min(reserve_bytes, kMaxMetadataBoxBytes));
    }
  }

  void WriteU8(uint8_t v) { buf_.push_back(v); }

  void WriteU16(uint16_t v) {
    buf_.push_back(static_cast<uint8_t>((v >> 8) & 0xFFu));
    buf_.push_back(static_cast<uint8_t>(v & 0xFFu));
  }

  void WriteI16(int16_t v) { WriteU16(static_cast<uint16_t>(v)); }

  void WriteU24(uint32_t v) {
    buf_.push_back(static_cast<uint8_t>((v >> 16) & 0xFFu));
    buf_.push_back(static_cast<uint8_t>((v >> 8) & 0xFFu));
    buf_.push_back(static_cast<uint8_t>(v & 0xFFu));
  }

  void WriteU32(uint32_t v) {
    const size_t pos = buf_.size();
    buf_.resize(pos + 4u);
    WriteU32BEAt(buf_.data() + pos, v);
  }

  void WriteI32(int32_t v) { WriteU32(static_cast<uint32_t>(v)); }

  void WriteU64(uint64_t v) {
    const size_t pos = buf_.size();
    buf_.resize(pos + 8u);
    WriteU64BEAt(buf_.data() + pos, v);
  }

  void WriteI64(int64_t v) { WriteU64(static_cast<uint64_t>(v)); }

  void WriteZeros(size_t count) { buf_.insert(buf_.end(), count, 0u); }

  void WriteBytes(const uint8_t* data, size_t len) {
    if (len > 0u) {
      if (buf_.size() > kMaxMetadataBoxBytes || len > kMaxMetadataBoxBytes - buf_.size()) {
        overflow_ = true;
        return;
      }
      buf_.insert(buf_.end(), data, data + len);
    }
  }

  void WriteIdentityMatrix() {
    WriteU32(0x00010000u);
    WriteU32(0u);
    WriteU32(0u);
    WriteU32(0u);
    WriteU32(0x00010000u);
    WriteU32(0u);
    WriteU32(0u);
    WriteU32(0u);
    WriteU32(0x40000000u);
  }

  size_t BeginBox(uint32_t fourcc) {
    const size_t start = buf_.size();
    WriteU32(0u);
    WriteU32(fourcc);
    return start;
  }

  size_t BeginFullBox(uint32_t fourcc, uint8_t version, uint32_t flags) {
    const size_t start = BeginBox(fourcc);
    WriteU8(version);
    WriteU24(flags);
    return start;
  }

  void EndBox(size_t start) noexcept {
    if (start > buf_.size()) {
      overflow_ = true;
      return;
    }
    const size_t box_size = buf_.size() - start;
    if (box_size > std::numeric_limits<uint32_t>::max() || buf_.size() > kMaxMetadataBoxBytes) {
      overflow_ = true;
      return;
    }
    WriteU32BEAt(buf_.data() + start, static_cast<uint32_t>(box_size));
  }

  void PatchU64(size_t pos, uint64_t v) noexcept {
    if (pos + 8u <= buf_.size()) {
      WriteU64BEAt(buf_.data() + pos, v);
    } else {
      overflow_ = true;
    }
  }

  size_t size() const noexcept { return buf_.size(); }
  bool overflow() const noexcept { return overflow_; }
  const uint8_t* data() const noexcept { return buf_.data(); }
  uint8_t* data() noexcept { return buf_.data(); }

 private:
  std::vector<uint8_t> buf_;
  bool overflow_ = false;
};

struct ChunkRef {
  uint8_t track_idx = 0u;  // 0 = video, 1 = audio
  uint32_t first_sample = 0u;
  uint32_t sample_count = 0u;
  uint64_t byte_size = 0u;
  uint64_t mdat_rel_offset = 0u;
};

struct DirectChunkPlan {
  std::vector<ChunkRef> chunks;
  std::vector<uint32_t> video_samples_per_chunk;
  std::vector<uint64_t> video_chunk_rel_offsets;
  std::vector<uint32_t> audio_samples_per_chunk;
  std::vector<uint64_t> audio_chunk_rel_offsets;
  uint64_t total_mdat_payload_bytes = 0u;
};

bool IsSupportedDirectVideoEntry(uint32_t fourcc) noexcept {
  return fourcc == kBoxAv01 || fourcc == kBoxAvc1 || fourcc == kBoxAvc2 ||
         fourcc == kBoxAvc3 || fourcc == kBoxAvc4 || fourcc == kBoxHvc1 ||
         fourcc == kBoxHev1 || fourcc == kBoxVp09;
}

bool IsSupportedDirectAudioEntry(uint32_t fourcc) noexcept {
  return fourcc == kBoxMp4a || fourcc == kBoxOpus || fourcc == kBoxFlac ||
         fourcc == kBoxEc3 || fourcc == kBoxAc3;
}

bool ValidateTrackForDirectFastStart(const TrackSampleIndex& idx, bool is_video) noexcept {
  if (!idx.stsd_valid || idx.raw_stsd.size() < 16u || idx.timescale == 0u ||
      idx.samples.empty() || idx.total_duration_ticks == 0u) {
    return false;
  }
  if (ReadU32BE(idx.raw_stsd.data()) != static_cast<uint32_t>(idx.raw_stsd.size()) ||
      ReadU32BE(idx.raw_stsd.data() + 4u) != kBoxStsd) {
    return false;
  }
  if (ReadU32BE(idx.raw_stsd.data() + 12u) == 0u) {
    return false;
  }
  if (is_video) {
    if (idx.handler_type != kHandlerVide || !IsSupportedDirectVideoEntry(idx.stsd_entry_type)) {
      return false;
    }
    if (idx.tkhd_width == 0u || idx.tkhd_height == 0u) {
      return false;
    }
    if (idx.has_non_sync_sample && idx.sync_sample_count == 0u) {
      return false;
    }
  } else {
    if (idx.handler_type != kHandlerSoun || !IsSupportedDirectAudioEntry(idx.stsd_entry_type)) {
      return false;
    }
  }
  return true;
}

bool BuildDirectChunkPlan(const TrackSampleIndex& video_idx, const TrackSampleIndex& audio_idx,
                          DirectChunkPlan& out_plan) {
  out_plan = DirectChunkPlan{};
  const size_t v_total = video_idx.samples.size();
  const size_t a_total = audio_idx.samples.size();
  if (v_total == 0u || a_total == 0u) {
    return false;
  }

  size_t vi = 0u;
  size_t ai = 0u;
  uint64_t mdat_cursor = 0u;

  auto push_chunk = [&](uint8_t track_idx, const TrackSampleIndex& tidx, size_t first_idx,
                        size_t end_idx) -> bool {
    const uint32_t count = static_cast<uint32_t>(end_idx - first_idx);
    uint64_t chunk_bytes = 0u;
    for (size_t i = first_idx; i < end_idx; ++i) {
      if (tidx.samples[i].size == 0u) {
        return false;
      }
      if (!CheckedAdd(chunk_bytes, tidx.samples[i].size, chunk_bytes)) {
        return false;
      }
    }
    uint64_t next_cursor = 0u;
    if (!CheckedAdd(mdat_cursor, chunk_bytes, next_cursor)) {
      return false;
    }
    ChunkRef ref{};
    ref.track_idx = track_idx;
    ref.first_sample = static_cast<uint32_t>(first_idx);
    ref.sample_count = count;
    ref.byte_size = chunk_bytes;
    ref.mdat_rel_offset = mdat_cursor;
    out_plan.chunks.push_back(ref);
    if (track_idx == 0u) {
      out_plan.video_samples_per_chunk.push_back(count);
      out_plan.video_chunk_rel_offsets.push_back(mdat_cursor);
    } else {
      out_plan.audio_samples_per_chunk.push_back(count);
      out_plan.audio_chunk_rel_offsets.push_back(mdat_cursor);
    }
    mdat_cursor = next_cursor;
    return true;
  };

  while (vi < v_total || ai < a_total) {
    int64_t anchor_pts = 0;
    if (vi < v_total && ai < a_total) {
      anchor_pts = std::min(video_idx.samples[vi].pts_us, audio_idx.samples[ai].pts_us);
    } else if (vi < v_total) {
      anchor_pts = video_idx.samples[vi].pts_us;
    } else {
      anchor_pts = audio_idx.samples[ai].pts_us;
    }
    const int64_t bucket_end_us = AddPtsClamped(anchor_pts, kInterleaveChunkUs);

    const size_t vi_start = vi;
    while (vi < v_total) {
      if (video_idx.samples[vi].pts_us >= bucket_end_us && (vi > vi_start || ai < a_total)) {
        break;
      }
      ++vi;
    }
    if (vi > vi_start) {
      if (!push_chunk(0u, video_idx, vi_start, vi)) {
        return false;
      }
    }

    const size_t ai_start = ai;
    while (ai < a_total) {
      if (audio_idx.samples[ai].pts_us >= bucket_end_us && (ai > ai_start || vi < v_total)) {
        break;
      }
      ++ai;
    }
    if (ai > ai_start) {
      if (!push_chunk(1u, audio_idx, ai_start, ai)) {
        return false;
      }
    }

    // Strict forward-progress guarantee even on extreme INT64_MAX PTS outliers.
    if (vi == vi_start && ai == ai_start) {
      if (vi < v_total) {
        if (!push_chunk(0u, video_idx, vi, vi + 1u)) {
          return false;
        }
        ++vi;
      } else if (ai < a_total) {
        if (!push_chunk(1u, audio_idx, ai, ai + 1u)) {
          return false;
        }
        ++ai;
      }
    }
  }

  out_plan.total_mdat_payload_bytes = mdat_cursor;
  return out_plan.total_mdat_payload_bytes > 0u &&
         !out_plan.video_chunk_rel_offsets.empty() &&
         !out_plan.audio_chunk_rel_offsets.empty() &&
         vi == v_total &&
         ai == a_total;
}

uint64_t ComputeTrackMovieDuration(const TrackSampleIndex& idx, uint32_t out_movie_ts,
                                   std::vector<ElstSegment>& out_elst) {
  const uint64_t media_movie_dur =
      ScaleTicksBetween(idx.total_duration_ticks, idx.timescale, out_movie_ts);
  out_elst.clear();
  if (idx.elst_segments.empty()) {
    return media_movie_dur;
  }

  const uint32_t src_movie_ts = (idx.movie_timescale > 0u) ? idx.movie_timescale : out_movie_ts;
  uint64_t sum_dur = 0u;
  out_elst.reserve(idx.elst_segments.size());
  for (const ElstSegment& seg : idx.elst_segments) {
    ElstSegment mapped = seg;
    if (seg.segment_duration == 0u && seg.media_time >= 0) {
      const uint64_t media_skip = static_cast<uint64_t>(seg.media_time);
      const uint64_t playable_ticks =
          (media_skip < idx.total_duration_ticks) ? (idx.total_duration_ticks - media_skip) : 0u;
      mapped.segment_duration =
          (playable_ticks > 0u) ? ScaleTicksBetween(playable_ticks, idx.timescale, out_movie_ts)
                                : media_movie_dur;
    } else {
      mapped.segment_duration = ScaleTicksBetween(seg.segment_duration, src_movie_ts, out_movie_ts);
      if (mapped.segment_duration == 0u && seg.segment_duration > 0u) {
        mapped.segment_duration = 1u;
      }
    }
    uint64_t next_sum = 0u;
    if (CheckedAdd(sum_dur, mapped.segment_duration, next_sum)) {
      sum_dur = next_sum;
    } else {
      sum_dur = std::numeric_limits<uint64_t>::max();
    }
    out_elst.push_back(mapped);
  }
  return (sum_dur > 0u) ? sum_dur : media_movie_dur;
}

uint32_t PrimaryCompatBrandForVideo(uint32_t entry_type) noexcept {
  if (entry_type == kBoxAv01) {
    return kBoxAv01;
  }
  if (entry_type == kBoxAvc1 || entry_type == kBoxAvc2 || entry_type == kBoxAvc3 ||
      entry_type == kBoxAvc4) {
    return kBoxAvc1;
  }
  if (entry_type == kBoxHvc1 || entry_type == kBoxHev1) {
    return kBoxHvc1;
  }
  if (entry_type == kBoxVp09) {
    return kBoxVp09;
  }
  return 0u;
}

void BuildFtypBox(uint32_t video_entry_type, IsoBoxWriter& writer) {
  const size_t start = writer.BeginBox(kBoxFtyp);
  writer.WriteU32(kBrandIsom);   // major_brand
  writer.WriteU32(0x00000200u);  // minor_version (512)
  writer.WriteU32(kBrandIsom);
  writer.WriteU32(kBrandIso2);
  const uint32_t codec_brand = PrimaryCompatBrandForVideo(video_entry_type);
  if (codec_brand != 0u) {
    writer.WriteU32(codec_brand);
  }
  writer.WriteU32(kBrandMp41);
  writer.EndBox(start);
}

void WriteDirectTrakBox(IsoBoxWriter& w, uint32_t track_id, bool is_video,
                        const TrackSampleIndex& idx, uint64_t tkhd_movie_dur,
                        const std::vector<ElstSegment>& scaled_elst,
                        const std::vector<uint32_t>& samples_per_chunk,
                        size_t& out_co64_entries_pos) {
  const size_t trak_start = w.BeginBox(kBoxTrak);

  // tkhd (version 1, 104 bytes — 64-bit safe duration, preserves source matrix & dimensions).
  {
    const size_t tkhd_start = w.BeginFullBox(kBoxTkhd, 1u, 0x000003u);
    w.WriteU64(0u);  // creation_time
    w.WriteU64(0u);  // modification_time
    w.WriteU32(track_id);
    w.WriteU32(0u);  // reserved
    w.WriteU64(tkhd_movie_dur);
    w.WriteU64(0u);  // reserved (2 x u32)
    w.WriteU16(0u);  // layer
    w.WriteU16(is_video ? idx.tkhd_alternate_group
                        : (idx.tkhd_alternate_group != 0u ? idx.tkhd_alternate_group : 1u));
    w.WriteU16(is_video ? 0x0000u : (idx.tkhd_volume != 0u ? idx.tkhd_volume : 0x0100u));
    w.WriteU16(0u);  // reserved
    if (is_video && idx.has_tkhd_matrix) {
      w.WriteBytes(idx.tkhd_matrix, 36u);
    } else {
      w.WriteIdentityMatrix();
    }
    w.WriteU32(is_video ? idx.tkhd_width : 0u);
    w.WriteU32(is_video ? idx.tkhd_height : 0u);
    w.EndBox(tkhd_start);
  }

  // edts/elst (version 1 — preserves AAC/Opus pre-skip and B-frame edit offsets verbatim).
  if (!scaled_elst.empty()) {
    const size_t edts_start = w.BeginBox(kBoxEdts);
    const size_t elst_start = w.BeginFullBox(kBoxElst, 1u, 0u);
    w.WriteU32(static_cast<uint32_t>(scaled_elst.size()));
    for (const ElstSegment& seg : scaled_elst) {
      w.WriteU64(seg.segment_duration);
      w.WriteI64(seg.media_time);
      w.WriteI16(seg.media_rate_int);
      w.WriteI16(seg.media_rate_frac);
    }
    w.EndBox(elst_start);
    w.EndBox(edts_start);
  }

  // mdia
  const size_t mdia_start = w.BeginBox(kBoxMdia);

  // mdhd (version 1, 44 bytes — preserves exact source track timescale & ISO-639-2/T language).
  {
    const size_t mdhd_start = w.BeginFullBox(kBoxMdhd, 1u, 0u);
    w.WriteU64(0u);  // creation_time
    w.WriteU64(0u);  // modification_time
    w.WriteU32(idx.timescale);
    w.WriteU64(idx.total_duration_ticks);
    w.WriteU16(idx.mdhd_language != 0u ? idx.mdhd_language : kDefaultMdhdLanguageUnd);
    w.WriteU16(0u);  // pre_defined
    w.EndBox(mdhd_start);
  }

  // hdlr
  {
    const size_t hdlr_start = w.BeginFullBox(kBoxHdlr, 0u, 0u);
    w.WriteU32(0u);  // pre_defined
    w.WriteU32(is_video ? kHandlerVide : kHandlerSoun);
    w.WriteZeros(12u);  // reserved
    const char* name = is_video ? "VideoHandler" : "SoundHandler";
    w.WriteBytes(reinterpret_cast<const uint8_t*>(name), std::strlen(name) + 1u);
    w.EndBox(hdlr_start);
  }

  // minf
  const size_t minf_start = w.BeginBox(kBoxMinf);
  if (is_video) {
    const size_t vmhd_start = w.BeginFullBox(kBoxVmhd, 0u, 1u);
    w.WriteU16(0u);  // graphicsmode
    w.WriteZeros(6u);  // opcolor
    w.EndBox(vmhd_start);
  } else {
    const size_t smhd_start = w.BeginFullBox(kBoxSmhd, 0u, 0u);
    w.WriteU16(0u);  // balance
    w.WriteU16(0u);  // reserved
    w.EndBox(smhd_start);
  }

  // dinf -> dref -> url (flags = 1 self-contained)
  {
    const size_t dinf_start = w.BeginBox(kBoxDinf);
    const size_t dref_start = w.BeginFullBox(kBoxDref, 0u, 0u);
    w.WriteU32(1u);
    const size_t url_start = w.BeginFullBox(kBoxUrl, 0u, 1u);
    w.EndBox(url_start);
    w.EndBox(dref_start);
    w.EndBox(dinf_start);
  }

  // stbl
  const size_t stbl_start = w.BeginBox(kBoxStbl);

  // stsd (100% verbatim source box bytes: preserves av1C/avcC/hvcC/colr/pasp/esds/dOps/HDR).
  w.WriteBytes(idx.raw_stsd.data(), idx.raw_stsd.size());

  // stts (compact run-length decoding times).
  {
    std::vector<SttsEntry> runs;
    runs.reserve(std::min<size_t>(idx.samples.size(), 256u));
    for (const SampleEntry& s : idx.samples) {
      if (!runs.empty() && runs.back().sample_delta == s.duration_ticks) {
        ++runs.back().sample_count;
      } else {
        runs.push_back(SttsEntry{1u, s.duration_ticks});
      }
    }
    const size_t stts_start = w.BeginFullBox(kBoxStts, 0u, 0u);
    w.WriteU32(static_cast<uint32_t>(runs.size()));
    for (const SttsEntry& e : runs) {
      w.WriteU32(e.sample_count);
      w.WriteU32(e.sample_delta);
    }
    w.EndBox(stts_start);
  }

  // ctts (version 1 signed composition time offsets when non-zero CTS / B-frames exist).
  if (idx.has_non_zero_cto) {
    std::vector<CttsEntry> runs;
    runs.reserve(std::min<size_t>(idx.samples.size(), 1024u));
    for (const SampleEntry& s : idx.samples) {
      if (!runs.empty() && runs.back().sample_offset == s.cto_ticks) {
        ++runs.back().sample_count;
      } else {
        runs.push_back(CttsEntry{1u, s.cto_ticks});
      }
    }
    const size_t ctts_start = w.BeginFullBox(kBoxCtts, 1u, 0u);
    w.WriteU32(static_cast<uint32_t>(runs.size()));
    for (const CttsEntry& e : runs) {
      w.WriteU32(e.sample_count);
      w.WriteI32(e.sample_offset);
    }
    w.EndBox(ctts_start);
  }

  // stss (video sync samples / keyframes; omitted only if every sample is a sync sample).
  if (is_video && idx.has_non_sync_sample) {
    const size_t stss_start = w.BeginFullBox(kBoxStss, 0u, 0u);
    w.WriteU32(idx.sync_sample_count);
    for (size_t i = 0u; i < idx.samples.size(); ++i) {
      if ((idx.samples[i].flags & AMEDIACODEC_BUFFER_FLAG_KEY_FRAME) != 0u) {
        w.WriteU32(static_cast<uint32_t>(i + 1u));
      }
    }
    w.EndBox(stss_start);
  }

  // stsc (compact run-length sample-to-chunk map).
  {
    std::vector<StscEntry> runs;
    runs.reserve(std::min<size_t>(samples_per_chunk.size(), 128u));
    for (size_t ci = 0u; ci < samples_per_chunk.size(); ++ci) {
      const uint32_t spc = samples_per_chunk[ci];
      if (runs.empty() || runs.back().samples_per_chunk != spc) {
        runs.push_back(StscEntry{static_cast<uint32_t>(ci + 1u), spc});
      }
    }
    const size_t stsc_start = w.BeginFullBox(kBoxStsc, 0u, 0u);
    w.WriteU32(static_cast<uint32_t>(runs.size()));
    for (const StscEntry& e : runs) {
      w.WriteU32(e.first_chunk);
      w.WriteU32(e.samples_per_chunk);
      w.WriteU32(1u);  // sample_description_index
    }
    w.EndBox(stsc_start);
  }

  // stsz (compact constant-size form when all samples share identical byte length).
  {
    const uint32_t first_sz = idx.samples[0].size;
    bool all_equal = true;
    for (const SampleEntry& s : idx.samples) {
      if (s.size != first_sz) {
        all_equal = false;
        break;
      }
    }
    const size_t stsz_start = w.BeginFullBox(kBoxStsz, 0u, 0u);
    if (all_equal) {
      w.WriteU32(first_sz);
      w.WriteU32(static_cast<uint32_t>(idx.samples.size()));
    } else {
      w.WriteU32(0u);
      w.WriteU32(static_cast<uint32_t>(idx.samples.size()));
      for (const SampleEntry& s : idx.samples) {
        w.WriteU32(s.size);
      }
    }
    w.EndBox(stsz_start);
  }

  // co64 (always 64-bit chunk offsets — fixed size for exact two-pass patching & >4 GB safety).
  {
    const size_t co64_start = w.BeginFullBox(kBoxCo64, 0u, 0u);
    w.WriteU32(static_cast<uint32_t>(samples_per_chunk.size()));
    out_co64_entries_pos = w.size();
    w.WriteZeros(samples_per_chunk.size() * 8u);
    w.EndBox(co64_start);
  }

  w.EndBox(stbl_start);
  w.EndBox(minf_start);
  w.EndBox(mdia_start);
  w.EndBox(trak_start);
}

DirectMuxStatus StreamChunkContiguous(SequentialSampleReader& reader, const TrackSampleIndex& idx,
                                      const ChunkRef& chunk, BufferedFileWriter& writer,
                                      uint64_t& out_copied_bytes, int32_t& out_err) noexcept {
  out_copied_bytes = 0u;
  out_err = 0;
  const size_t end_sample = static_cast<size_t>(chunk.first_sample) + chunk.sample_count;
  size_t i = static_cast<size_t>(chunk.first_sample);

  while (i < end_sample) {
    const uint64_t run_offset = idx.samples[i].file_offset;
    uint64_t run_len = idx.samples[i].size;
    ++i;

    // Coalesce strictly adjacent samples in the source file (typically 1 read per 1.5s chunk!).
    while (i < end_sample) {
      const SampleEntry& next = idx.samples[i];
      if (next.file_offset != run_offset + run_len) {
        break;
      }
      if (run_len > kMaxCoalesceReadBytes || next.size > kMaxCoalesceReadBytes - run_len) {
        break;
      }
      run_len += next.size;
      ++i;
    }

    if (run_len > kMaxSampleBufferBytes) {
      out_err = -EINVAL;
      return DirectMuxStatus::kFatalIoError;
    }
    bool ok = false;
    const uint8_t* ptr = reader.ReadRange(run_offset, static_cast<size_t>(run_len), ok);
    if (!ok || ptr == nullptr) {
      out_err = -EIO;
      return DirectMuxStatus::kFatalIoError;
    }
    const int32_t wrc = writer.WriteAll(ptr, static_cast<size_t>(run_len));
    if (wrc != 0) {
      out_err = wrc;
      return DirectMuxStatus::kFatalIoError;
    }
    out_copied_bytes += run_len;
  }
  return DirectMuxStatus::kOk;
}

DirectMuxStatus MuxDirectFastStartMp4(SequentialSampleReader& video_reader,
                                      const TrackSampleIndex& video_idx,
                                      SequentialSampleReader& audio_reader,
                                      const TrackSampleIndex& audio_idx, int out_fd,
                                      size_t page_size, DirectMuxStats& out_stats) {
  out_stats = DirectMuxStats{};
  if (!ValidateTrackForDirectFastStart(video_idx, true) ||
      !ValidateTrackForDirectFastStart(audio_idx, false)) {
    return DirectMuxStatus::kFallback;
  }

  DirectChunkPlan plan{};
  if (!BuildDirectChunkPlan(video_idx, audio_idx, plan)) {
    return DirectMuxStatus::kFallback;
  }

  const uint32_t out_movie_ts =
      (video_idx.movie_timescale > 0u) ? video_idx.movie_timescale : 1000u;
  std::vector<ElstSegment> video_elst;
  std::vector<ElstSegment> audio_elst;
  const uint64_t v_tkhd_dur = ComputeTrackMovieDuration(video_idx, out_movie_ts, video_elst);
  const uint64_t a_tkhd_dur = ComputeTrackMovieDuration(audio_idx, out_movie_ts, audio_elst);
  const uint64_t movie_dur = std::max(v_tkhd_dur, a_tkhd_dur);

  // Build ftyp + complete moov in RAM (exact final size known because co64 is fixed 8 bytes/chunk).
  IsoBoxWriter ftyp_writer(64u);
  BuildFtypBox(video_idx.stsd_entry_type, ftyp_writer);
  if (ftyp_writer.overflow()) {
    return DirectMuxStatus::kFallback;
  }

  const size_t approx_moov_bytes =
      4096u + video_idx.raw_stsd.size() + audio_idx.raw_stsd.size() +
      (video_idx.samples.size() + audio_idx.samples.size()) * 6u;
  IsoBoxWriter moov_writer(approx_moov_bytes);
  size_t video_co64_pos = 0u;
  size_t audio_co64_pos = 0u;

  {
    const size_t moov_start = moov_writer.BeginBox(kBoxMoov);
    // mvhd (version 1, 120 bytes)
    {
      const size_t mvhd_start = moov_writer.BeginFullBox(kBoxMvhd, 1u, 0u);
      moov_writer.WriteU64(0u);  // creation_time
      moov_writer.WriteU64(0u);  // modification_time
      moov_writer.WriteU32(out_movie_ts);
      moov_writer.WriteU64(movie_dur);
      moov_writer.WriteU32(0x00010000u);  // rate 1.0
      moov_writer.WriteU16(0x0100u);      // volume 1.0
      moov_writer.WriteZeros(10u);        // reserved
      moov_writer.WriteIdentityMatrix();
      moov_writer.WriteZeros(24u);  // pre_defined
      moov_writer.WriteU32(3u);     // next_track_ID (video=1, audio=2)
      moov_writer.EndBox(mvhd_start);
    }

    WriteDirectTrakBox(moov_writer, 1u, true, video_idx, v_tkhd_dur, video_elst,
                       plan.video_samples_per_chunk, video_co64_pos);
    WriteDirectTrakBox(moov_writer, 2u, false, audio_idx, a_tkhd_dur, audio_elst,
                       plan.audio_samples_per_chunk, audio_co64_pos);
    moov_writer.EndBox(moov_start);
  }

  if (moov_writer.overflow()) {
    return DirectMuxStatus::kFallback;
  }

  // Exact mdat header: 32-bit size (< 4 GiB) or 64-bit largesize (>= 4 GiB).
  uint64_t mdat_box_size_32_check = 0u;
  if (!CheckedAdd(plan.total_mdat_payload_bytes, 8u, mdat_box_size_32_check)) {
    return DirectMuxStatus::kFallback;
  }
  const bool use_largesize_mdat = mdat_box_size_32_check > 0xFFFFFFFFull;
  const uint64_t mdat_header_size = use_largesize_mdat ? 16u : 8u;
  uint64_t mdat_total_box_size = 0u;
  uint64_t mdat_payload_file_offset = 0u;
  uint64_t final_file_size = 0u;
  if (!CheckedAdd(plan.total_mdat_payload_bytes, mdat_header_size, mdat_total_box_size) ||
      !CheckedAdd(static_cast<uint64_t>(ftyp_writer.size()),
                  static_cast<uint64_t>(moov_writer.size()), mdat_payload_file_offset) ||
      !CheckedAdd(mdat_payload_file_offset, mdat_header_size, mdat_payload_file_offset) ||
      !CheckedAdd(mdat_payload_file_offset, plan.total_mdat_payload_bytes, final_file_size)) {
    return DirectMuxStatus::kFallback;
  }

  // Patch final 64-bit co64 chunk offsets directly in RAM and bounds-verify every single offset.
  for (size_t i = 0u; i < plan.video_chunk_rel_offsets.size(); ++i) {
    uint64_t abs_off = 0u;
    if (!CheckedAdd(mdat_payload_file_offset, plan.video_chunk_rel_offsets[i], abs_off) ||
        abs_off < mdat_payload_file_offset || abs_off >= final_file_size) {
      return DirectMuxStatus::kFallback;
    }
    moov_writer.PatchU64(video_co64_pos + i * 8u, abs_off);
  }
  for (size_t i = 0u; i < plan.audio_chunk_rel_offsets.size(); ++i) {
    uint64_t abs_off = 0u;
    if (!CheckedAdd(mdat_payload_file_offset, plan.audio_chunk_rel_offsets[i], abs_off) ||
        abs_off < mdat_payload_file_offset || abs_off >= final_file_size) {
      return DirectMuxStatus::kFallback;
    }
    moov_writer.PatchU64(audio_co64_pos + i * 8u, abs_off);
  }
  if (moov_writer.overflow()) {
    return DirectMuxStatus::kFallback;
  }

  // Best-effort instant extent pre-allocation (prevents fragmentation; never aborts if unsupported).
  if (final_file_size <= static_cast<uint64_t>(std::numeric_limits<int64_t>::max())) {
    int falloc_rc = 0;
    do {
      falloc_rc = ::fallocate64(out_fd, 0, 0, static_cast<off64_t>(final_file_size));
    } while (falloc_rc != 0 && errno == EINTR);
    (void)falloc_rc;
  }

  // Assemble ftyp + fast-start moov + mdat header and stream via 8 MiB contiguous write buffer.
  BufferedFileWriter writer(out_fd, page_size);
  if (!writer.Init()) {
    out_stats.error_code = -ENOMEM;
    return DirectMuxStatus::kFatalIoError;
  }

  uint8_t mdat_hdr[16]{};
  if (use_largesize_mdat) {
    WriteU32BEAt(mdat_hdr, 1u);
    WriteU32BEAt(mdat_hdr + 4u, kBoxMdat);
    WriteU64BEAt(mdat_hdr + 8u, mdat_total_box_size);
  } else {
    WriteU32BEAt(mdat_hdr, static_cast<uint32_t>(mdat_total_box_size));
    WriteU32BEAt(mdat_hdr + 4u, kBoxMdat);
  }

  int32_t wrc = writer.WriteAll(ftyp_writer.data(), ftyp_writer.size());
  if (wrc == 0) {
    wrc = writer.WriteAll(moov_writer.data(), moov_writer.size());
  }
  if (wrc == 0) {
    wrc = writer.WriteAll(mdat_hdr, static_cast<size_t>(mdat_header_size));
  }
  if (wrc != 0) {
    out_stats.error_code = wrc;
    return DirectMuxStatus::kFatalIoError;
  }

  // Stream every ~1.5s interleaved chunk sequentially (zero per-sample syscalls or allocations).
  uint64_t written_mdat_payload = 0u;
  for (const ChunkRef& chunk : plan.chunks) {
    uint64_t copied = 0u;
    int32_t chunk_err = 0;
    const DirectMuxStatus st =
        (chunk.track_idx == 0u)
            ? StreamChunkContiguous(video_reader, video_idx, chunk, writer, copied, chunk_err)
            : StreamChunkContiguous(audio_reader, audio_idx, chunk, writer, copied, chunk_err);
    if (st != DirectMuxStatus::kOk || copied != chunk.byte_size) {
      out_stats.error_code = (chunk_err != 0) ? chunk_err : -EIO;
      return DirectMuxStatus::kFatalIoError;
    }
    written_mdat_payload += copied;
  }

  wrc = writer.Flush();
  if (wrc != 0) {
    out_stats.error_code = wrc;
    return DirectMuxStatus::kFatalIoError;
  }

  // Strict end-of-write verification: mdat payload and total file length must match atom header 100%.
  if (written_mdat_payload != plan.total_mdat_payload_bytes ||
      writer.total_written() != final_file_size) {
    __android_log_print(
        ANDROID_LOG_ERROR, kTag,
        "Direct fast-start verification mismatch (mdat=%llu/%llu, file=%llu/%llu)",
        static_cast<unsigned long long>(written_mdat_payload),
        static_cast<unsigned long long>(plan.total_mdat_payload_bytes),
        static_cast<unsigned long long>(writer.total_written()),
        static_cast<unsigned long long>(final_file_size));
    out_stats.error_code = -EIO;
    return DirectMuxStatus::kFatalIoError;
  }

  out_stats.video_samples = video_idx.samples.size();
  out_stats.audio_samples = audio_idx.samples.size();
  out_stats.chunks = plan.chunks.size();
  out_stats.moov_bytes = moov_writer.size();
  out_stats.mdat_bytes = written_mdat_payload;
  out_stats.used_mmap = video_reader.using_mmap() && audio_reader.using_mmap();
  return DirectMuxStatus::kOk;
}

// ============================================================================
// Chunked PTS-Interleaved AMediaExtractor Fallback (WebM / non-standard containers)
// ============================================================================

uint32_t MapExtractorFlagsToCodecFlags(uint32_t sample_flags) noexcept {
  uint32_t codec_flags = 0u;
  if ((sample_flags & AMEDIAEXTRACTOR_SAMPLE_FLAG_SYNC) != 0u) {
    codec_flags |= AMEDIACODEC_BUFFER_FLAG_KEY_FRAME;
  }
  if ((sample_flags & kExtractorSampleFlagPartialFrame) != 0u) {
    codec_flags |= AMEDIACODEC_BUFFER_FLAG_PARTIAL_FRAME;
  }
  return codec_flags;
}

struct ExtractorCursor {
  AMediaExtractor* extractor = nullptr;
  int32_t source_track_idx = -1;
  size_t dest_track_idx = 0u;
  bool has_sample = false;
  bool is_eos = false;
  int64_t next_pts_us = 0;
  int64_t raw_pts_us = 0;
  uint32_t raw_flags = 0u;
  bool has_first_pts = false;
  int64_t pts_offset_us = 0;
  int64_t last_pts_us = 0;
  uint64_t samples_written = 0u;
  bool clamp_monotonic = false;

  void SeekStart() noexcept {
    AMediaExtractor_seekTo(extractor, 0, AMEDIAEXTRACTOR_SEEK_CLOSEST_SYNC);
    has_sample = false;
    is_eos = false;
    Prime();
  }

  void Prime() noexcept {
    while (true) {
      const int track = AMediaExtractor_getSampleTrackIndex(extractor);
      if (track < 0) {
        has_sample = false;
        return;
      }
      const uint32_t flags = AMediaExtractor_getSampleFlags(extractor);
      const bool eos = (flags & AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM) != 0u;
      if (track == source_track_idx) {
        const int64_t raw_pts = AMediaExtractor_getSampleTime(extractor);
        if (!has_first_pts) {
          has_first_pts = true;
          pts_offset_us = (raw_pts < 0) ? -raw_pts : 0;
          last_pts_us = 0;
        }
        int64_t safe_pts = raw_pts + pts_offset_us;
        if (safe_pts < 0) {
          safe_pts = 0;
        }
        if (clamp_monotonic && safe_pts < last_pts_us) {
          safe_pts = last_pts_us;
        }
        raw_pts_us = raw_pts;
        next_pts_us = safe_pts;
        raw_flags = flags;
        is_eos = eos;
        has_sample = true;
        return;
      }
      if (eos || !AMediaExtractor_advance(extractor)) {
        has_sample = false;
        return;
      }
    }
  }

  int32_t WriteAndAdvance(AMediaMuxer* muxer, PageAlignedBuffer& buffer) noexcept {
    const ssize_t sample_size =
        AMediaExtractor_readSampleData(extractor, buffer.data(), buffer.capacity());
    if (sample_size < 0) {
      has_sample = false;
      return 0;
    }

    if (sample_size > 0) {
      last_pts_us = next_pts_us;
      AMediaCodecBufferInfo info{};
      info.offset = 0;
      info.size = static_cast<int32_t>(sample_size);
      info.presentationTimeUs = next_pts_us;
      info.flags = MapExtractorFlagsToCodecFlags(raw_flags);
      if (is_eos) {
        info.flags |= AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM;
      }
      const media_status_t st =
          AMediaMuxer_writeSampleData(muxer, dest_track_idx, buffer.data(), &info);
      if (st != AMEDIA_OK) {
        __android_log_print(
            ANDROID_LOG_ERROR, kTag,
            "AMediaMuxer_writeSampleData fallback failed (status=%d, track=%zu, pts=%lld, size=%zd)",
            static_cast<int>(st), dest_track_idx, static_cast<long long>(next_pts_us), sample_size);
        return kErrWriteSample;
      }
      ++samples_written;
    }

    if (is_eos || !AMediaExtractor_advance(extractor)) {
      has_sample = false;
      return 0;
    }
    Prime();
    return 0;
  }
};

int32_t MuxChunkedExtractorFallback(AMediaExtractor* video_extractor, int32_t v_src_idx,
                                    size_t v_dst_idx, AMediaExtractor* audio_extractor,
                                    int32_t a_src_idx, size_t a_dst_idx, AMediaMuxer* muxer,
                                    PageAlignedBuffer& buffer, uint64_t& out_video_samples,
                                    uint64_t& out_audio_samples, uint64_t& out_runs) noexcept {
  ExtractorCursor v{};
  v.extractor = video_extractor;
  v.source_track_idx = v_src_idx;
  v.dest_track_idx = v_dst_idx;
  v.clamp_monotonic = false;
  v.SeekStart();

  ExtractorCursor a{};
  a.extractor = audio_extractor;
  a.source_track_idx = a_src_idx;
  a.dest_track_idx = a_dst_idx;
  a.clamp_monotonic = true;
  a.SeekStart();

  uint64_t runs = 0u;
  while (v.has_sample || a.has_sample) {
    int64_t anchor_pts = 0;
    if (v.has_sample && a.has_sample) {
      anchor_pts = std::min(v.next_pts_us, a.next_pts_us);
    } else if (v.has_sample) {
      anchor_pts = v.next_pts_us;
    } else {
      anchor_pts = a.next_pts_us;
    }
    const int64_t bucket_end_us = AddPtsClamped(anchor_pts, kInterleaveChunkUs);

    const uint64_t v_before = v.samples_written;
    while (v.has_sample) {
      if (v.next_pts_us >= bucket_end_us && (v.samples_written > v_before || a.has_sample)) {
        break;
      }
      const int32_t rc = v.WriteAndAdvance(muxer, buffer);
      if (rc != 0) {
        return rc;
      }
    }
    if (v.samples_written > v_before) {
      ++runs;
    }

    const uint64_t a_before = a.samples_written;
    while (a.has_sample) {
      if (a.next_pts_us >= bucket_end_us && (a.samples_written > a_before || v.has_sample)) {
        break;
      }
      const int32_t rc = a.WriteAndAdvance(muxer, buffer);
      if (rc != 0) {
        return rc;
      }
    }
    if (a.samples_written > a_before) {
      ++runs;
    }

    if (v.samples_written == v_before && a.samples_written == a_before) {
      if (v.has_sample) {
        const int32_t rc = v.WriteAndAdvance(muxer, buffer);
        if (rc != 0) {
          return rc;
        }
        ++runs;
      } else if (a.has_sample) {
        const int32_t rc = a.WriteAndAdvance(muxer, buffer);
        if (rc != 0) {
          return rc;
        }
        ++runs;
      }
    }
  }

  out_video_samples = v.samples_written;
  out_audio_samples = a.samples_written;
  out_runs = runs;
  return (out_video_samples > 0u && out_audio_samples > 0u) ? 0 : kErrNoSamples;
}

// ============================================================================
// Pure C++20 Direct Zero-Copy EBML / Matroska / WebM Remuxer (webm-direct-faststart)
// ============================================================================

constexpr uint32_t kEbmlIdHeader = 0x1A45DFA3u;
constexpr uint32_t kEbmlIdVersion = 0x4286u;
constexpr uint32_t kEbmlIdReadVersion = 0x42F7u;
constexpr uint32_t kEbmlIdMaxIdLength = 0x42F2u;
constexpr uint32_t kEbmlIdMaxSizeLength = 0x42F3u;
constexpr uint32_t kEbmlIdDocType = 0x4282u;
constexpr uint32_t kEbmlIdDocTypeVersion = 0x4287u;
constexpr uint32_t kEbmlIdDocTypeReadVersion = 0x4285u;

constexpr uint32_t kEbmlIdVoid = 0xECu;
constexpr uint32_t kEbmlIdCrc32 = 0xBFu;

constexpr uint32_t kEbmlIdSegment = 0x18538067u;
constexpr uint32_t kEbmlIdSeekHead = 0x114D9B74u;
constexpr uint32_t kEbmlIdSeek = 0x4DBBu;
constexpr uint32_t kEbmlIdSeekId = 0x53ABu;
constexpr uint32_t kEbmlIdSeekPosition = 0x53ACu;

constexpr uint32_t kEbmlIdInfo = 0x1549A966u;
constexpr uint32_t kEbmlIdTimestampScale = 0x2AD7B1u;
constexpr uint32_t kEbmlIdMuxingApp = 0x4D80u;
constexpr uint32_t kEbmlIdWritingApp = 0x5741u;
constexpr uint32_t kEbmlIdDuration = 0x4489u;

constexpr uint32_t kEbmlIdTracks = 0x1654AE6Bu;
constexpr uint32_t kEbmlIdTrackEntry = 0xAEu;
constexpr uint32_t kEbmlIdTrackNumber = 0xD7u;
constexpr uint32_t kEbmlIdTrackUid = 0x73C5u;
constexpr uint32_t kEbmlIdTrackType = 0x83u;
constexpr uint32_t kEbmlIdFlagEnabled = 0xB9u;
constexpr uint32_t kEbmlIdFlagDefault = 0x88u;
constexpr uint32_t kEbmlIdFlagLacing = 0x9Cu;
constexpr uint32_t kEbmlIdDefaultDuration = 0x23E383u;
constexpr uint32_t kEbmlIdLanguage = 0x22B59Cu;
constexpr uint32_t kEbmlIdCodecId = 0x86u;
constexpr uint32_t kEbmlIdCodecPrivate = 0x63A2u;
constexpr uint32_t kEbmlIdCodecDelay = 0x56AAu;
constexpr uint32_t kEbmlIdSeekPreRoll = 0x56BBu;
constexpr uint32_t kEbmlIdVideo = 0xE0u;
constexpr uint32_t kEbmlIdAudio = 0xE1u;
constexpr uint32_t kEbmlIdContentEncodings = 0x6D80u;

constexpr uint32_t kEbmlIdCluster = 0x1F43B675u;
constexpr uint32_t kEbmlIdTimestamp = 0xE7u;
constexpr uint32_t kEbmlIdSimpleBlock = 0xA3u;
constexpr uint32_t kEbmlIdBlockGroup = 0xA0u;
constexpr uint32_t kEbmlIdBlock = 0xA1u;
constexpr uint32_t kEbmlIdBlockDuration = 0x9Bu;
constexpr uint32_t kEbmlIdReferenceBlock = 0xFBu;
constexpr uint32_t kEbmlIdBlockAdditions = 0x75A1u;
constexpr uint32_t kEbmlIdDiscardPadding = 0x75A2u;
constexpr uint32_t kEbmlIdSlices = 0x8Eu;
constexpr uint32_t kEbmlIdPosition = 0xA7u;
constexpr uint32_t kEbmlIdPrevSize = 0xABu;

constexpr uint32_t kEbmlIdCues = 0x1C53BB6Bu;
constexpr uint32_t kEbmlIdCuePoint = 0xBBu;
constexpr uint32_t kEbmlIdCueTime = 0xB3u;
constexpr uint32_t kEbmlIdCueTrackPositions = 0xB7u;
constexpr uint32_t kEbmlIdCueTrack = 0xF7u;
constexpr uint32_t kEbmlIdCueClusterPosition = 0xF1u;

constexpr uint32_t kEbmlIdAttachments = 0x1941A469u;
constexpr uint32_t kEbmlIdChapters = 0x1043A770u;
constexpr uint32_t kEbmlIdTags = 0x1254C367u;

constexpr uint64_t kWebmOutTimestampScaleNs = 1'000'000ull;  // 1 ms
constexpr int64_t kWebmMaxClusterDurationMs = 5'000;
constexpr int64_t kWebmKeyframeSplitMinMs = 1'000;
constexpr size_t kWebmSoftClusterBytes = 3u * 1024u * 1024u;
constexpr size_t kWebmHardClusterBytes = 4u * 1024u * 1024u;
constexpr size_t kEbmlMaxTrackPayloadBytes = 16u * 1024u * 1024u;
constexpr size_t kEbmlMaxBlockGroupBytes = 64u * 1024u * 1024u;
constexpr uint64_t kEbmlMaxKnownSize56 = 0x00FFFFFFFFFFFFFFull;
constexpr size_t kEbmlMaxHeaderBytes = 12u;  // max 4-byte ID + 8-byte VINT size

struct WebmMuxStats {
  uint64_t video_samples = 0u;
  uint64_t audio_samples = 0u;
  uint64_t clusters = 0u;
  uint64_t cues = 0u;
  bool used_mmap = false;
  int32_t error_code = 0;
};

int32_t PwriteExactFd(int fd, uint64_t offset, const uint8_t* src, size_t len) noexcept {
  size_t done = 0u;
  while (done < len) {
    const ssize_t n =
        ::pwrite64(fd, src + done, len - done, static_cast<off64_t>(offset + done));
    if (n > 0) {
      done += static_cast<size_t>(n);
    } else if (n < 0 && errno == EINTR) {
      continue;
    } else {
      return (errno != 0) ? -errno : -EIO;
    }
  }
  return 0;
}

inline bool DecodeEbmlVint(const uint8_t* data, size_t avail, size_t max_width, bool strip_marker,
                           uint64_t& out_val, size_t& out_len, bool& out_unknown) noexcept {
  out_val = 0u;
  out_len = 0u;
  out_unknown = false;
  if (data == nullptr || avail == 0u || max_width == 0u) {
    return false;
  }
  const uint8_t first = data[0];
  if (first == 0u) {
    return false;
  }
  size_t width = 1u;
  uint8_t mask = 0x80u;
  while ((first & mask) == 0u) {
    ++width;
    mask >>= 1u;
    if (width > max_width || width > 8u) {
      return false;
    }
  }
  if (width > avail) {
    return false;
  }
  uint64_t val = strip_marker ? static_cast<uint64_t>(first & static_cast<uint8_t>(mask - 1u))
                              : static_cast<uint64_t>(first);
  for (size_t i = 1u; i < width; ++i) {
    val = (val << 8u) | static_cast<uint64_t>(data[i]);
  }
  if (strip_marker) {
    const uint64_t all_ones = (width == 8u) ? kEbmlMaxKnownSize56
                                            : ((uint64_t{1} << (7u * width)) - 1u);
    out_unknown = (val == all_ones);
  }
  out_val = val;
  out_len = width;
  return true;
}

inline bool ReadEbmlElementHeader(SequentialSampleReader& reader, uint64_t offset, uint64_t limit,
                                  uint32_t& out_id, uint64_t& out_size, uint64_t& out_hdr_len,
                                  bool& out_unknown_size) noexcept {
  if (offset >= limit || limit > reader.file_size()) {
    return false;
  }
  const size_t avail = static_cast<size_t>(std::min<uint64_t>(kEbmlMaxHeaderBytes, limit - offset));
  uint8_t hdr_bytes[kEbmlMaxHeaderBytes]{};
  bool ok = false;
  const uint8_t* ptr = reader.ReadRange(offset, avail, ok);
  if (!ok || ptr == nullptr) {
    return false;
  }
  std::memcpy(hdr_bytes, ptr, avail);

  uint64_t id_val = 0u;
  size_t id_len = 0u;
  bool dummy_unknown = false;
  if (!DecodeEbmlVint(hdr_bytes, avail, 4u, false, id_val, id_len, dummy_unknown)) {
    return false;
  }
  uint64_t size_val = 0u;
  size_t size_len = 0u;
  bool size_unknown = false;
  if (!DecodeEbmlVint(hdr_bytes + id_len, avail - id_len, 8u, true, size_val, size_len,
                      size_unknown)) {
    return false;
  }
  out_id = static_cast<uint32_t>(id_val);
  out_size = size_val;
  out_hdr_len = static_cast<uint64_t>(id_len + size_len);
  out_unknown_size = size_unknown;
  return true;
}

inline bool DecodeEbmlHeaderFromMem(const uint8_t* data, size_t avail, uint32_t& out_id,
                                    uint64_t& out_size, size_t& out_hdr_len,
                                    bool& out_unknown_size) noexcept {
  uint64_t id_val = 0u;
  size_t id_len = 0u;
  bool dummy_unknown = false;
  if (!DecodeEbmlVint(data, avail, 4u, false, id_val, id_len, dummy_unknown)) {
    return false;
  }
  uint64_t size_val = 0u;
  size_t size_len = 0u;
  bool size_unknown = false;
  if (!DecodeEbmlVint(data + id_len, avail - id_len, 8u, true, size_val, size_len,
                      size_unknown)) {
    return false;
  }
  out_id = static_cast<uint32_t>(id_val);
  out_size = size_val;
  out_hdr_len = id_len + size_len;
  out_unknown_size = size_unknown;
  return true;
}

inline bool IsEbmlLevel1Id(uint32_t id) noexcept {
  switch (id) {
    case kEbmlIdSegment:
    case kEbmlIdSeekHead:
    case kEbmlIdInfo:
    case kEbmlIdTracks:
    case kEbmlIdCluster:
    case kEbmlIdCues:
    case kEbmlIdAttachments:
    case kEbmlIdChapters:
    case kEbmlIdTags:
      return true;
    default:
      return false;
  }
}

inline uint64_t ReadEbmlUIntPayload(const uint8_t* data, size_t len) noexcept {
  uint64_t val = 0u;
  const size_t n = std::min<size_t>(len, 8u);
  for (size_t i = 0u; i < n; ++i) {
    val = (val << 8u) | static_cast<uint64_t>(data[i]);
  }
  return val;
}

inline void AppendEbmlId(std::vector<uint8_t>& out, uint32_t id) {
  if (id > 0xFFFFFFu) {
    out.push_back(static_cast<uint8_t>((id >> 24u) & 0xFFu));
  }
  if (id > 0xFFFFu) {
    out.push_back(static_cast<uint8_t>((id >> 16u) & 0xFFu));
  }
  if (id > 0xFFu) {
    out.push_back(static_cast<uint8_t>((id >> 8u) & 0xFFu));
  }
  out.push_back(static_cast<uint8_t>(id & 0xFFu));
}

inline size_t EncodeEbmlSizeMinimal(uint64_t val, uint8_t out[8]) noexcept {
  size_t width = 1u;
  while (width < 8u) {
    const uint64_t max_val = (uint64_t{1} << (7u * width)) - 1u;
    if (val < max_val) {
      break;
    }
    ++width;
  }
  const uint8_t marker = static_cast<uint8_t>(1u << (8u - width));
  for (size_t i = width; i > 0u; --i) {
    out[i - 1u] = static_cast<uint8_t>(val & 0xFFu);
    val >>= 8u;
  }
  out[0] = static_cast<uint8_t>(out[0] | marker);
  return width;
}

inline void EncodeEbmlSize8(uint64_t val, uint8_t out[8]) noexcept {
  out[0] = 0x01u;
  for (size_t i = 7u; i >= 1u; --i) {
    out[i] = static_cast<uint8_t>(val & 0xFFu);
    val >>= 8u;
  }
}

inline void AppendEbmlSize(std::vector<uint8_t>& out, uint64_t val) {
  uint8_t enc[8]{};
  const size_t n = EncodeEbmlSizeMinimal(val, enc);
  out.insert(out.end(), enc, enc + n);
}

inline void AppendEbmlUInt(std::vector<uint8_t>& out, uint32_t id, uint64_t val) {
  AppendEbmlId(out, id);
  uint8_t buf[8]{};
  size_t n = 1u;
  uint64_t tmp = val;
  while (tmp > 0xFFu) {
    tmp >>= 8u;
    ++n;
  }
  for (size_t i = n; i > 0u; --i) {
    buf[i - 1u] = static_cast<uint8_t>(val & 0xFFu);
    val >>= 8u;
  }
  AppendEbmlSize(out, n);
  out.insert(out.end(), buf, buf + n);
}

inline void AppendEbmlUIntFixed8(std::vector<uint8_t>& out, uint32_t id, uint64_t val,
                                 size_t* out_val_offset = nullptr) {
  AppendEbmlId(out, id);
  AppendEbmlSize(out, 8u);
  if (out_val_offset != nullptr) {
    *out_val_offset = out.size();
  }
  uint8_t buf[8]{};
  WriteU64BEAt(buf, val);
  out.insert(out.end(), buf, buf + 8u);
}

inline void AppendEbmlFloat64(std::vector<uint8_t>& out, uint32_t id, double val,
                              size_t* out_val_offset = nullptr) {
  AppendEbmlId(out, id);
  AppendEbmlSize(out, 8u);
  if (out_val_offset != nullptr) {
    *out_val_offset = out.size();
  }
  uint64_t bits = 0u;
  std::memcpy(&bits, &val, sizeof(bits));
  uint8_t buf[8]{};
  WriteU64BEAt(buf, bits);
  out.insert(out.end(), buf, buf + 8u);
}

inline void AppendEbmlBytes(std::vector<uint8_t>& out, uint32_t id, const uint8_t* data,
                            size_t len) {
  AppendEbmlId(out, id);
  AppendEbmlSize(out, len);
  if (len > 0u) {
    out.insert(out.end(), data, data + len);
  }
}

inline void AppendEbmlString(std::vector<uint8_t>& out, uint32_t id, const char* str) {
  const size_t len = (str != nullptr) ? std::strlen(str) : 0u;
  AppendEbmlBytes(out, id, reinterpret_cast<const uint8_t*>(str), len);
}

inline bool IsSupportedWebmVideoCodec(const std::string& codec_id) noexcept {
  return codec_id == "V_VP9" || codec_id == "V_VP8" || codec_id == "V_AV1";
}

inline bool IsSupportedWebmAudioCodec(const std::string& codec_id) noexcept {
  return codec_id == "A_OPUS" || codec_id == "A_VORBIS";
}

inline int64_t ScaleWebmTicksToMs(int64_t raw_ticks, uint64_t timestamp_scale_ns) noexcept {
  if (timestamp_scale_ns == kWebmOutTimestampScaleNs) {
    return raw_ticks;
  }
  if (raw_ticks == 0 || timestamp_scale_ns == 0u) {
    return 0;
  }
  const bool neg = raw_ticks < 0;
  const uint64_t abs_ticks =
      neg ? (static_cast<uint64_t>(-(raw_ticks + 1)) + 1u) : static_cast<uint64_t>(raw_ticks);
  const uint64_t q = abs_ticks / kWebmOutTimestampScaleNs;
  const uint64_t r = abs_ticks % kWebmOutTimestampScaleNs;
  uint64_t ms = 0u;
  if (timestamp_scale_ns > std::numeric_limits<uint64_t>::max() / std::max<uint64_t>(q, 1u)) {
    ms = static_cast<uint64_t>(std::numeric_limits<int64_t>::max());
  } else {
    const uint64_t whole = q * timestamp_scale_ns;
    const uint64_t frac = static_cast<uint64_t>(
        (static_cast<long double>(r) * static_cast<long double>(timestamp_scale_ns) +
         static_cast<long double>(kWebmOutTimestampScaleNs / 2u)) /
        static_cast<long double>(kWebmOutTimestampScaleNs));
    uint64_t sum = 0u;
    ms = CheckedAdd(whole, frac, sum)
             ? std::min<uint64_t>(sum, static_cast<uint64_t>(std::numeric_limits<int64_t>::max()))
             : static_cast<uint64_t>(std::numeric_limits<int64_t>::max());
  }
  return neg ? -static_cast<int64_t>(ms) : static_cast<int64_t>(ms);
}

struct WebmTrackMeta {
  bool valid = false;
  uint64_t src_track_number = 0u;
  uint64_t track_type = 0u;  // 1 = video, 2 = audio
  bool has_flag_enabled = false;
  uint64_t flag_enabled = 1u;
  bool has_flag_default = false;
  uint64_t flag_default = 1u;
  bool has_default_duration = false;
  uint64_t default_duration_ns = 0u;
  bool has_codec_delay = false;
  uint64_t codec_delay_ns = 0u;
  bool has_seek_pre_roll = false;
  uint64_t seek_pre_roll_ns = 0u;
  std::string language;
  std::string codec_id;
  std::vector<uint8_t> codec_private;
  std::vector<uint8_t> raw_media_sub_payload;  // Video (0xE0) or Audio (0xE1) verbatim payload
};

struct WebmInputHeader {
  uint64_t segment_payload_start = 0u;
  uint64_t segment_end = 0u;
  bool segment_unknown_size = false;
  uint64_t first_cluster_offset = 0u;
  uint64_t timestamp_scale_ns = kWebmOutTimestampScaleNs;
  double duration_ticks = 0.0;
  WebmTrackMeta track{};
};

bool ParseWebmTrackEntry(const uint8_t* data, size_t len, uint64_t desired_track_type,
                         WebmTrackMeta& out, bool& out_rejected_encoding) noexcept {
  out_rejected_encoding = false;
  WebmTrackMeta candidate{};
  size_t pos = 0u;
  while (pos < len) {
    uint32_t id = 0u;
    uint64_t sz = 0u;
    size_t hdr_len = 0u;
    bool unknown = false;
    if (!DecodeEbmlHeaderFromMem(data + pos, len - pos, id, sz, hdr_len, unknown) || unknown) {
      return false;
    }
    if (sz > len - pos - hdr_len) {
      return false;
    }
    const uint8_t* payload = data + pos + hdr_len;
    const size_t psz = static_cast<size_t>(sz);
    switch (id) {
      case kEbmlIdTrackNumber:
        candidate.src_track_number = ReadEbmlUIntPayload(payload, psz);
        break;
      case kEbmlIdTrackType:
        candidate.track_type = ReadEbmlUIntPayload(payload, psz);
        break;
      case kEbmlIdFlagEnabled:
        candidate.has_flag_enabled = true;
        candidate.flag_enabled = ReadEbmlUIntPayload(payload, psz);
        break;
      case kEbmlIdFlagDefault:
        candidate.has_flag_default = true;
        candidate.flag_default = ReadEbmlUIntPayload(payload, psz);
        break;
      case kEbmlIdDefaultDuration:
        candidate.has_default_duration = true;
        candidate.default_duration_ns = ReadEbmlUIntPayload(payload, psz);
        break;
      case kEbmlIdCodecDelay:
        candidate.has_codec_delay = true;
        candidate.codec_delay_ns = ReadEbmlUIntPayload(payload, psz);
        break;
      case kEbmlIdSeekPreRoll:
        candidate.has_seek_pre_roll = true;
        candidate.seek_pre_roll_ns = ReadEbmlUIntPayload(payload, psz);
        break;
      case kEbmlIdLanguage:
        if (psz <= 64u) {
          candidate.language.assign(reinterpret_cast<const char*>(payload), psz);
        }
        break;
      case kEbmlIdCodecId:
        if (psz > 0u && psz <= 128u) {
          candidate.codec_id.assign(reinterpret_cast<const char*>(payload), psz);
        }
        break;
      case kEbmlIdCodecPrivate:
        if (psz > kEbmlMaxTrackPayloadBytes) {
          return false;
        }
        candidate.codec_private.assign(payload, payload + psz);
        break;
      case kEbmlIdVideo:
        if (desired_track_type == 1u) {
          if (psz > kEbmlMaxTrackPayloadBytes) {
            return false;
          }
          candidate.raw_media_sub_payload.assign(payload, payload + psz);
        }
        break;
      case kEbmlIdAudio:
        if (desired_track_type == 2u) {
          if (psz > kEbmlMaxTrackPayloadBytes) {
            return false;
          }
          candidate.raw_media_sub_payload.assign(payload, payload + psz);
        }
        break;
      case kEbmlIdContentEncodings:
        // Encrypted or compressed Matroska tracks must fall back to AMediaExtractor.
        out_rejected_encoding = true;
        return false;
      default:
        break;
    }
    pos += hdr_len + psz;
  }

  if (candidate.track_type != desired_track_type || candidate.src_track_number == 0u ||
      candidate.codec_id.empty()) {
    return false;
  }
  candidate.valid = true;
  out = std::move(candidate);
  return true;
}

bool ParseWebmInputHeader(SequentialSampleReader& reader, uint64_t desired_track_type,
                          WebmInputHeader& out) noexcept {
  const uint64_t file_size = reader.file_size();
  if (file_size < 16u) {
    return false;
  }

  // 1. Validate EBML header element and DocType.
  uint32_t ebml_id = 0u;
  uint64_t ebml_size = 0u;
  uint64_t ebml_hdr_len = 0u;
  bool ebml_unknown = false;
  if (!ReadEbmlElementHeader(reader, 0u, file_size, ebml_id, ebml_size, ebml_hdr_len,
                             ebml_unknown) ||
      ebml_id != kEbmlIdHeader || ebml_unknown || ebml_size > kEbmlMaxTrackPayloadBytes) {
    return false;
  }
  uint64_t ebml_end = 0u;
  if (!CheckedAdd(ebml_hdr_len, ebml_size, ebml_end) || ebml_end > file_size) {
    return false;
  }
  {
    bool ok = false;
    const uint8_t* ptr = reader.ReadRange(ebml_hdr_len, static_cast<size_t>(ebml_size), ok);
    if (!ok || ptr == nullptr) {
      return false;
    }
    std::string doc_type;
    size_t pos = 0u;
    const size_t sz_total = static_cast<size_t>(ebml_size);
    while (pos < sz_total) {
      uint32_t cid = 0u;
      uint64_t csz = 0u;
      size_t chdr = 0u;
      bool cunk = false;
      if (!DecodeEbmlHeaderFromMem(ptr + pos, sz_total - pos, cid, csz, chdr, cunk) || cunk ||
          csz > sz_total - pos - chdr) {
        return false;
      }
      if (cid == kEbmlIdDocType && csz <= 32u) {
        doc_type.assign(reinterpret_cast<const char*>(ptr + pos + chdr), static_cast<size_t>(csz));
      }
      pos += chdr + static_cast<size_t>(csz);
    }
    if (doc_type != "webm" && doc_type != "matroska") {
      return false;
    }
  }

  // 2. Locate Segment element.
  uint64_t seg_pos = ebml_end;
  bool found_segment = false;
  while (seg_pos < file_size) {
    uint32_t id = 0u;
    uint64_t sz = 0u;
    uint64_t hdr = 0u;
    bool unk = false;
    if (!ReadEbmlElementHeader(reader, seg_pos, file_size, id, sz, hdr, unk)) {
      return false;
    }
    if (id == kEbmlIdSegment) {
      out.segment_payload_start = seg_pos + hdr;
      out.segment_unknown_size = unk;
      if (unk) {
        out.segment_end = file_size;
      } else {
        uint64_t end = 0u;
        if (!CheckedAdd(out.segment_payload_start, sz, end)) {
          return false;
        }
        out.segment_end = std::min<uint64_t>(end, file_size);
      }
      found_segment = true;
      break;
    }
    if (id == kEbmlIdVoid || id == kEbmlIdCrc32) {
      uint64_t next = 0u;
      if (unk || !CheckedAdd(seg_pos + hdr, sz, next) || next > file_size) {
        return false;
      }
      seg_pos = next;
      continue;
    }
    return false;
  }
  if (!found_segment) {
    return false;
  }

  // 3. Parse Info, Tracks, and record the first Cluster offset.
  bool got_info = false;
  bool got_tracks = false;
  uint64_t cursor = out.segment_payload_start;
  while (cursor < out.segment_end) {
    uint32_t id = 0u;
    uint64_t sz = 0u;
    uint64_t hdr = 0u;
    bool unk = false;
    if (!ReadEbmlElementHeader(reader, cursor, out.segment_end, id, sz, hdr, unk)) {
      break;
    }
    const uint64_t payload_off = cursor + hdr;
    if (id == kEbmlIdCluster) {
      if (out.first_cluster_offset == 0u) {
        out.first_cluster_offset = cursor;
      }
      if (got_info && got_tracks) {
        break;
      }
      // If Info/Tracks have not yet appeared before a Cluster, skip known-size clusters only.
      if (unk) {
        return false;
      }
    } else if (id == kEbmlIdInfo) {
      if (unk || sz > kEbmlMaxTrackPayloadBytes || sz > out.segment_end - payload_off) {
        return false;
      }
      bool ok = false;
      const uint8_t* ptr = reader.ReadRange(payload_off, static_cast<size_t>(sz), ok);
      if (!ok || ptr == nullptr) {
        return false;
      }
      size_t p = 0u;
      const size_t total = static_cast<size_t>(sz);
      while (p < total) {
        uint32_t cid = 0u;
        uint64_t csz = 0u;
        size_t chdr = 0u;
        bool cunk = false;
        if (!DecodeEbmlHeaderFromMem(ptr + p, total - p, cid, csz, chdr, cunk) || cunk ||
            csz > total - p - chdr) {
          return false;
        }
        const uint8_t* cp = ptr + p + chdr;
        if (cid == kEbmlIdTimestampScale && csz >= 1u && csz <= 8u) {
          const uint64_t ts = ReadEbmlUIntPayload(cp, static_cast<size_t>(csz));
          if (ts > 0u) {
            out.timestamp_scale_ns = ts;
          }
        } else if (cid == kEbmlIdDuration) {
          if (csz == 4u) {
            const uint32_t bits = ReadU32BE(cp);
            float f = 0.0f;
            std::memcpy(&f, &bits, sizeof(f));
            out.duration_ticks = static_cast<double>(f);
          } else if (csz == 8u) {
            const uint64_t bits = ReadU64BE(cp);
            double d = 0.0;
            std::memcpy(&d, &bits, sizeof(d));
            out.duration_ticks = d;
          }
        }
        p += chdr + static_cast<size_t>(csz);
      }
      got_info = true;
    } else if (id == kEbmlIdTracks) {
      if (unk || sz > kEbmlMaxTrackPayloadBytes || sz > out.segment_end - payload_off) {
        return false;
      }
      bool ok = false;
      const uint8_t* ptr = reader.ReadRange(payload_off, static_cast<size_t>(sz), ok);
      if (!ok || ptr == nullptr) {
        return false;
      }
      size_t p = 0u;
      const size_t total = static_cast<size_t>(sz);
      while (p < total) {
        uint32_t cid = 0u;
        uint64_t csz = 0u;
        size_t chdr = 0u;
        bool cunk = false;
        if (!DecodeEbmlHeaderFromMem(ptr + p, total - p, cid, csz, chdr, cunk) || cunk ||
            csz > total - p - chdr) {
          return false;
        }
        if (cid == kEbmlIdTrackEntry && !out.track.valid) {
          bool rejected_enc = false;
          if (!ParseWebmTrackEntry(ptr + p + chdr, static_cast<size_t>(csz), desired_track_type,
                                   out.track, rejected_enc)) {
            if (rejected_enc) {
              return false;
            }
          }
        }
        p += chdr + static_cast<size_t>(csz);
      }
      got_tracks = out.track.valid;
    }

    if (unk) {
      return false;
    }
    uint64_t next = 0u;
    if (!CheckedAdd(payload_off, sz, next) || next > out.segment_end) {
      return false;
    }
    cursor = next;
  }

  if (!got_info || !got_tracks || out.first_cluster_offset == 0u) {
    return false;
  }
  if (desired_track_type == 1u) {
    return IsSupportedWebmVideoCodec(out.track.codec_id);
  }
  if (desired_track_type == 2u) {
    return IsSupportedWebmAudioCodec(out.track.codec_id);
  }
  return false;
}

struct WebmBlockGroupSlice {
  uint32_t id = 0u;
  uint64_t offset = 0u;
  size_t total_len = 0u;
};

struct WebmCurrentBlock {
  bool valid = false;
  bool is_simple_block = true;
  bool is_keyframe = false;
  int64_t abs_ts_ms = 0;
  uint8_t flags = 0u;
  uint64_t payload_offset = 0u;
  size_t payload_len = 0u;
  // Raw BlockGroup child element ranges (zero heap allocations per block).
  static constexpr size_t kMaxExtraChildren = 6u;
  size_t extra_count = 0u;
  WebmBlockGroupSlice extras[kMaxExtraChildren]{};
};

// Streaming single-pass EBML block cursor over a SequentialSampleReader (zero per-block allocs).
class WebmBlockCursor {
 public:
  WebmBlockCursor(SequentialSampleReader& reader, const WebmInputHeader& hdr,
                  uint8_t dst_track_num) noexcept
      : reader_(reader),
        seg_end_(hdr.segment_end),
        ts_scale_ns_(hdr.timestamp_scale_ns),
        src_track_num_(hdr.track.src_track_number),
        dst_track_num_(dst_track_num),
        is_audio_(hdr.track.track_type == 2u),
        next_level1_off_(hdr.first_cluster_offset) {}

  bool Advance() noexcept {
    current_ = {};
    if (fatal_fallback_) {
      return false;
    }

    while (true) {
      if (!in_cluster_) {
        if (!EnterNextCluster()) {
          return false;
        }
      }

      while (cluster_pos_ < cluster_end_) {
        uint32_t id = 0u;
        uint64_t sz = 0u;
        uint64_t hdr = 0u;
        bool unk = false;
        if (!ReadEbmlElementHeader(reader_, cluster_pos_, cluster_end_, id, sz, hdr, unk)) {
          if (cluster_unknown_size_) {
            in_cluster_ = false;
            next_level1_off_ = seg_end_;
            break;
          }
          fatal_fallback_ = true;
          return false;
        }
        if (cluster_unknown_size_ && IsEbmlLevel1Id(id)) {
          next_level1_off_ = cluster_pos_;
          in_cluster_ = false;
          break;
        }
        if (unk) {
          fatal_fallback_ = true;
          return false;
        }
        const uint64_t payload_off = cluster_pos_ + hdr;
        uint64_t elem_end = 0u;
        if (!CheckedAdd(payload_off, sz, elem_end) || elem_end > cluster_end_) {
          fatal_fallback_ = true;
          return false;
        }
        cluster_pos_ = elem_end;

        if (id == kEbmlIdTimestamp) {
          if (sz == 0u || sz > 8u) {
            fatal_fallback_ = true;
            return false;
          }
          bool ok = false;
          const uint8_t* ptr = reader_.ReadRange(payload_off, static_cast<size_t>(sz), ok);
          if (!ok || ptr == nullptr) {
            fatal_fallback_ = true;
            return false;
          }
          cluster_ts_ticks_ = static_cast<int64_t>(ReadEbmlUIntPayload(ptr, static_cast<size_t>(sz)));
          continue;
        }

        if (id == kEbmlIdSimpleBlock) {
          if (sz < 4u || sz > kEbmlMaxBlockGroupBytes) {
            fatal_fallback_ = true;
            return false;
          }
          const size_t inspect = static_cast<size_t>(std::min<uint64_t>(sz, 12u));
          uint8_t blk_hdr[12]{};
          bool ok = false;
          const uint8_t* ptr = reader_.ReadRange(payload_off, inspect, ok);
          if (!ok || ptr == nullptr) {
            fatal_fallback_ = true;
            return false;
          }
          std::memcpy(blk_hdr, ptr, inspect);

          uint64_t trk = 0u;
          size_t trk_len = 0u;
          bool trk_unk = false;
          if (!DecodeEbmlVint(blk_hdr, inspect, 8u, true, trk, trk_len, trk_unk) || trk_unk ||
              trk_len + 3u > sz) {
            fatal_fallback_ = true;
            return false;
          }
          if (trk != src_track_num_) {
            continue;
          }
          const int16_t rel_ts =
              static_cast<int16_t>((static_cast<uint16_t>(blk_hdr[trk_len]) << 8u) |
                                   static_cast<uint16_t>(blk_hdr[trk_len + 1u]));
          const uint8_t flags = blk_hdr[trk_len + 2u];
          const uint8_t lacing = static_cast<uint8_t>((flags >> 1u) & 0x03u);
          if (lacing != 0u) {
            // Unsupported Matroska lacing -> clean fallback to AMediaExtractor.
            fatal_fallback_ = true;
            return false;
          }
          const size_t src_hdr_len = trk_len + 3u;
          const int64_t abs_ms = ScaleWebmTicksToMs(cluster_ts_ticks_ + rel_ts, ts_scale_ns_);
          current_.valid = true;
          current_.is_simple_block = true;
          current_.is_keyframe = is_audio_ || ((flags & 0x80u) != 0u);
          current_.abs_ts_ms = std::max<int64_t>(0, abs_ms);
          current_.flags = flags;
          current_.payload_offset = payload_off + src_hdr_len;
          current_.payload_len = static_cast<size_t>(sz) - src_hdr_len;
          return true;
        }

        if (id == kEbmlIdBlockGroup) {
          if (sz < 4u || sz > kEbmlMaxBlockGroupBytes) {
            fatal_fallback_ = true;
            return false;
          }
          bool ok = false;
          const uint8_t* bg_ptr = reader_.ReadRange(payload_off, static_cast<size_t>(sz), ok);
          if (!ok || bg_ptr == nullptr) {
            fatal_fallback_ = true;
            return false;
          }
          size_t bp = 0u;
          const size_t bg_sz = static_cast<size_t>(sz);
          bool has_block = false;
          bool has_ref = false;
          uint64_t blk_trk = 0u;
          int16_t blk_rel = 0;
          uint8_t blk_flags = 0u;
          uint64_t blk_payload_off = 0u;
          size_t blk_payload_len = 0u;
          WebmBlockGroupSlice extras[WebmCurrentBlock::kMaxExtraChildren]{};
          size_t extra_count = 0u;

          while (bp < bg_sz) {
            uint32_t cid = 0u;
            uint64_t csz = 0u;
            size_t chdr = 0u;
            bool cunk = false;
            if (!DecodeEbmlHeaderFromMem(bg_ptr + bp, bg_sz - bp, cid, csz, chdr, cunk) || cunk ||
                csz > bg_sz - bp - chdr) {
              fatal_fallback_ = true;
              return false;
            }
            const size_t child_total = chdr + static_cast<size_t>(csz);
            if (cid == kEbmlIdSlices) {
              fatal_fallback_ = true;
              return false;
            }
            if (cid == kEbmlIdBlock) {
              if (csz < 4u) {
                fatal_fallback_ = true;
                return false;
              }
              const uint8_t* b = bg_ptr + bp + chdr;
              size_t trk_len = 0u;
              bool trk_unk = false;
              if (!DecodeEbmlVint(b, static_cast<size_t>(csz), 8u, true, blk_trk, trk_len,
                                  trk_unk) ||
                  trk_unk || trk_len + 3u > csz) {
                fatal_fallback_ = true;
                return false;
              }
              blk_rel = static_cast<int16_t>((static_cast<uint16_t>(b[trk_len]) << 8u) |
                                             static_cast<uint16_t>(b[trk_len + 1u]));
              blk_flags = b[trk_len + 2u];
              if (((blk_flags >> 1u) & 0x03u) != 0u) {
                fatal_fallback_ = true;
                return false;
              }
              const size_t src_hdr_len = trk_len + 3u;
              blk_payload_off = payload_off + bp + chdr + src_hdr_len;
              blk_payload_len = static_cast<size_t>(csz) - src_hdr_len;
              has_block = true;
            } else if (cid == kEbmlIdReferenceBlock) {
              has_ref = true;
              if (extra_count < WebmCurrentBlock::kMaxExtraChildren) {
                extras[extra_count++] = WebmBlockGroupSlice{cid, payload_off + bp, child_total};
              }
            } else if (cid == kEbmlIdBlockDuration || cid == kEbmlIdDiscardPadding ||
                       cid == kEbmlIdBlockAdditions) {
              if (extra_count < WebmCurrentBlock::kMaxExtraChildren) {
                extras[extra_count++] = WebmBlockGroupSlice{cid, payload_off + bp, child_total};
              }
            }
            bp += child_total;
          }

          if (!has_block || blk_trk != src_track_num_) {
            continue;
          }
          const int64_t abs_ms = ScaleWebmTicksToMs(cluster_ts_ticks_ + blk_rel, ts_scale_ns_);
          current_.valid = true;
          current_.is_simple_block = false;
          current_.is_keyframe = is_audio_ || !has_ref;
          current_.abs_ts_ms = std::max<int64_t>(0, abs_ms);
          current_.flags = blk_flags;
          current_.payload_offset = blk_payload_off;
          current_.payload_len = blk_payload_len;
          current_.extra_count = extra_count;
          for (size_t i = 0u; i < extra_count; ++i) {
            current_.extras[i] = extras[i];
          }
          return true;
        }
      }

      if (in_cluster_) {
        next_level1_off_ = cluster_end_;
        in_cluster_ = false;
      }
    }
  }

  bool has_block() const noexcept { return current_.valid; }
  bool fatal_fallback() const noexcept { return fatal_fallback_; }
  const WebmCurrentBlock& current() const noexcept { return current_; }
  uint8_t dst_track_num() const noexcept { return dst_track_num_; }
  bool is_audio() const noexcept { return is_audio_; }
  SequentialSampleReader& reader() noexcept { return reader_; }

 private:
  bool EnterNextCluster() noexcept {
    while (next_level1_off_ < seg_end_) {
      uint32_t id = 0u;
      uint64_t sz = 0u;
      uint64_t hdr = 0u;
      bool unk = false;
      if (!ReadEbmlElementHeader(reader_, next_level1_off_, seg_end_, id, sz, hdr, unk)) {
        return false;
      }
      const uint64_t payload_off = next_level1_off_ + hdr;
      if (id == kEbmlIdCluster) {
        cluster_pos_ = payload_off;
        cluster_unknown_size_ = unk;
        if (unk) {
          cluster_end_ = seg_end_;
        } else {
          uint64_t end = 0u;
          if (!CheckedAdd(payload_off, sz, end)) {
            fatal_fallback_ = true;
            return false;
          }
          cluster_end_ = std::min<uint64_t>(end, seg_end_);
        }
        cluster_ts_ticks_ = 0;
        in_cluster_ = true;
        return true;
      }
      // Trailing Cues / Tags / SeekHead / Void -> done scanning clusters.
      if (unk) {
        return false;
      }
      uint64_t next = 0u;
      if (!CheckedAdd(payload_off, sz, next) || next > seg_end_) {
        return false;
      }
      next_level1_off_ = next;
    }
    return false;
  }

  SequentialSampleReader& reader_;
  uint64_t seg_end_ = 0u;
  uint64_t ts_scale_ns_ = kWebmOutTimestampScaleNs;
  uint64_t src_track_num_ = 0u;
  uint8_t dst_track_num_ = 1u;
  bool is_audio_ = false;
  uint64_t next_level1_off_ = 0u;
  uint64_t cluster_pos_ = 0u;
  uint64_t cluster_end_ = 0u;
  bool cluster_unknown_size_ = false;
  bool in_cluster_ = false;
  int64_t cluster_ts_ticks_ = 0;
  bool fatal_fallback_ = false;
  WebmCurrentBlock current_{};
};

void BuildWebmTrackEntry(std::vector<uint8_t>& out_tracks_body, const WebmTrackMeta& meta,
                         uint8_t dst_track_number) {
  std::vector<uint8_t> entry;
  entry.reserve(128u + meta.codec_private.size() + meta.raw_media_sub_payload.size());

  AppendEbmlUInt(entry, kEbmlIdTrackNumber, dst_track_number);
  AppendEbmlUInt(entry, kEbmlIdTrackUid, dst_track_number);
  AppendEbmlUInt(entry, kEbmlIdTrackType, meta.track_type);
  if (meta.has_flag_enabled) {
    AppendEbmlUInt(entry, kEbmlIdFlagEnabled, meta.flag_enabled);
  }
  AppendEbmlUInt(entry, kEbmlIdFlagDefault, meta.has_flag_default ? meta.flag_default : 1u);
  AppendEbmlUInt(entry, kEbmlIdFlagLacing, 0u);
  AppendEbmlString(entry, kEbmlIdLanguage, meta.language.empty() ? "und" : meta.language.c_str());
  AppendEbmlString(entry, kEbmlIdCodecId, meta.codec_id.c_str());
  if (!meta.codec_private.empty()) {
    AppendEbmlBytes(entry, kEbmlIdCodecPrivate, meta.codec_private.data(),
                    meta.codec_private.size());
  }
  if (meta.has_codec_delay) {
    AppendEbmlUInt(entry, kEbmlIdCodecDelay, meta.codec_delay_ns);
  }
  if (meta.has_seek_pre_roll) {
    AppendEbmlUInt(entry, kEbmlIdSeekPreRoll, meta.seek_pre_roll_ns);
  }
  if (meta.has_default_duration && meta.default_duration_ns > 0u) {
    AppendEbmlUInt(entry, kEbmlIdDefaultDuration, meta.default_duration_ns);
  }
  if (!meta.raw_media_sub_payload.empty()) {
    AppendEbmlBytes(entry, meta.track_type == 1u ? kEbmlIdVideo : kEbmlIdAudio,
                    meta.raw_media_sub_payload.data(), meta.raw_media_sub_payload.size());
  }

  AppendEbmlId(out_tracks_body, kEbmlIdTrackEntry);
  AppendEbmlSize(out_tracks_body, entry.size());
  out_tracks_body.insert(out_tracks_body.end(), entry.begin(), entry.end());
}

void AppendSeekEntry(std::vector<uint8_t>& seek_head_body, uint32_t target_id,
                     size_t& out_pos_offset) {
  std::vector<uint8_t> seek_entry;
  seek_entry.reserve(24u);
  uint8_t id_bytes[4]{};
  id_bytes[0] = static_cast<uint8_t>((target_id >> 24u) & 0xFFu);
  id_bytes[1] = static_cast<uint8_t>((target_id >> 16u) & 0xFFu);
  id_bytes[2] = static_cast<uint8_t>((target_id >> 8u) & 0xFFu);
  id_bytes[3] = static_cast<uint8_t>(target_id & 0xFFu);
  AppendEbmlBytes(seek_entry, kEbmlIdSeekId, id_bytes, 4u);
  size_t rel_pos_off = 0u;
  AppendEbmlUIntFixed8(seek_entry, kEbmlIdSeekPosition, 0u, &rel_pos_off);

  AppendEbmlId(seek_head_body, kEbmlIdSeek);
  AppendEbmlSize(seek_head_body, seek_entry.size());
  out_pos_offset = seek_head_body.size() + rel_pos_off;
  seek_head_body.insert(seek_head_body.end(), seek_entry.begin(), seek_entry.end());
}

struct WebmCueEntry {
  uint64_t time_ms = 0u;
  uint64_t cluster_rel_offset = 0u;
};

DirectMuxStatus EmitWebmBlockIntoCluster(std::vector<uint8_t>& cluster_buf,
                                         WebmBlockCursor& cursor, int64_t cluster_ts_ms,
                                         std::vector<uint8_t>& bg_scratch) noexcept {
  try {
    const WebmCurrentBlock& blk = cursor.current();
    int64_t rel = blk.abs_ts_ms - cluster_ts_ms;
    rel = std::clamp<int64_t>(rel, -32768, 32767);
    const uint16_t rel_u16 = static_cast<uint16_t>(static_cast<int16_t>(rel));

    const uint8_t track_vint = static_cast<uint8_t>(0x80u | cursor.dst_track_num());
    uint8_t block_hdr[4]{
        track_vint,
        static_cast<uint8_t>((rel_u16 >> 8u) & 0xFFu),
        static_cast<uint8_t>(rel_u16 & 0xFFu),
        blk.flags,
    };

    if (blk.is_simple_block) {
      bool ok = false;
      const uint8_t* payload =
          (blk.payload_len > 0u) ? cursor.reader().ReadRange(blk.payload_offset, blk.payload_len, ok)
                                 : nullptr;
      if (blk.payload_len > 0u && (!ok || payload == nullptr)) {
        return DirectMuxStatus::kFallback;
      }
      const uint64_t sb_size = 4u + static_cast<uint64_t>(blk.payload_len);
      AppendEbmlId(cluster_buf, kEbmlIdSimpleBlock);
      AppendEbmlSize(cluster_buf, sb_size);
      cluster_buf.insert(cluster_buf.end(), block_hdr, block_hdr + 4u);
      if (blk.payload_len > 0u) {
        cluster_buf.insert(cluster_buf.end(), payload, payload + blk.payload_len);
      }
      return DirectMuxStatus::kOk;
    }

    // BlockGroup: preserve BlockAdditions / BlockDuration / ReferenceBlock / DiscardPadding verbatim.
    bg_scratch.clear();
    const uint64_t inner_block_size = 4u + static_cast<uint64_t>(blk.payload_len);
    AppendEbmlId(bg_scratch, kEbmlIdBlock);
    AppendEbmlSize(bg_scratch, inner_block_size);
    bg_scratch.insert(bg_scratch.end(), block_hdr, block_hdr + 4u);
    if (blk.payload_len > 0u) {
      bool ok = false;
      const uint8_t* payload = cursor.reader().ReadRange(blk.payload_offset, blk.payload_len, ok);
      if (!ok || payload == nullptr) {
        return DirectMuxStatus::kFallback;
      }
      bg_scratch.insert(bg_scratch.end(), payload, payload + blk.payload_len);
    }
    for (size_t i = 0u; i < blk.extra_count; ++i) {
      const WebmBlockGroupSlice& sl = blk.extras[i];
      if (sl.total_len == 0u) {
        continue;
      }
      bool ok = false;
      const uint8_t* extra_ptr = cursor.reader().ReadRange(sl.offset, sl.total_len, ok);
      if (!ok || extra_ptr == nullptr) {
        return DirectMuxStatus::kFallback;
      }
      bg_scratch.insert(bg_scratch.end(), extra_ptr, extra_ptr + sl.total_len);
    }

    AppendEbmlId(cluster_buf, kEbmlIdBlockGroup);
    AppendEbmlSize(cluster_buf, bg_scratch.size());
    cluster_buf.insert(cluster_buf.end(), bg_scratch.begin(), bg_scratch.end());
    return DirectMuxStatus::kOk;
  } catch (const std::bad_alloc&) {
    return DirectMuxStatus::kFatalIoError;
  }
}

DirectMuxStatus FlushWebmCluster(BufferedFileWriter& writer, const std::vector<uint8_t>& cluster_buf,
                                 int32_t& out_err) noexcept {
  if (cluster_buf.empty()) {
    return DirectMuxStatus::kOk;
  }
  uint8_t hdr[12]{};
  hdr[0] = 0x1Fu;
  hdr[1] = 0x43u;
  hdr[2] = 0xB6u;
  hdr[3] = 0x75u;
  const size_t sz_len = EncodeEbmlSizeMinimal(cluster_buf.size(), hdr + 4u);
  int32_t rc = writer.WriteAll(hdr, 4u + sz_len);
  if (rc != 0) {
    out_err = rc;
    return DirectMuxStatus::kFatalIoError;
  }
  rc = writer.WriteAll(cluster_buf.data(), cluster_buf.size());
  if (rc != 0) {
    out_err = rc;
    return DirectMuxStatus::kFatalIoError;
  }
  return DirectMuxStatus::kOk;
}

DirectMuxStatus MuxDirectFastStartWebm(SequentialSampleReader& video_reader,
                                       SequentialSampleReader& audio_reader, int out_fd,
                                       size_t page_size, WebmMuxStats& out_stats) noexcept {
  out_stats = {};
  if (!video_reader.Init() || !audio_reader.Init()) {
    out_stats.error_code = -EIO;
    return DirectMuxStatus::kFallback;
  }

  WebmInputHeader video_hdr{};
  WebmInputHeader audio_hdr{};
  if (!ParseWebmInputHeader(video_reader, 1u, video_hdr) ||
      !ParseWebmInputHeader(audio_reader, 2u, audio_hdr)) {
    return DirectMuxStatus::kFallback;
  }

  BufferedFileWriter writer(out_fd, page_size);
  if (!writer.Init()) {
    out_stats.error_code = -ENOMEM;
    return DirectMuxStatus::kFatalIoError;
  }

  // 1. Build EBML Header (DocType="webm").
  std::vector<uint8_t> ebml_body;
  ebml_body.reserve(64u);
  AppendEbmlUInt(ebml_body, kEbmlIdVersion, 1u);
  AppendEbmlUInt(ebml_body, kEbmlIdReadVersion, 1u);
  AppendEbmlUInt(ebml_body, kEbmlIdMaxIdLength, 4u);
  AppendEbmlUInt(ebml_body, kEbmlIdMaxSizeLength, 8u);
  AppendEbmlString(ebml_body, kEbmlIdDocType, "webm");
  AppendEbmlUInt(ebml_body, kEbmlIdDocTypeVersion, 4u);
  AppendEbmlUInt(ebml_body, kEbmlIdDocTypeReadVersion, 2u);

  std::vector<uint8_t> prefix;
  prefix.reserve(4096u);
  AppendEbmlId(prefix, kEbmlIdHeader);
  AppendEbmlSize(prefix, ebml_body.size());
  prefix.insert(prefix.end(), ebml_body.begin(), ebml_body.end());

  // 2. Write Segment ID + reserved 8-byte size VINT (patched at end via pwrite64).
  const uint64_t segment_size_file_off = prefix.size() + 4u;
  AppendEbmlId(prefix, kEbmlIdSegment);
  uint8_t seg_size_placeholder[8]{};
  EncodeEbmlSize8(kEbmlMaxKnownSize56, seg_size_placeholder);
  prefix.insert(prefix.end(), seg_size_placeholder, seg_size_placeholder + 8u);
  const uint64_t segment_payload_start = prefix.size();

  // 3. Build SeekHead (Info, Tracks, Cues) with fixed 8-byte SeekPosition slots.
  std::vector<uint8_t> seek_head_body;
  size_t seek_info_off_in_body = 0u;
  size_t seek_tracks_off_in_body = 0u;
  size_t seek_cues_off_in_body = 0u;
  AppendSeekEntry(seek_head_body, kEbmlIdInfo, seek_info_off_in_body);
  AppendSeekEntry(seek_head_body, kEbmlIdTracks, seek_tracks_off_in_body);
  AppendSeekEntry(seek_head_body, kEbmlIdCues, seek_cues_off_in_body);

  AppendEbmlId(prefix, kEbmlIdSeekHead);
  AppendEbmlSize(prefix, seek_head_body.size());
  const uint64_t seek_head_body_file_off = prefix.size();
  prefix.insert(prefix.end(), seek_head_body.begin(), seek_head_body.end());

  const uint64_t seek_info_file_off = seek_head_body_file_off + seek_info_off_in_body;
  const uint64_t seek_tracks_file_off = seek_head_body_file_off + seek_tracks_off_in_body;
  const uint64_t seek_cues_file_off = seek_head_body_file_off + seek_cues_off_in_body;

  // 4. Build Info with TimestampScale=1ms and fixed 8-byte double Duration slot.
  const uint64_t info_rel_off = prefix.size() - segment_payload_start;
  std::vector<uint8_t> info_body;
  info_body.reserve(128u);
  AppendEbmlUInt(info_body, kEbmlIdTimestampScale, kWebmOutTimestampScaleNs);
  AppendEbmlString(info_body, kEbmlIdMuxingApp, "OneForAll");
  AppendEbmlString(info_body, kEbmlIdWritingApp, "OneForAll WebM FastStart");
  size_t duration_off_in_info = 0u;
  AppendEbmlFloat64(info_body, kEbmlIdDuration, 0.0, &duration_off_in_info);

  AppendEbmlId(prefix, kEbmlIdInfo);
  AppendEbmlSize(prefix, info_body.size());
  const uint64_t duration_file_off = prefix.size() + duration_off_in_info;
  prefix.insert(prefix.end(), info_body.begin(), info_body.end());

  // 5. Build Tracks (TrackNumber 1 = video, TrackNumber 2 = audio).
  const uint64_t tracks_rel_off = prefix.size() - segment_payload_start;
  std::vector<uint8_t> tracks_body;
  tracks_body.reserve(512u + video_hdr.track.codec_private.size() +
                      audio_hdr.track.codec_private.size() +
                      video_hdr.track.raw_media_sub_payload.size() +
                      audio_hdr.track.raw_media_sub_payload.size());
  BuildWebmTrackEntry(tracks_body, video_hdr.track, 1u);
  BuildWebmTrackEntry(tracks_body, audio_hdr.track, 2u);
  AppendEbmlId(prefix, kEbmlIdTracks);
  AppendEbmlSize(prefix, tracks_body.size());
  prefix.insert(prefix.end(), tracks_body.begin(), tracks_body.end());

  int32_t wrc = writer.WriteAll(prefix.data(), prefix.size());
  if (wrc != 0) {
    out_stats.error_code = wrc;
    return DirectMuxStatus::kFatalIoError;
  }

  // 6. Single-pass monotonic timestamp merge directly from sliding mmap64 windows.
  WebmBlockCursor v_cur(video_reader, video_hdr, 1u);
  WebmBlockCursor a_cur(audio_reader, audio_hdr, 2u);
  (void)v_cur.Advance();
  (void)a_cur.Advance();
  if (v_cur.fatal_fallback() || a_cur.fatal_fallback() || !v_cur.has_block() ||
      !a_cur.has_block()) {
    return DirectMuxStatus::kFallback;
  }

  std::vector<uint8_t> cluster_buf;
  cluster_buf.reserve(kWebmHardClusterBytes);
  std::vector<uint8_t> bg_scratch;
  bg_scratch.reserve(256u * 1024u);
  std::vector<WebmCueEntry> cues;
  cues.reserve(1024u);

  bool cluster_open = false;
  int64_t cluster_ts_ms = 0;
  int64_t last_cluster_ts_ms = 0;
  uint64_t current_cluster_rel_off = 0u;
  int64_t max_ts_ms = 0;

  while (v_cur.has_block() || a_cur.has_block()) {
    bool pick_video = false;
    if (v_cur.has_block() && a_cur.has_block()) {
      const auto& vb = v_cur.current();
      const auto& ab = a_cur.current();
      if (vb.abs_ts_ms < ab.abs_ts_ms) {
        pick_video = true;
      } else if (vb.abs_ts_ms == ab.abs_ts_ms) {
        // Tie-break in favor of video keyframes first so new Clusters start on IDR/keyframe.
        pick_video = vb.is_keyframe || !ab.is_keyframe;
      } else {
        pick_video = false;
      }
    } else {
      pick_video = v_cur.has_block();
    }

    WebmBlockCursor& active = pick_video ? v_cur : a_cur;
    const WebmCurrentBlock& blk = active.current();
    const bool is_video_kf = pick_video && blk.is_keyframe;

    const int64_t rel_if_same = blk.abs_ts_ms - cluster_ts_ms;
    const bool rel_out_of_range = rel_if_same < -32768 || rel_if_same > 32767;
    const bool dur_limit = cluster_open && (rel_if_same >= kWebmMaxClusterDurationMs);
    const bool size_soft =
        cluster_open && is_video_kf && cluster_buf.size() >= kWebmSoftClusterBytes;
    const bool size_hard = cluster_open && cluster_buf.size() >= kWebmHardClusterBytes;
    const bool keyframe_split =
        cluster_open && is_video_kf && (rel_if_same >= kWebmKeyframeSplitMinMs);

    if (cluster_open &&
        (rel_out_of_range || dur_limit || size_soft || size_hard || keyframe_split)) {
      const DirectMuxStatus fl = FlushWebmCluster(writer, cluster_buf, out_stats.error_code);
      if (fl != DirectMuxStatus::kOk) {
        return fl;
      }
      ++out_stats.clusters;
      cluster_buf.clear();
      cluster_open = false;
    }

    if (!cluster_open) {
      current_cluster_rel_off = writer.total_written() - segment_payload_start;
      cluster_ts_ms = std::max<int64_t>(blk.abs_ts_ms, last_cluster_ts_ms);
      last_cluster_ts_ms = cluster_ts_ms;
      AppendEbmlUInt(cluster_buf, kEbmlIdTimestamp, static_cast<uint64_t>(cluster_ts_ms));
      cluster_open = true;
      if (is_video_kf || cues.empty()) {
        cues.push_back(WebmCueEntry{
            static_cast<uint64_t>(cluster_ts_ms),
            current_cluster_rel_off,
        });
      }
    }

    const DirectMuxStatus em = EmitWebmBlockIntoCluster(cluster_buf, active, cluster_ts_ms, bg_scratch);
    if (em != DirectMuxStatus::kOk) {
      return em;
    }
    if (blk.abs_ts_ms > max_ts_ms) {
      max_ts_ms = blk.abs_ts_ms;
    }
    if (pick_video) {
      ++out_stats.video_samples;
    } else {
      ++out_stats.audio_samples;
    }

    (void)active.Advance();
    if (active.fatal_fallback()) {
      return DirectMuxStatus::kFallback;
    }
  }

  if (cluster_open && !cluster_buf.empty()) {
    const DirectMuxStatus fl = FlushWebmCluster(writer, cluster_buf, out_stats.error_code);
    if (fl != DirectMuxStatus::kOk) {
      return fl;
    }
    ++out_stats.clusters;
    cluster_buf.clear();
  }

  if (out_stats.video_samples == 0u || out_stats.audio_samples == 0u || out_stats.clusters == 0u) {
    return DirectMuxStatus::kFallback;
  }

  // 7. Write trailing Cues seek index for instant scrubbing.
  const uint64_t cues_rel_off = writer.total_written() - segment_payload_start;
  std::vector<uint8_t> cues_body;
  cues_body.reserve(cues.size() * 24u);
  for (const WebmCueEntry& cue : cues) {
    std::vector<uint8_t> track_pos;
    track_pos.reserve(16u);
    AppendEbmlUInt(track_pos, kEbmlIdCueTrack, 1u);
    AppendEbmlUInt(track_pos, kEbmlIdCueClusterPosition, cue.cluster_rel_offset);

    std::vector<uint8_t> cue_point;
    cue_point.reserve(28u);
    AppendEbmlUInt(cue_point, kEbmlIdCueTime, cue.time_ms);
    AppendEbmlId(cue_point, kEbmlIdCueTrackPositions);
    AppendEbmlSize(cue_point, track_pos.size());
    cue_point.insert(cue_point.end(), track_pos.begin(), track_pos.end());

    AppendEbmlId(cues_body, kEbmlIdCuePoint);
    AppendEbmlSize(cues_body, cue_point.size());
    cues_body.insert(cues_body.end(), cue_point.begin(), cue_point.end());
  }
  out_stats.cues = cues.size();

  std::vector<uint8_t> cues_hdr;
  cues_hdr.reserve(12u);
  AppendEbmlId(cues_hdr, kEbmlIdCues);
  AppendEbmlSize(cues_hdr, cues_body.size());
  wrc = writer.WriteAll(cues_hdr.data(), cues_hdr.size());
  if (wrc == 0) {
    wrc = writer.WriteAll(cues_body.data(), cues_body.size());
  }
  if (wrc == 0) {
    wrc = writer.Flush();
  }
  if (wrc != 0) {
    out_stats.error_code = wrc;
    return DirectMuxStatus::kFatalIoError;
  }

  // 8. Patch Segment size, SeekHead offsets, and Info.Duration via pwrite64.
  const uint64_t final_file_size = writer.total_written();
  const uint64_t segment_payload_size = final_file_size - segment_payload_start;
  if (segment_payload_size >= kEbmlMaxKnownSize56) {
    return DirectMuxStatus::kFallback;
  }

  uint8_t seg_sz_enc[8]{};
  EncodeEbmlSize8(segment_payload_size, seg_sz_enc);
  wrc = PwriteExactFd(out_fd, segment_size_file_off, seg_sz_enc, 8u);
  if (wrc != 0) {
    out_stats.error_code = wrc;
    return DirectMuxStatus::kFatalIoError;
  }

  uint8_t u64_buf[8]{};
  WriteU64BEAt(u64_buf, info_rel_off);
  wrc = PwriteExactFd(out_fd, seek_info_file_off, u64_buf, 8u);
  if (wrc != 0) {
    out_stats.error_code = wrc;
    return DirectMuxStatus::kFatalIoError;
  }
  WriteU64BEAt(u64_buf, tracks_rel_off);
  wrc = PwriteExactFd(out_fd, seek_tracks_file_off, u64_buf, 8u);
  if (wrc != 0) {
    out_stats.error_code = wrc;
    return DirectMuxStatus::kFatalIoError;
  }
  WriteU64BEAt(u64_buf, cues_rel_off);
  wrc = PwriteExactFd(out_fd, seek_cues_file_off, u64_buf, 8u);
  if (wrc != 0) {
    out_stats.error_code = wrc;
    return DirectMuxStatus::kFatalIoError;
  }

  // Prefer the greater of measured max block timestamp + one frame or input Info.Duration.
  double duration_ms = static_cast<double>(max_ts_ms);
  if (video_hdr.track.has_default_duration && video_hdr.track.default_duration_ns > 0u) {
    duration_ms += static_cast<double>(video_hdr.track.default_duration_ns) / 1'000'000.0;
  }
  const double v_in_dur_ms =
      video_hdr.duration_ticks * (static_cast<double>(video_hdr.timestamp_scale_ns) / 1'000'000.0);
  const double a_in_dur_ms =
      audio_hdr.duration_ticks * (static_cast<double>(audio_hdr.timestamp_scale_ns) / 1'000'000.0);
  if (v_in_dur_ms > duration_ms && v_in_dur_ms < 1e12) {
    duration_ms = v_in_dur_ms;
  }
  if (a_in_dur_ms > duration_ms && a_in_dur_ms < 1e12) {
    duration_ms = a_in_dur_ms;
  }
  uint64_t dur_bits = 0u;
  std::memcpy(&dur_bits, &duration_ms, sizeof(dur_bits));
  WriteU64BEAt(u64_buf, dur_bits);
  wrc = PwriteExactFd(out_fd, duration_file_off, u64_buf, 8u);
  if (wrc != 0) {
    out_stats.error_code = wrc;
    return DirectMuxStatus::kFatalIoError;
  }

  out_stats.used_mmap = video_reader.using_mmap() && audio_reader.using_mmap();
  return DirectMuxStatus::kOk;
}

}  // namespace

int32_t MediaMuxerEngine::MuxAdaptiveFiles(const std::string& video_path,
                                           const std::string& audio_path,
                                           const std::string& output_path,
                                           bool is_webm) noexcept {
  if (video_path.empty() || audio_path.empty() || output_path.empty()) {
    return -EINVAL;
  }

  const auto start_tp = std::chrono::steady_clock::now();

  int64_t video_size = 0;
  int64_t audio_size = 0;
  int32_t io_err = 0;

  UniqueFd video_fd = OpenReadOnlyCloexec(video_path, video_size, io_err);
  if (!video_fd.valid()) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Failed opening video input '%s' (err=%d)",
                        video_path.c_str(), io_err);
    return io_err != 0 ? io_err : -ENOENT;
  }

  UniqueFd audio_fd = OpenReadOnlyCloexec(audio_path, audio_size, io_err);
  if (!audio_fd.valid()) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Failed opening audio input '%s' (err=%d)",
                        audio_path.c_str(), io_err);
    return io_err != 0 ? io_err : -ENOENT;
  }

  UniqueFd out_fd = OpenOutputCloexec(output_path, io_err);
  if (!out_fd.valid()) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Failed opening mux output '%s' (err=%d)",
                        output_path.c_str(), io_err);
    return io_err != 0 ? io_err : -EIO;
  }

  auto cleanup_partial_output = [&]() noexcept {
    out_fd.Reset();
    ::unlink(output_path.c_str());
  };

  const size_t page_size = QueryRuntimePageSize();

  try {
    SequentialSampleReader video_reader(video_fd.get(), static_cast<uint64_t>(video_size),
                                        page_size);
    SequentialSampleReader audio_reader(audio_fd.get(), static_cast<uint64_t>(audio_size),
                                        page_size);
    TrackSampleIndex video_idx{};
    TrackSampleIndex audio_idx{};
    bool preindexed_mp4_ok = false;
    bool v_fragmented = false;
    bool a_fragmented = false;
    long long index_ms = 0;

    // Fast Path 1: pure C++20 direct fast-start MP4 ISOBMFF remuxer (isobmff-direct-faststart).
    // Completely bypasses AMediaExtractor and AMediaMuxer/MPEG4Writer for standard & fMP4 inputs.
    if (!is_webm) {
      const auto idx_start = std::chrono::steady_clock::now();
      const bool readers_ready = video_reader.Init() && audio_reader.Init();
      const bool v_ok =
          readers_ready && BuildIsoBmffSampleIndex(video_reader, true, false, video_idx);
      const bool a_ok =
          readers_ready && BuildIsoBmffSampleIndex(audio_reader, false, false, audio_idx);
      index_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
                     std::chrono::steady_clock::now() - idx_start)
                     .count();

      if (v_ok && a_ok && !video_idx.samples.empty() && !audio_idx.samples.empty()) {
        preindexed_mp4_ok = true;
        v_fragmented = video_idx.is_fragmented;
        a_fragmented = audio_idx.is_fragmented;

        DirectMuxStats direct_stats{};
        const DirectMuxStatus direct_status = MuxDirectFastStartMp4(
            video_reader, video_idx, audio_reader, audio_idx, out_fd.get(), page_size,
            direct_stats);
        if (direct_status == DirectMuxStatus::kOk) {
          video_fd.Reset();
          audio_fd.Reset();
          const int sync_rc = RetryFsync(out_fd.get());
          if (sync_rc != 0) {
            __android_log_print(ANDROID_LOG_ERROR, kTag, "fsync failed on '%s' (err=%d)",
                                output_path.c_str(), sync_rc);
            cleanup_partial_output();
            return sync_rc;
          }
          out_fd.Reset();

          const auto elapsed_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
                                      std::chrono::steady_clock::now() - start_tp)
                                      .count();
          __android_log_print(
              ANDROID_LOG_INFO, kTag,
              "Native C++20 mux complete (path=isobmff-direct-faststart, io=%s, format=mp4, vSamples=%llu, aSamples=%llu, idxMs=%lld, moovBytes=%zu, chunks=%llu, page=%zu, elapsed=%lldms)",
              direct_stats.used_mmap ? "mmap8m" : "ring4m",
              static_cast<unsigned long long>(direct_stats.video_samples),
              static_cast<unsigned long long>(direct_stats.audio_samples), index_ms,
              direct_stats.moov_bytes, static_cast<unsigned long long>(direct_stats.chunks),
              page_size, static_cast<long long>(elapsed_ms));
          return 0;
        }
        if (direct_status == DirectMuxStatus::kFatalIoError) {
          __android_log_print(ANDROID_LOG_ERROR, kTag,
                              "Direct fast-start MP4 mux failed with I/O error (err=%d)",
                              direct_stats.error_code);
          cleanup_partial_output();
          return (direct_stats.error_code != 0) ? direct_stats.error_code : -EIO;
        }

        // Reset output cleanly before falling back to AMediaMuxer.
        (void)::ftruncate64(out_fd.get(), 0);
        (void)::lseek64(out_fd.get(), 0, SEEK_SET);
        __android_log_print(
            ANDROID_LOG_WARN, kTag,
            "Direct fast-start MP4 precondition rejected (vEntry=0x%08x, aEntry=0x%08x, vStsd=%zu, aStsd=%zu); falling back to AMediaMuxer",
            video_idx.stsd_entry_type, audio_idx.stsd_entry_type, video_idx.raw_stsd.size(),
            audio_idx.raw_stsd.size());
      } else {
        __android_log_print(
            ANDROID_LOG_WARN, kTag,
            "ISO-BMFF sample index unavailable (vOk=%d/%zu, aOk=%d/%zu); falling back to chunked AMediaExtractor",
            v_ok ? 1 : 0, video_idx.samples.size(), a_ok ? 1 : 0, audio_idx.samples.size());
      }
    } else {
      // Fast Path 2: pure C++20 direct zero-copy EBML/Matroska/WebM remuxer (webm-direct-faststart).
      // Completely bypasses AMediaExtractor and AMediaMuxer/WebmWriter for VP8/VP9/AV1 + Opus/Vorbis.
      WebmMuxStats webm_stats{};
      const DirectMuxStatus webm_status = MuxDirectFastStartWebm(
          video_reader, audio_reader, out_fd.get(), page_size, webm_stats);
      if (webm_status == DirectMuxStatus::kOk) {
        video_fd.Reset();
        audio_fd.Reset();
        const int sync_rc = RetryFsync(out_fd.get());
        if (sync_rc != 0) {
          __android_log_print(ANDROID_LOG_ERROR, kTag, "fsync failed on '%s' (err=%d)",
                              output_path.c_str(), sync_rc);
          cleanup_partial_output();
          return sync_rc;
        }
        out_fd.Reset();

        const auto elapsed_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
                                    std::chrono::steady_clock::now() - start_tp)
                                    .count();
        __android_log_print(
            ANDROID_LOG_INFO, kTag,
            "Native C++20 mux complete (path=webm-direct-faststart, io=%s, format=webm, vSamples=%llu, aSamples=%llu, clusters=%llu, cues=%llu, page=%zu, elapsed=%lldms)",
            webm_stats.used_mmap ? "mmap8m" : "ring4m",
            static_cast<unsigned long long>(webm_stats.video_samples),
            static_cast<unsigned long long>(webm_stats.audio_samples),
            static_cast<unsigned long long>(webm_stats.clusters),
            static_cast<unsigned long long>(webm_stats.cues),
            page_size, static_cast<long long>(elapsed_ms));
        return 0;
      }
      if (webm_status == DirectMuxStatus::kFatalIoError) {
        __android_log_print(ANDROID_LOG_ERROR, kTag,
                            "Direct fast-start WebM mux failed with I/O error (err=%d)",
                            webm_stats.error_code);
        cleanup_partial_output();
        return (webm_stats.error_code != 0) ? webm_stats.error_code : -EIO;
      }

      // Reset output cleanly before falling back to AMediaExtractor / AMediaMuxer.
      (void)::ftruncate64(out_fd.get(), 0);
      (void)::lseek64(out_fd.get(), 0, SEEK_SET);
      __android_log_print(
          ANDROID_LOG_WARN, kTag,
          "Direct fast-start WebM precondition rejected; falling back to chunked AMediaExtractor/AMediaMuxer");
    }

    // Fallback Path: AMediaExtractor + AMediaMuxer (only for unsupported/malformed inputs).
    UniqueExtractor video_extractor(AMediaExtractor_new());
    UniqueExtractor audio_extractor(AMediaExtractor_new());
    if (!video_extractor || !audio_extractor) {
      cleanup_partial_output();
      return kErrCreateExtractor;
    }

    if (AMediaExtractor_setDataSourceFd(video_extractor.get(), video_fd.get(), 0,
                                        static_cast<off64_t>(video_size)) != AMEDIA_OK) {
      cleanup_partial_output();
      return kErrVideoDataSource;
    }

    if (AMediaExtractor_setDataSourceFd(audio_extractor.get(), audio_fd.get(), 0,
                                        static_cast<off64_t>(audio_size)) != AMEDIA_OK) {
      cleanup_partial_output();
      return kErrAudioDataSource;
    }

    SelectedTrack video_track{};
    if (!SelectFirstTrack(video_extractor.get(), "video/", video_track)) {
      cleanup_partial_output();
      return kErrNoVideoTrack;
    }

    SelectedTrack audio_track{};
    if (!SelectFirstTrack(audio_extractor.get(), "audio/", audio_track)) {
      cleanup_partial_output();
      return kErrNoAudioTrack;
    }

    const OutputFormat output_format =
        is_webm ? AMEDIAMUXER_OUTPUT_FORMAT_WEBM : AMEDIAMUXER_OUTPUT_FORMAT_MPEG_4;
    ScopedMuxer muxer(AMediaMuxer_new(out_fd.get(), output_format));
    if (!muxer.valid()) {
      cleanup_partial_output();
      return kErrCreateMuxer;
    }

    const ssize_t mux_video_track = AMediaMuxer_addTrack(muxer.get(), video_track.format.get());
    const ssize_t mux_audio_track = AMediaMuxer_addTrack(muxer.get(), audio_track.format.get());
    if (mux_video_track < 0 || mux_audio_track < 0) {
      muxer.Reset();
      cleanup_partial_output();
      return kErrAddTrack;
    }

    uint64_t video_samples = 0u;
    uint64_t audio_samples = 0u;
    uint64_t interleave_runs = 0u;
    uint64_t total_win_advances = 0u;
    size_t reported_buf_bytes = 0u;
    bool used_zero_ipc = false;
    bool used_mmap_io = false;
    int32_t rc = 0;

    if (preindexed_mp4_ok &&
        (!video_track.is_avc_or_hevc ||
         (video_idx.nal_length_size >= 1u && video_idx.nal_length_size <= 4u))) {
      // Release both AMediaExtractors immediately before the zero-IPC fallback loop.
      video_extractor.reset();
      audio_extractor.reset();
      used_zero_ipc = true;
    }

    if (muxer.Start() != AMEDIA_OK) {
      muxer.Reset();
      cleanup_partial_output();
      return kErrStartMuxer;
    }

    if (used_zero_ipc) {
      rc = MuxChunkedZeroIpc(video_reader, video_idx, static_cast<size_t>(mux_video_track),
                             audio_reader, audio_idx, static_cast<size_t>(mux_audio_track),
                             muxer.get(), video_samples, audio_samples, interleave_runs);
      used_mmap_io = video_reader.using_mmap() && audio_reader.using_mmap();
      reported_buf_bytes =
          video_reader.active_window_bytes() + audio_reader.active_window_bytes();
      total_win_advances = video_reader.window_advances() + audio_reader.window_advances();
      video_fd.Reset();
      audio_fd.Reset();
    } else {
      const size_t initial_buf_size = std::max<size_t>(kMinSampleBufferBytes, page_size * 128u);
      const size_t max_track_input = static_cast<size_t>(
          std::max<int32_t>(video_track.max_input_size, audio_track.max_input_size));
      const size_t target_buf_size = std::max(initial_buf_size, max_track_input);

      PageAlignedBuffer sample_buffer(page_size);
      if (!sample_buffer.EnsureCapacity(target_buf_size)) {
        muxer.Reset();
        cleanup_partial_output();
        return -ENOMEM;
      }
      reported_buf_bytes = sample_buffer.capacity();

      rc = MuxChunkedExtractorFallback(
          video_extractor.get(), video_track.index, static_cast<size_t>(mux_video_track),
          audio_extractor.get(), audio_track.index, static_cast<size_t>(mux_audio_track),
          muxer.get(), sample_buffer, video_samples, audio_samples, interleave_runs);
      video_extractor.reset();
      audio_extractor.reset();
      video_fd.Reset();
      audio_fd.Reset();
    }

    if (rc != 0) {
      muxer.Reset();
      cleanup_partial_output();
      return rc;
    }

    // Stop muxer strictly ONCE on normal completion; destructor only deletes after started_=false.
    const media_status_t stop_status = muxer.StopOnce();
    muxer.Reset();
    if (stop_status != AMEDIA_OK) {
      __android_log_print(ANDROID_LOG_ERROR, kTag, "AMediaMuxer_stop failed (status=%d)",
                          static_cast<int>(stop_status));
      cleanup_partial_output();
      return kErrStopMuxer;
    }

    const int sync_rc = RetryFsync(out_fd.get());
    if (sync_rc != 0) {
      __android_log_print(ANDROID_LOG_ERROR, kTag, "fsync failed on '%s' (err=%d)",
                          output_path.c_str(), sync_rc);
      cleanup_partial_output();
      return sync_rc;
    }
    out_fd.Reset();

    const auto elapsed_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
                                std::chrono::steady_clock::now() - start_tp)
                                .count();
    __android_log_print(
        ANDROID_LOG_INFO, kTag,
        "Native C++20 mux complete (path=%s, io=%s, format=%s, vSamples=%llu, aSamples=%llu, vFrag=%d, aFrag=%d, idxMs=%lld, runs=%llu, buf=%zu, winAdv=%llu, page=%zu, elapsed=%lldms)",
        used_zero_ipc ? "isobmff-zero-ipc" : "extractor-chunked",
        used_zero_ipc ? (used_mmap_io ? "mmap8m" : "ring4m") : "extractor",
        is_webm ? "webm" : "mp4", static_cast<unsigned long long>(video_samples),
        static_cast<unsigned long long>(audio_samples), v_fragmented ? 1 : 0, a_fragmented ? 1 : 0,
        index_ms, static_cast<unsigned long long>(interleave_runs), reported_buf_bytes,
        static_cast<unsigned long long>(total_win_advances), page_size,
        static_cast<long long>(elapsed_ms));
    return 0;
  } catch (const std::bad_alloc&) {
    cleanup_partial_output();
    return -ENOMEM;
  } catch (...) {
    cleanup_partial_output();
    return -EIO;
  }
}

}  // namespace oneforall
