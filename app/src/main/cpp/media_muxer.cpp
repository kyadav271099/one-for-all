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
#include <media/NdkMediaCodec.h>
#include <media/NdkMediaExtractor.h>
#include <media/NdkMediaFormat.h>
#include <media/NdkMediaMuxer.h>
#include <memory>
#include <strings.h>
#include <sys/stat.h>
#include <unistd.h>

namespace oneforall {

namespace {

constexpr const char* kTag = "OneForAllMediaMuxer";
constexpr size_t kMinSampleBufferBytes = 2u * 1024u * 1024u;   // 2 MiB baseline
constexpr size_t kMaxSampleBufferBytes = 64u * 1024u * 1024u;  // 64 MiB safety cap
constexpr size_t kFallbackAlignmentBytes = 16384u;             // 16 KB Android alignment

// Matches android.media.MediaExtractor.SAMPLE_FLAG_PARTIAL_FRAME (absent from NdkMediaExtractor.h).
constexpr uint32_t kExtractorSampleFlagPartialFrame = 4u;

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

struct ExtractorDeleter {
  void operator()(AMediaExtractor* ptr) const noexcept {
    if (ptr != nullptr) {
      AMediaExtractor_delete(ptr);
    }
  }
};

struct MuxerDeleter {
  void operator()(AMediaMuxer* ptr) const noexcept {
    if (ptr != nullptr) {
      AMediaMuxer_delete(ptr);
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
using UniqueMuxer = std::unique_ptr<AMediaMuxer, MuxerDeleter>;
using UniqueMediaFormat = std::unique_ptr<AMediaFormat, MediaFormatDeleter>;

size_t QueryRuntimePageSize() noexcept {
  const long sys_page = ::sysconf(_SC_PAGESIZE);
  if (sys_page > 0) {
    return static_cast<size_t>(sys_page);
  }
  return kFallbackAlignmentBytes;
}

size_t AlignUp(size_t value, size_t alignment) noexcept {
  if (alignment == 0) return value;
  const size_t rem = value % alignment;
  return rem == 0 ? value : (value + (alignment - rem));
}

// Single reusable page-aligned native buffer allocated via sysconf(_SC_PAGESIZE) + posix_memalign.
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

  bool EnsureCapacity(size_t requested_bytes) noexcept {
    const size_t clamped = std::min(requested_bytes, kMaxSampleBufferBytes);
    const size_t aligned = AlignUp(std::max(clamped, page_size_), page_size_);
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
  size_t capacity() const noexcept { return capacity_; }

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
      out_track.index = static_cast<int32_t>(i);
      out_track.format = std::move(fmt);
      return true;
    }
  }
  return false;
}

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

// Tight zero-JNI native sample copy loop for one track.
int32_t CopyTrackSamples(AMediaExtractor* extractor, int32_t source_track_idx,
                         AMediaMuxer* muxer, size_t dest_track_idx,
                         PageAlignedBuffer& buffer, uint64_t& out_samples_written) noexcept {
  AMediaExtractor_seekTo(extractor, 0, AMEDIAEXTRACTOR_SEEK_CLOSEST_SYNC);

  uint8_t* const buf_ptr = buffer.data();
  const size_t buf_cap = buffer.capacity();
  uint64_t samples = 0;
  bool has_first_pts = false;
  int64_t pts_offset_us = 0;
  int64_t last_pts_us = 0;

  while (true) {
    const ssize_t sample_size = AMediaExtractor_readSampleData(extractor, buf_ptr, buf_cap);
    if (sample_size < 0) {
      break;
    }

    const int current_track = AMediaExtractor_getSampleTrackIndex(extractor);
    const uint32_t raw_flags = AMediaExtractor_getSampleFlags(extractor);
    const bool is_eos = (raw_flags & AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM) != 0u;

    if (current_track == source_track_idx && sample_size > 0) {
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
      if (safe_pts < last_pts_us) {
        safe_pts = last_pts_us;
      }
      last_pts_us = safe_pts;

      AMediaCodecBufferInfo info{};
      info.offset = 0;
      info.size = static_cast<int32_t>(sample_size);
      info.presentationTimeUs = safe_pts;
      info.flags = MapExtractorFlagsToCodecFlags(raw_flags);
      if (is_eos) {
        info.flags |= AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM;
      }

      const media_status_t write_status =
          AMediaMuxer_writeSampleData(muxer, dest_track_idx, buf_ptr, &info);
      if (write_status != AMEDIA_OK) {
        __android_log_print(ANDROID_LOG_ERROR, kTag,
                            "AMediaMuxer_writeSampleData failed (status=%d, track=%zu, pts=%lld, size=%zd)",
                            static_cast<int>(write_status), dest_track_idx,
                            static_cast<long long>(safe_pts), sample_size);
        return kErrWriteSample;
      }
      ++samples;
    }

    if (is_eos) {
      break;
    }
    if (!AMediaExtractor_advance(extractor)) {
      break;
    }
  }

  out_samples_written = samples;
  return samples > 0 ? 0 : kErrNoSamples;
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
  UniqueMuxer muxer(AMediaMuxer_new(out_fd.get(), output_format));
  if (!muxer) {
    cleanup_partial_output();
    return kErrCreateMuxer;
  }

  const ssize_t mux_video_track = AMediaMuxer_addTrack(muxer.get(), video_track.format.get());
  const ssize_t mux_audio_track = AMediaMuxer_addTrack(muxer.get(), audio_track.format.get());
  if (mux_video_track < 0 || mux_audio_track < 0) {
    cleanup_partial_output();
    return kErrAddTrack;
  }

  if (AMediaMuxer_start(muxer.get()) != AMEDIA_OK) {
    cleanup_partial_output();
    return kErrStartMuxer;
  }

  const size_t page_size = QueryRuntimePageSize();
  const size_t initial_buf_size = std::max<size_t>(kMinSampleBufferBytes, page_size * 128u);
  const size_t max_track_input = static_cast<size_t>(
      std::max<int32_t>(video_track.max_input_size, audio_track.max_input_size));
  const size_t target_buf_size = std::max(initial_buf_size, max_track_input);

  PageAlignedBuffer sample_buffer(page_size);
  if (!sample_buffer.EnsureCapacity(target_buf_size)) {
    AMediaMuxer_stop(muxer.get());
    muxer.reset();
    cleanup_partial_output();
    return -ENOMEM;
  }

  uint64_t video_samples = 0;
  int32_t rc = CopyTrackSamples(video_extractor.get(), video_track.index, muxer.get(),
                                static_cast<size_t>(mux_video_track), sample_buffer,
                                video_samples);
  video_extractor.reset();
  video_fd.Reset();
  if (rc != 0) {
    AMediaMuxer_stop(muxer.get());
    muxer.reset();
    cleanup_partial_output();
    return rc;
  }

  uint64_t audio_samples = 0;
  rc = CopyTrackSamples(audio_extractor.get(), audio_track.index, muxer.get(),
                        static_cast<size_t>(mux_audio_track), sample_buffer, audio_samples);
  audio_extractor.reset();
  audio_fd.Reset();
  if (rc != 0) {
    AMediaMuxer_stop(muxer.get());
    muxer.reset();
    cleanup_partial_output();
    return rc;
  }

  const media_status_t stop_status = AMediaMuxer_stop(muxer.get());
  muxer.reset();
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
      "Native C++20 mux complete (format=%s, vSamples=%llu, aSamples=%llu, buf=%zu, page=%zu, elapsed=%lldms)",
      is_webm ? "webm" : "mp4", static_cast<unsigned long long>(video_samples),
      static_cast<unsigned long long>(audio_samples), sample_buffer.capacity(), page_size,
      static_cast<long long>(elapsed_ms));
  return 0;
}

}  // namespace oneforall
