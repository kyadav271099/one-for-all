#include "ffmpeg_engine.h"

extern "C" {
#include <libavcodec/avcodec.h>
#include <libavcodec/bsf.h>
#include <libavformat/avformat.h>
#include <libavutil/audio_fifo.h>
#include <libavutil/avutil.h>
#include <libavutil/channel_layout.h>
#include <libavutil/dict.h>
#include <libavutil/error.h>
#include <libavutil/mathematics.h>
#include <libavutil/mem.h>
#include <libavutil/opt.h>
#include <libavutil/samplefmt.h>
#include <libswresample/swresample.h>
}

#include <android/log.h>
#include <fcntl.h>
#include <jni.h>
#include <sys/stat.h>
#include <unistd.h>

#include <algorithm>
#include <atomic>
#include <cctype>
#include <cerrno>
#include <chrono>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <memory>
#include <string>
#include <string_view>
#include <vector>

namespace {

constexpr const char* kTag = "OneForAllFFmpeg";
constexpr int64_t kProgressThrottleMs = 60;
constexpr size_t kMinIoBufferBytes = 256u * 1024u;
constexpr size_t kIoBufferPageMultiplier = 64u;

long QueryPageSize() noexcept {
  const long ps = ::sysconf(_SC_PAGESIZE);
  return ps > 0 ? ps : 16384L;
}

size_t GetDynamicIoBufferSize() noexcept {
  const size_t ps = static_cast<size_t>(QueryPageSize());
  return std::max<size_t>(kMinIoBufferBytes, ps * kIoBufferPageMultiplier);
}

int64_t NowMs() noexcept {
  using namespace std::chrono;
  return duration_cast<milliseconds>(steady_clock::now().time_since_epoch()).count();
}

std::string AvErrStr(int errnum) {
  char buf[AV_ERROR_MAX_STRING_SIZE] = {};
  av_strerror(errnum, buf, sizeof(buf));
  return std::string(buf);
}

void CopyCString(char* dst, size_t dst_cap, std::string_view src) noexcept {
  if (dst == nullptr || dst_cap == 0) return;
  const size_t n = std::min(dst_cap - 1, src.size());
  if (n > 0) {
    std::memcpy(dst, src.data(), n);
  }
  dst[n] = '\0';
}

void ResetResult(OfaFfmpegResult* res) noexcept {
  if (res != nullptr) {
    std::memset(res, 0, sizeof(*res));
  }
}

int32_t FinishResult(OfaFfmpegResult* res,
                     int32_t status,
                     int64_t start_ms,
                     std::string_view path_mode,
                     std::string_view error_msg,
                     int64_t output_bytes = 0,
                     int64_t video_dur_us = 0,
                     int64_t audio_dur_us = 0,
                     uint32_t video_pkts = 0,
                     uint32_t audio_pkts = 0) noexcept {
  if (res != nullptr) {
    res->status_code = status;
    res->output_bytes = output_bytes;
    res->video_duration_us = video_dur_us;
    res->audio_duration_us = audio_dur_us;
    res->elapsed_ms = std::max<int64_t>(0, NowMs() - start_ms);
    res->video_packets = video_pkts;
    res->audio_packets = audio_pkts;
    CopyCString(res->path_mode, sizeof(res->path_mode), path_mode);
    CopyCString(res->error_msg, sizeof(res->error_msg), error_msg);
  }
  return status;
}

int64_t QueryFileSizeBytes(const std::string& path) noexcept {
  struct stat st {};
  if (::stat(path.c_str(), &st) != 0) {
    return 0;
  }
  return st.st_size > 0 ? static_cast<int64_t>(st.st_size) : 0;
}

std::string LowerExtension(std::string_view path) {
  const size_t slash = path.find_last_of('/');
  const size_t dot = path.find_last_of('.');
  if (dot == std::string_view::npos || (slash != std::string_view::npos && dot < slash)) {
    return {};
  }
  std::string ext(path.substr(dot + 1));
  std::transform(ext.begin(), ext.end(), ext.begin(),
                 [](unsigned char c) { return static_cast<char>(std::tolower(c)); });
  return ext;
}

std::string LowerAscii(std::string_view s) {
  std::string out(s);
  std::transform(out.begin(), out.end(), out.begin(),
                 [](unsigned char c) { return static_cast<char>(std::tolower(c)); });
  return out;
}

const char* ResolveOutputFormatName(std::string_view output_path) noexcept {
  const std::string ext = LowerExtension(output_path);
  if (ext == "mp4" || ext == "m4v") return "mp4";
  if (ext == "webm") return "webm";
  if (ext == "mkv") return "matroska";
  if (ext == "m4a") return "ipod";
  if (ext == "mov") return "mov";
  if (ext == "ts" || ext == "m2ts") return "mpegts";
  if (ext == "mp3") return "mp3";
  if (ext == "ogg" || ext == "oga") return "ogg";
  if (ext == "opus") return "opus";
  if (ext == "flac") return "flac";
  if (ext == "wav") return "wav";
  if (ext == "aac") return "adts";
  return "mp4";
}

bool IsIsobmffFormat(std::string_view fmt_name) noexcept {
  return fmt_name == "mp4" || fmt_name == "ipod" || fmt_name == "mov";
}

bool IsMatroskaFamily(std::string_view fmt_name) noexcept {
  return fmt_name == "matroska" || fmt_name == "webm";
}

std::string MakeAtomicTempPath(const std::string& output_path) {
  const size_t slash = output_path.find_last_of('/');
  if (slash == std::string::npos) {
    return ".oneforall_" + output_path + ".mux.tmp";
  }
  const std::string dir = output_path.substr(0, slash + 1);
  const std::string base = output_path.substr(slash + 1);
  return dir + ".oneforall_" + base + ".mux.tmp";
}

// ============================================================================
// RAII Wrappers for FFmpeg 8.1.4 Resources & Atomic Staging
// ============================================================================

struct AvFormatInputDeleter {
  void operator()(AVFormatContext* ctx) const noexcept {
    if (ctx != nullptr) {
      avformat_close_input(&ctx);
    }
  }
};

struct AvFormatOutputDeleter {
  void operator()(AVFormatContext* ctx) const noexcept {
    if (ctx != nullptr) {
      if (ctx->oformat != nullptr && !(ctx->oformat->flags & AVFMT_NOFILE) && ctx->pb != nullptr) {
        avio_closep(&ctx->pb);
      }
      avformat_free_context(ctx);
    }
  }
};

struct AvIoCtxDeleter {
  void operator()(AVIOContext* ctx) const noexcept {
    if (ctx != nullptr) {
      av_freep(&ctx->buffer);
      avio_context_free(&ctx);
    }
  }
};

struct AvPacketDeleter {
  void operator()(AVPacket* pkt) const noexcept {
    if (pkt != nullptr) {
      av_packet_free(&pkt);
    }
  }
};

struct AvFrameDeleter {
  void operator()(AVFrame* frame) const noexcept {
    if (frame != nullptr) {
      av_frame_free(&frame);
    }
  }
};

struct AvCodecCtxDeleter {
  void operator()(AVCodecContext* ctx) const noexcept {
    if (ctx != nullptr) {
      avcodec_free_context(&ctx);
    }
  }
};

struct AvBsfDeleter {
  void operator()(AVBSFContext* ctx) const noexcept {
    if (ctx != nullptr) {
      av_bsf_free(&ctx);
    }
  }
};

struct SwrDeleter {
  void operator()(SwrContext* ctx) const noexcept {
    if (ctx != nullptr) {
      swr_free(&ctx);
    }
  }
};

struct AvAudioFifoDeleter {
  void operator()(AVAudioFifo* fifo) const noexcept {
    if (fifo != nullptr) {
      av_audio_fifo_free(fifo);
    }
  }
};

using ScopedInputCtx = std::unique_ptr<AVFormatContext, AvFormatInputDeleter>;
using ScopedOutputCtx = std::unique_ptr<AVFormatContext, AvFormatOutputDeleter>;
using ScopedAvIoCtx = std::unique_ptr<AVIOContext, AvIoCtxDeleter>;
using ScopedPacket = std::unique_ptr<AVPacket, AvPacketDeleter>;
using ScopedFrame = std::unique_ptr<AVFrame, AvFrameDeleter>;
using ScopedCodecCtx = std::unique_ptr<AVCodecContext, AvCodecCtxDeleter>;
using ScopedBsfCtx = std::unique_ptr<AVBSFContext, AvBsfDeleter>;
using ScopedSwrCtx = std::unique_ptr<SwrContext, SwrDeleter>;
using ScopedAudioFifo = std::unique_ptr<AVAudioFifo, AvAudioFifoDeleter>;

class TempFileGuard {
 public:
  explicit TempFileGuard(std::string temp_path) : temp_path_(std::move(temp_path)) {}
  ~TempFileGuard() noexcept {
    if (!committed_ && !temp_path_.empty()) {
      ::unlink(temp_path_.c_str());
    }
  }
  TempFileGuard(const TempFileGuard&) = delete;
  TempFileGuard& operator=(const TempFileGuard&) = delete;

  const std::string& path() const noexcept { return temp_path_; }

  int CommitTo(const std::string& final_path) noexcept {
    if (::rename(temp_path_.c_str(), final_path.c_str()) != 0) {
      return -errno;
    }
    committed_ = true;
    return 0;
  }

 private:
  std::string temp_path_;
  bool committed_ = false;
};

class ScopedFd {
 public:
  explicit ScopedFd(int fd = -1) noexcept : fd_(fd) {}
  ~ScopedFd() noexcept { Reset(); }
  ScopedFd(const ScopedFd&) = delete;
  ScopedFd& operator=(const ScopedFd&) = delete;
  int get() const noexcept { return fd_; }
  bool valid() const noexcept { return fd_ >= 0; }
  void Reset(int new_fd = -1) noexcept {
    if (fd_ >= 0) {
      ::close(fd_);
    }
    fd_ = new_fd;
  }

 private:
  int fd_ = -1;
};

// ============================================================================
// Cancellation & Progress Context
// ============================================================================

struct OperationControl {
  OfaFfmpegProgressFn progress_cb = nullptr;
  OfaFfmpegCancelCheckFn cancel_cb = nullptr;
  void* user_data = nullptr;
  std::atomic<bool> aborted{false};
  int64_t total_duration_us = 0;
  int64_t last_progress_emit_ms = 0;

  bool IsCancelled() noexcept {
    if (aborted.load(std::memory_order_relaxed)) {
      return true;
    }
    if (cancel_cb != nullptr && cancel_cb(user_data) != 0) {
      aborted.store(true, std::memory_order_relaxed);
      return true;
    }
    return false;
  }

  void EmitProgress(int64_t muxed_us, bool force = false) noexcept {
    if (progress_cb == nullptr) return;
    const int64_t now = NowMs();
    if (!force && (now - last_progress_emit_ms) < kProgressThrottleMs) {
      return;
    }
    last_progress_emit_ms = now;
    const int64_t safe_muxed = std::max<int64_t>(0, muxed_us);
    double fraction = 0.0;
    if (force) {
      fraction = 1.0;
    } else if (total_duration_us > 0) {
      fraction = std::clamp(
          static_cast<double>(safe_muxed) / static_cast<double>(total_duration_us),
          0.0,
          0.999);
    }
    progress_cb(user_data, fraction, safe_muxed, std::max<int64_t>(0, total_duration_us));
  }
};

int AvioInterruptCallback(void* opaque) {
  auto* ctrl = static_cast<OperationControl*>(opaque);
  if (ctrl == nullptr) return 0;
  return ctrl->IsCancelled() ? 1 : 0;
}

// ============================================================================
// JNI Scoped Helpers
// ============================================================================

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

// ============================================================================
// Input Opening & Bitstream Filter Helpers
// ============================================================================

int64_t StreamDurationUs(const AVFormatContext* fmt_ctx, const AVStream* stream) noexcept {
  if (stream != nullptr && stream->duration != AV_NOPTS_VALUE && stream->duration > 0 &&
      stream->time_base.num > 0 && stream->time_base.den > 0) {
    return av_rescale_q(stream->duration, stream->time_base, AV_TIME_BASE_Q);
  }
  if (fmt_ctx != nullptr && fmt_ctx->duration != AV_NOPTS_VALUE && fmt_ctx->duration > 0) {
    return av_rescale_q(fmt_ctx->duration, AV_TIME_BASE_Q, AV_TIME_BASE_Q);
  }
  return 0;
}

ScopedInputCtx OpenInputWithInterrupt(const char* path,
                                      OperationControl* ctrl,
                                      int& out_err,
                                      std::string& out_msg) {
  AVFormatContext* raw = avformat_alloc_context();
  if (raw == nullptr) {
    out_err = -ENOMEM;
    out_msg = "Failed to allocate AVFormatContext";
    return nullptr;
  }
  if (ctrl != nullptr) {
    raw->interrupt_callback.callback = &AvioInterruptCallback;
    raw->interrupt_callback.opaque = ctrl;
  }
  raw->probesize = std::max<int64_t>(raw->probesize, static_cast<int64_t>(GetDynamicIoBufferSize()));

  out_err = avformat_open_input(&raw, path, nullptr, nullptr);
  if (out_err < 0 || raw == nullptr) {
    out_msg = "avformat_open_input failed: " + AvErrStr(out_err);
    return nullptr;
  }
  ScopedInputCtx ctx(raw);
  out_err = avformat_find_stream_info(ctx.get(), nullptr);
  if (out_err < 0) {
    out_msg = "avformat_find_stream_info failed: " + AvErrStr(out_err);
    return nullptr;
  }
  return ctx;
}

ScopedBsfCtx MaybeCreateAacAdtsToAscBsf(const AVFormatContext* in_ctx,
                                        const AVStream* in_stream,
                                        std::string_view out_fmt_name) {
  if (!(IsIsobmffFormat(out_fmt_name) || IsMatroskaFamily(out_fmt_name))) {
    return nullptr;
  }
  if (in_stream == nullptr || in_stream->codecpar == nullptr ||
      in_stream->codecpar->codec_id != AV_CODEC_ID_AAC) {
    return nullptr;
  }

  const std::string_view in_name =
      (in_ctx != nullptr && in_ctx->iformat != nullptr && in_ctx->iformat->name != nullptr)
          ? std::string_view(in_ctx->iformat->name)
          : std::string_view();
  const bool adts_source =
      in_stream->codecpar->extradata_size == 0 ||
      in_name.find("mpegts") != std::string_view::npos ||
      in_name.find("aac") != std::string_view::npos ||
      in_name.find("flv") != std::string_view::npos;
  if (!adts_source) {
    return nullptr;
  }

  const AVBitStreamFilter* bsf = av_bsf_get_by_name("aac_adtstoasc");
  if (bsf == nullptr) {
    return nullptr;
  }
  AVBSFContext* raw = nullptr;
  if (av_bsf_alloc(bsf, &raw) < 0 || raw == nullptr) {
    return nullptr;
  }
  ScopedBsfCtx bsf_ctx(raw);
  if (avcodec_parameters_copy(bsf_ctx->par_in, in_stream->codecpar) < 0) {
    return nullptr;
  }
  bsf_ctx->time_base_in = in_stream->time_base;
  if (av_bsf_init(bsf_ctx.get()) < 0) {
    return nullptr;
  }
  return bsf_ctx;
}

ScopedOutputCtx AllocOutputContext(const std::string& temp_path,
                                   const char* fmt_name,
                                   OperationControl* ctrl,
                                   int& out_err,
                                   std::string& out_msg) {
  AVFormatContext* raw = nullptr;
  out_err = avformat_alloc_output_context2(&raw, nullptr, fmt_name, temp_path.c_str());
  if (out_err < 0 || raw == nullptr) {
    out_msg = "avformat_alloc_output_context2 failed: " + AvErrStr(out_err);
    return nullptr;
  }
  ScopedOutputCtx ctx(raw);
  if (IsIsobmffFormat(fmt_name)) {
    // Enables Opus/VP9/AV1 inside MP4 cleanly on FFmpeg 8.1.
    ctx->strict_std_compliance = FF_COMPLIANCE_EXPERIMENTAL;
  }
  if (ctrl != nullptr) {
    ctx->interrupt_callback.callback = &AvioInterruptCallback;
    ctx->interrupt_callback.opaque = ctrl;
  }
  return ctx;
}

int OpenOutputAndWriteHeader(AVFormatContext* out_ctx,
                             const std::string& temp_path,
                             std::string_view fmt_name,
                             bool enable_faststart,
                             OperationControl* ctrl,
                             std::string& out_msg) {
  AVIOInterruptCB* intr_ptr = (ctrl != nullptr) ? &out_ctx->interrupt_callback : nullptr;
  if (!(out_ctx->oformat->flags & AVFMT_NOFILE)) {
    const int open_rc = avio_open2(&out_ctx->pb,
                                   temp_path.c_str(),
                                   AVIO_FLAG_WRITE,
                                   intr_ptr,
                                   nullptr);
    if (open_rc < 0) {
      out_msg = "avio_open2 failed: " + AvErrStr(open_rc);
      return open_rc;
    }
  }

  AVDictionary* raw_opts = nullptr;
  if (IsIsobmffFormat(fmt_name)) {
    av_dict_set(&raw_opts, "strict", "experimental", 0);
    av_dict_set(&raw_opts, "use_editlist", "1", 0);
    if (enable_faststart) {
      av_dict_set(&raw_opts, "movflags", "+faststart", 0);
    }
  }

  const int hdr_rc = avformat_write_header(out_ctx, &raw_opts);
  if (raw_opts != nullptr) {
    av_dict_free(&raw_opts);
  }
  if (hdr_rc < 0) {
    out_msg = "avformat_write_header failed: " + AvErrStr(hdr_rc);
    return hdr_rc;
  }
  return 0;
}

// ============================================================================
// Per-Stream Timestamp Normalizer & Packet Pump (O(1) RAM)
// ============================================================================

struct StreamNormalizer {
  bool origin_initialized = false;
  int64_t origin_dts_in = 0;
  int64_t last_dts_out = AV_NOPTS_VALUE;
  int64_t last_pts_out = AV_NOPTS_VALUE;
  int64_t last_duration_out = 0;
  int64_t segment_offset_out = 0;
  uint32_t packets_written = 0;

  void Normalize(AVPacket* pkt, AVRational in_tb, AVRational out_tb, int out_stream_index) noexcept {
    if (pkt->dts == AV_NOPTS_VALUE && pkt->pts != AV_NOPTS_VALUE) {
      pkt->dts = pkt->pts;
    } else if (pkt->pts == AV_NOPTS_VALUE && pkt->dts != AV_NOPTS_VALUE) {
      pkt->pts = pkt->dts;
    }

    if (pkt->dts != AV_NOPTS_VALUE) {
      if (!origin_initialized) {
        origin_initialized = true;
        origin_dts_in = pkt->dts;
      }
      // Shift stream start near zero to prevent negative DTS from DASH edit-lists/priming.
      pkt->dts -= origin_dts_in;
      if (pkt->pts != AV_NOPTS_VALUE) {
        pkt->pts -= origin_dts_in;
      }
    } else if (pkt->pts != AV_NOPTS_VALUE && !origin_initialized) {
      origin_initialized = true;
      origin_dts_in = pkt->pts;
      pkt->pts = 0;
      pkt->dts = 0;
    }

    av_packet_rescale_ts(pkt, in_tb, out_tb);
    if (pkt->dts != AV_NOPTS_VALUE) {
      pkt->dts += segment_offset_out;
    }
    if (pkt->pts != AV_NOPTS_VALUE) {
      pkt->pts += segment_offset_out;
    }

    if (pkt->dts != AV_NOPTS_VALUE) {
      if (last_dts_out != AV_NOPTS_VALUE && pkt->dts <= last_dts_out) {
        pkt->dts = last_dts_out + 1;
      }
      last_dts_out = pkt->dts;
    } else if (last_dts_out != AV_NOPTS_VALUE) {
      pkt->dts = last_dts_out + std::max<int64_t>(1, last_duration_out);
      last_dts_out = pkt->dts;
    } else {
      pkt->dts = segment_offset_out;
      last_dts_out = pkt->dts;
    }

    if (pkt->pts == AV_NOPTS_VALUE || pkt->pts < pkt->dts) {
      pkt->pts = pkt->dts;
    }
    if (pkt->pts > last_pts_out || last_pts_out == AV_NOPTS_VALUE) {
      last_pts_out = pkt->pts;
    }
    if (pkt->duration > 0) {
      last_duration_out = pkt->duration;
    }

    pkt->stream_index = out_stream_index;
    pkt->pos = -1;
  }

  void AdvanceSegmentBoundary() noexcept {
    if (last_dts_out != AV_NOPTS_VALUE) {
      segment_offset_out = last_dts_out + std::max<int64_t>(1, last_duration_out);
    }
    origin_initialized = false;
    origin_dts_in = 0;
  }

  int64_t CurrentDurationUs(AVRational out_tb) const noexcept {
    if (last_pts_out == AV_NOPTS_VALUE || last_pts_out <= 0) {
      return 0;
    }
    return av_rescale_q(last_pts_out + std::max<int64_t>(0, last_duration_out),
                        out_tb,
                        AV_TIME_BASE_Q);
  }
};

struct SingleStreamPump {
  AVFormatContext* in_ctx = nullptr;
  AVStream* in_stream = nullptr;
  AVStream* out_stream = nullptr;
  AVBSFContext* bsf_ctx = nullptr;
  ScopedPacket pkt;
  StreamNormalizer norm;
  bool has_pkt = false;
  bool eof = false;
  bool bsf_draining = false;

  bool Prime(OperationControl* ctrl, int& out_err, std::string& out_msg) {
    if (has_pkt || eof) {
      return has_pkt;
    }
    while (true) {
      if (ctrl != nullptr && ctrl->IsCancelled()) {
        out_err = AVERROR_EXIT;
        out_msg = "Cancelled";
        return false;
      }

      if (bsf_ctx != nullptr) {
        const int r = av_bsf_receive_packet(bsf_ctx, pkt.get());
        if (r == 0) {
          norm.Normalize(pkt.get(), bsf_ctx->time_base_out, out_stream->time_base, out_stream->index);
          has_pkt = true;
          return true;
        }
        if (r == AVERROR_EOF) {
          eof = true;
          return false;
        }
        if (r != AVERROR(EAGAIN)) {
          out_err = r;
          out_msg = "av_bsf_receive_packet failed: " + AvErrStr(r);
          eof = true;
          return false;
        }
        if (bsf_draining) {
          eof = true;
          return false;
        }
      }

      av_packet_unref(pkt.get());
      const int rr = av_read_frame(in_ctx, pkt.get());
      if (rr < 0) {
        if (ctrl != nullptr && ctrl->IsCancelled()) {
          out_err = AVERROR_EXIT;
          out_msg = "Cancelled";
          return false;
        }
        if (rr == AVERROR_EOF && bsf_ctx != nullptr && !bsf_draining) {
          bsf_draining = true;
          av_bsf_send_packet(bsf_ctx, nullptr);
          continue;
        }
        if (rr != AVERROR_EOF) {
          out_err = rr;
          out_msg = "av_read_frame failed: " + AvErrStr(rr);
        }
        eof = true;
        return false;
      }
      if (pkt->stream_index != in_stream->index) {
        av_packet_unref(pkt.get());
        continue;
      }
      if (bsf_ctx != nullptr) {
        const int sr = av_bsf_send_packet(bsf_ctx, pkt.get());
        av_packet_unref(pkt.get());
        if (sr < 0) {
          out_err = sr;
          out_msg = "av_bsf_send_packet failed: " + AvErrStr(sr);
          eof = true;
          return false;
        }
        continue;
      }
      norm.Normalize(pkt.get(), in_stream->time_base, out_stream->time_base, out_stream->index);
      has_pkt = true;
      return true;
    }
  }

  int WriteCurrent(AVFormatContext* out_ctx, int64_t& out_written_us) {
    if (!has_pkt) return 0;
    if (pkt->dts != AV_NOPTS_VALUE) {
      out_written_us = std::max<int64_t>(
          out_written_us, av_rescale_q(pkt->dts, out_stream->time_base, AV_TIME_BASE_Q));
    }
    const int rc = av_interleaved_write_frame(out_ctx, pkt.get());
    av_packet_unref(pkt.get());
    has_pkt = false;
    if (rc >= 0) {
      norm.packets_written++;
    }
    return rc;
  }
};

// ============================================================================
// Multi-Segment Virtual Reader for fMP4 Init + Media Segments (No Temp File)
// ============================================================================

struct VirtualConcatReader {
  std::vector<std::string> files;
  std::vector<int64_t> sizes;
  std::vector<int64_t> offsets;
  int64_t total_size = 0;
  int64_t cursor = 0;
  size_t current_idx = 0;
  ScopedFd current_fd;
  OperationControl* ctrl = nullptr;

  bool Init(const std::string& init_path,
            const char* const* segment_paths,
            size_t segment_count,
            OperationControl* control) {
    ctrl = control;
    files.reserve(segment_count + (init_path.empty() ? 0 : 1));
    if (!init_path.empty()) {
      files.push_back(init_path);
    }
    for (size_t i = 0; i < segment_count; ++i) {
      if (segment_paths[i] != nullptr && segment_paths[i][0] != '\0') {
        files.emplace_back(segment_paths[i]);
      }
    }
    if (files.empty()) return false;

    sizes.reserve(files.size());
    offsets.reserve(files.size());
    total_size = 0;
    for (const auto& f : files) {
      const int64_t sz = QueryFileSizeBytes(f);
      if (sz <= 0) return false;
      offsets.push_back(total_size);
      sizes.push_back(sz);
      total_size += sz;
    }
    return OpenIndex(0, 0);
  }

  bool OpenIndex(size_t idx, int64_t rel_offset) noexcept {
    if (idx >= files.size()) {
      current_fd.Reset(-1);
      return false;
    }
    if (!current_fd.valid() || current_idx != idx) {
      const int fd = ::open(files[idx].c_str(), O_RDONLY);
      if (fd < 0) return false;
      current_fd.Reset(fd);
      current_idx = idx;
    }
    return ::lseek(current_fd.get(), static_cast<off_t>(rel_offset), SEEK_SET) >= 0;
  }

  static int ReadPacket(void* opaque, uint8_t* buf, int buf_size) noexcept {
    auto* self = static_cast<VirtualConcatReader*>(opaque);
    if (self == nullptr || buf == nullptr || buf_size <= 0) return AVERROR(EINVAL);
    if (self->ctrl != nullptr && self->ctrl->IsCancelled()) return AVERROR_EXIT;
    if (self->cursor >= self->total_size) return AVERROR_EOF;

    int total_read = 0;
    while (total_read < buf_size && self->cursor < self->total_size) {
      if (self->ctrl != nullptr && self->ctrl->IsCancelled()) return AVERROR_EXIT;
      while (self->current_idx < self->files.size() &&
             self->cursor >= self->offsets[self->current_idx] + self->sizes[self->current_idx]) {
        if (!self->OpenIndex(self->current_idx + 1, 0)) {
          return total_read > 0 ? total_read : AVERROR_EOF;
        }
      }
      const int64_t local_off = self->cursor - self->offsets[self->current_idx];
      const int64_t avail = self->sizes[self->current_idx] - local_off;
      const size_t to_read = static_cast<size_t>(
          std::min<int64_t>(avail, static_cast<int64_t>(buf_size - total_read)));
      const ssize_t n = ::read(self->current_fd.get(), buf + total_read, to_read);
      if (n < 0) {
        if (errno == EINTR) continue;
        return total_read > 0 ? total_read : AVERROR(errno);
      }
      if (n == 0) {
        if (self->current_idx + 1 >= self->files.size()) break;
        if (!self->OpenIndex(self->current_idx + 1, 0)) break;
        continue;
      }
      total_read += static_cast<int>(n);
      self->cursor += n;
    }
    return total_read > 0 ? total_read : AVERROR_EOF;
  }

  static int64_t Seek(void* opaque, int64_t offset, int whence) noexcept {
    auto* self = static_cast<VirtualConcatReader*>(opaque);
    if (self == nullptr) return AVERROR(EINVAL);
    if (whence == AVSEEK_SIZE) {
      return self->total_size;
    }
    int64_t target = 0;
    switch (whence & ~AVSEEK_FORCE) {
      case SEEK_SET:
        target = offset;
        break;
      case SEEK_CUR:
        target = self->cursor + offset;
        break;
      case SEEK_END:
        target = self->total_size + offset;
        break;
      default:
        return AVERROR(EINVAL);
    }
    if (target < 0 || target > self->total_size) {
      return AVERROR(EINVAL);
    }
    self->cursor = target;
    if (target == self->total_size) {
      return target;
    }
    auto it = std::upper_bound(self->offsets.begin(), self->offsets.end(), target);
    const size_t idx = static_cast<size_t>(
        std::max<ptrdiff_t>(0, std::distance(self->offsets.begin(), it) - 1));
    if (!self->OpenIndex(idx, target - self->offsets[idx])) {
      return AVERROR(EIO);
    }
    return target;
  }
};

// ============================================================================
// JSON Escaping Helper for Probe Output
// ============================================================================

void AppendJsonEscaped(std::string& out, std::string_view value) {
  out.push_back('"');
  for (unsigned char c : value) {
    switch (c) {
      case '"':
        out += "\\\"";
        break;
      case '\\':
        out += "\\\\";
        break;
      case '\b':
        out += "\\b";
        break;
      case '\f':
        out += "\\f";
        break;
      case '\n':
        out += "\\n";
        break;
      case '\r':
        out += "\\r";
        break;
      case '\t':
        out += "\\t";
        break;
      default:
        if (c < 0x20) {
          char hex[8] = {};
          std::snprintf(hex, sizeof(hex), "\\u%04x", static_cast<unsigned int>(c));
          out += hex;
        } else {
          out.push_back(static_cast<char>(c));
        }
        break;
    }
  }
  out.push_back('"');
}

// ============================================================================
// Core Remux Helper for Single Input -> Output (used by remux_file & fMP4 concat)
// ============================================================================

int32_t RemuxInputContext(AVFormatContext* in_ctx,
                          const std::string& output_path,
                          bool enable_faststart,
                          const char* path_mode,
                          OperationControl& ctrl,
                          int64_t start_ms,
                          OfaFfmpegResult* out_result) {
  const char* fmt_name = ResolveOutputFormatName(output_path);
  std::string err_msg;
  int err = 0;

  TempFileGuard tmp_guard(MakeAtomicTempPath(output_path));
  ScopedOutputCtx out_ctx = AllocOutputContext(tmp_guard.path(), fmt_name, &ctrl, err, err_msg);
  if (!out_ctx) {
    return FinishResult(out_result, err < 0 ? err : -EINVAL, start_ms, path_mode, err_msg);
  }

  std::vector<int> stream_map(in_ctx->nb_streams, -1);
  std::vector<StreamNormalizer> norms(in_ctx->nb_streams);
  std::vector<ScopedBsfCtx> bsfs(in_ctx->nb_streams);
  std::vector<int> is_video(in_ctx->nb_streams, 0);
  std::vector<int> is_audio(in_ctx->nb_streams, 0);

  int mapped_count = 0;
  int64_t total_dur_us = 0;
  for (unsigned int i = 0; i < in_ctx->nb_streams; ++i) {
    AVStream* in_st = in_ctx->streams[i];
    if (in_st == nullptr || in_st->codecpar == nullptr) continue;
    const AVMediaType mt = in_st->codecpar->codec_type;
    if (mt != AVMEDIA_TYPE_VIDEO && mt != AVMEDIA_TYPE_AUDIO) continue;
    if (mt == AVMEDIA_TYPE_VIDEO && (in_st->disposition & AV_DISPOSITION_ATTACHED_PIC)) continue;

    AVStream* out_st = avformat_new_stream(out_ctx.get(), nullptr);
    if (out_st == nullptr) {
      return FinishResult(out_result, -ENOMEM, start_ms, path_mode, "avformat_new_stream failed");
    }
    err = avcodec_parameters_copy(out_st->codecpar, in_st->codecpar);
    if (err < 0) {
      return FinishResult(out_result, err, start_ms, path_mode,
                          "avcodec_parameters_copy failed: " + AvErrStr(err));
    }
    out_st->codecpar->codec_tag = 0;
    out_st->time_base = in_st->time_base;
    if (mt == AVMEDIA_TYPE_VIDEO) {
      out_st->avg_frame_rate = in_st->avg_frame_rate;
      out_st->sample_aspect_ratio = in_st->sample_aspect_ratio;
      is_video[i] = 1;
    } else {
      is_audio[i] = 1;
      bsfs[i] = MaybeCreateAacAdtsToAscBsf(in_ctx, in_st, fmt_name);
      if (bsfs[i] != nullptr) {
        err = avcodec_parameters_copy(out_st->codecpar, bsfs[i]->par_out);
        if (err < 0) {
          return FinishResult(out_result, err, start_ms, path_mode,
                              "BSF codecpar copy failed: " + AvErrStr(err));
        }
        out_st->codecpar->codec_tag = 0;
      }
    }
    av_dict_copy(&out_st->metadata, in_st->metadata, 0);
    stream_map[i] = out_st->index;
    mapped_count++;
    total_dur_us = std::max(total_dur_us, StreamDurationUs(in_ctx, in_st));
  }

  if (mapped_count == 0) {
    return FinishResult(out_result, AVERROR_STREAM_NOT_FOUND, start_ms, path_mode,
                        "No video or audio streams found");
  }

  ctrl.total_duration_us = total_dur_us;
  av_dict_copy(&out_ctx->metadata, in_ctx->metadata, AV_DICT_DONT_OVERWRITE);

  err = OpenOutputAndWriteHeader(out_ctx.get(), tmp_guard.path(), fmt_name,
                                 enable_faststart, &ctrl, err_msg);
  if (err < 0) {
    return FinishResult(out_result, err, start_ms, path_mode, err_msg);
  }

  ScopedPacket pkt(av_packet_alloc());
  ScopedPacket bsf_pkt(av_packet_alloc());
  if (!pkt || !bsf_pkt) {
    return FinishResult(out_result, -ENOMEM, start_ms, path_mode, "av_packet_alloc failed");
  }

  int64_t muxed_us = 0;
  auto write_normalized = [&](AVPacket* p, unsigned int src_idx, AVRational in_tb) -> int {
    const int dst_idx = stream_map[src_idx];
    AVStream* out_st = out_ctx->streams[dst_idx];
    norms[src_idx].Normalize(p, in_tb, out_st->time_base, dst_idx);
    if (p->dts != AV_NOPTS_VALUE) {
      muxed_us = std::max(muxed_us, av_rescale_q(p->dts, out_st->time_base, AV_TIME_BASE_Q));
    }
    const int wr = av_interleaved_write_frame(out_ctx.get(), p);
    av_packet_unref(p);
    if (wr >= 0) {
      norms[src_idx].packets_written++;
      ctrl.EmitProgress(muxed_us, false);
    }
    return wr;
  };

  while (true) {
    if (ctrl.IsCancelled()) {
      return FinishResult(out_result, AVERROR_EXIT, start_ms, path_mode, "Cancelled");
    }
    const int rr = av_read_frame(in_ctx, pkt.get());
    if (rr == AVERROR_EOF) break;
    if (rr < 0) {
      if (ctrl.IsCancelled()) {
        return FinishResult(out_result, AVERROR_EXIT, start_ms, path_mode, "Cancelled");
      }
      return FinishResult(out_result, rr, start_ms, path_mode,
                          "av_read_frame failed: " + AvErrStr(rr));
    }
    const unsigned int idx = static_cast<unsigned int>(pkt->stream_index);
    if (idx >= stream_map.size() || stream_map[idx] < 0) {
      av_packet_unref(pkt.get());
      continue;
    }
    if (bsfs[idx] != nullptr) {
      int sr = av_bsf_send_packet(bsfs[idx].get(), pkt.get());
      av_packet_unref(pkt.get());
      if (sr < 0) {
        return FinishResult(out_result, sr, start_ms, path_mode,
                            "av_bsf_send_packet failed: " + AvErrStr(sr));
      }
      while (true) {
        const int br = av_bsf_receive_packet(bsfs[idx].get(), bsf_pkt.get());
        if (br == AVERROR(EAGAIN) || br == AVERROR_EOF) break;
        if (br < 0) {
          return FinishResult(out_result, br, start_ms, path_mode,
                              "av_bsf_receive_packet failed: " + AvErrStr(br));
        }
        const int wr = write_normalized(bsf_pkt.get(), idx, bsfs[idx]->time_base_out);
        if (wr < 0) {
          return FinishResult(out_result, wr, start_ms, path_mode,
                              "av_interleaved_write_frame failed: " + AvErrStr(wr));
        }
      }
    } else {
      const int wr = write_normalized(pkt.get(), idx, in_ctx->streams[idx]->time_base);
      if (wr < 0) {
        return FinishResult(out_result, wr, start_ms, path_mode,
                            "av_interleaved_write_frame failed: " + AvErrStr(wr));
      }
    }
  }

  for (unsigned int i = 0; i < bsfs.size(); ++i) {
    if (bsfs[i] == nullptr) continue;
    av_bsf_send_packet(bsfs[i].get(), nullptr);
    while (av_bsf_receive_packet(bsfs[i].get(), bsf_pkt.get()) == 0) {
      const int wr = write_normalized(bsf_pkt.get(), i, bsfs[i]->time_base_out);
      if (wr < 0) {
        return FinishResult(out_result, wr, start_ms, path_mode,
                            "av_interleaved_write_frame failed: " + AvErrStr(wr));
      }
    }
  }

  err = av_write_trailer(out_ctx.get());
  if (err < 0) {
    return FinishResult(out_result, err, start_ms, path_mode,
                        "av_write_trailer failed: " + AvErrStr(err));
  }

  uint32_t v_pkts = 0;
  uint32_t a_pkts = 0;
  int64_t v_dur_us = 0;
  int64_t a_dur_us = 0;
  for (unsigned int i = 0; i < stream_map.size(); ++i) {
    if (stream_map[i] < 0) continue;
    AVRational out_tb = out_ctx->streams[stream_map[i]]->time_base;
    if (is_video[i]) {
      v_pkts += norms[i].packets_written;
      v_dur_us = std::max(v_dur_us, norms[i].CurrentDurationUs(out_tb));
    }
    if (is_audio[i]) {
      a_pkts += norms[i].packets_written;
      a_dur_us = std::max(a_dur_us, norms[i].CurrentDurationUs(out_tb));
    }
  }

  out_ctx.reset();
  const int commit_rc = tmp_guard.CommitTo(output_path);
  if (commit_rc < 0) {
    return FinishResult(out_result, commit_rc, start_ms, path_mode,
                        "Atomic rename failed: " + std::string(std::strerror(-commit_rc)));
  }

  const int64_t out_bytes = QueryFileSizeBytes(output_path);
  ctrl.EmitProgress(std::max({muxed_us, v_dur_us, a_dur_us}), true);
  return FinishResult(out_result, 0, start_ms, path_mode, "", out_bytes, v_dur_us, a_dur_us, v_pkts, a_pkts);
}

// ============================================================================
// Core Implementations
// ============================================================================

int32_t MuxAdaptiveImpl(const char* video_path,
                        const char* audio_path,
                        const char* output_path,
                        const char* title_utf8,
                        bool enable_faststart,
                        OfaFfmpegProgressFn progress_cb,
                        OfaFfmpegCancelCheckFn cancel_cb,
                        void* user_data,
                        OfaFfmpegResult* out_result) {
  const int64_t start_ms = NowMs();
  ResetResult(out_result);

  if (video_path == nullptr || video_path[0] == '\0' || audio_path == nullptr ||
      audio_path[0] == '\0' || output_path == nullptr || output_path[0] == '\0') {
    return FinishResult(out_result, -EINVAL, start_ms, "error", "Invalid null or empty path");
  }

  const char* fmt_name = ResolveOutputFormatName(output_path);
  const char* mode_label = enable_faststart && IsIsobmffFormat(fmt_name)
                               ? "stream-copy-faststart"
                               : "stream-copy";

  OperationControl ctrl;
  ctrl.progress_cb = progress_cb;
  ctrl.cancel_cb = cancel_cb;
  ctrl.user_data = user_data;

  int err = 0;
  std::string err_msg;
  ScopedInputCtx v_in = OpenInputWithInterrupt(video_path, &ctrl, err, err_msg);
  if (!v_in) return FinishResult(out_result, err < 0 ? err : -EIO, start_ms, mode_label, err_msg);

  ScopedInputCtx a_in = OpenInputWithInterrupt(audio_path, &ctrl, err, err_msg);
  if (!a_in) return FinishResult(out_result, err < 0 ? err : -EIO, start_ms, mode_label, err_msg);

  const int v_idx = av_find_best_stream(v_in.get(), AVMEDIA_TYPE_VIDEO, -1, -1, nullptr, 0);
  if (v_idx < 0) {
    return FinishResult(out_result, v_idx, start_ms, mode_label, "No video stream in video input");
  }
  const int a_idx = av_find_best_stream(a_in.get(), AVMEDIA_TYPE_AUDIO, -1, -1, nullptr, 0);
  if (a_idx < 0) {
    return FinishResult(out_result, a_idx, start_ms, mode_label, "No audio stream in audio input");
  }

  AVStream* v_src = v_in->streams[v_idx];
  AVStream* a_src = a_in->streams[a_idx];
  ctrl.total_duration_us = std::max(StreamDurationUs(v_in.get(), v_src),
                                    StreamDurationUs(a_in.get(), a_src));

  TempFileGuard tmp_guard(MakeAtomicTempPath(output_path));
  ScopedOutputCtx out_ctx = AllocOutputContext(tmp_guard.path(), fmt_name, &ctrl, err, err_msg);
  if (!out_ctx) {
    return FinishResult(out_result, err < 0 ? err : -EINVAL, start_ms, mode_label, err_msg);
  }

  AVStream* v_dst = avformat_new_stream(out_ctx.get(), nullptr);
  AVStream* a_dst = avformat_new_stream(out_ctx.get(), nullptr);
  if (v_dst == nullptr || a_dst == nullptr) {
    return FinishResult(out_result, -ENOMEM, start_ms, mode_label, "avformat_new_stream failed");
  }

  err = avcodec_parameters_copy(v_dst->codecpar, v_src->codecpar);
  if (err < 0) {
    return FinishResult(out_result, err, start_ms, mode_label,
                        "Video codecpar copy failed: " + AvErrStr(err));
  }
  v_dst->codecpar->codec_tag = 0;
  v_dst->time_base = v_src->time_base;
  v_dst->avg_frame_rate = v_src->avg_frame_rate;
  v_dst->sample_aspect_ratio = v_src->sample_aspect_ratio;
  av_dict_copy(&v_dst->metadata, v_src->metadata, 0);

  err = avcodec_parameters_copy(a_dst->codecpar, a_src->codecpar);
  if (err < 0) {
    return FinishResult(out_result, err, start_ms, mode_label,
                        "Audio codecpar copy failed: " + AvErrStr(err));
  }
  a_dst->codecpar->codec_tag = 0;
  a_dst->time_base = a_src->time_base;
  av_dict_copy(&a_dst->metadata, a_src->metadata, 0);

  ScopedBsfCtx a_bsf = MaybeCreateAacAdtsToAscBsf(a_in.get(), a_src, fmt_name);
  if (a_bsf != nullptr) {
    err = avcodec_parameters_copy(a_dst->codecpar, a_bsf->par_out);
    if (err < 0) {
      return FinishResult(out_result, err, start_ms, mode_label,
                          "Audio BSF codecpar copy failed: " + AvErrStr(err));
    }
    a_dst->codecpar->codec_tag = 0;
  }

  if (title_utf8 != nullptr && title_utf8[0] != '\0') {
    av_dict_set(&out_ctx->metadata, "title", title_utf8, 0);
  }

  err = OpenOutputAndWriteHeader(out_ctx.get(), tmp_guard.path(), fmt_name,
                                 enable_faststart, &ctrl, err_msg);
  if (err < 0) {
    return FinishResult(out_result, err, start_ms, mode_label, err_msg);
  }

  SingleStreamPump v_pump{
      .in_ctx = v_in.get(),
      .in_stream = v_src,
      .out_stream = v_dst,
      .bsf_ctx = nullptr,
      .pkt = ScopedPacket(av_packet_alloc()),
      .norm = {},
  };
  SingleStreamPump a_pump{
      .in_ctx = a_in.get(),
      .in_stream = a_src,
      .out_stream = a_dst,
      .bsf_ctx = a_bsf.get(),
      .pkt = ScopedPacket(av_packet_alloc()),
      .norm = {},
  };
  if (!v_pump.pkt || !a_pump.pkt) {
    return FinishResult(out_result, -ENOMEM, start_ms, mode_label, "av_packet_alloc failed");
  }

  int64_t muxed_us = 0;
  while (true) {
    if (ctrl.IsCancelled()) {
      return FinishResult(out_result, AVERROR_EXIT, start_ms, mode_label, "Cancelled");
    }

    int pump_err = 0;
    std::string pump_msg;
    const bool have_v = v_pump.Prime(&ctrl, pump_err, pump_msg);
    if (pump_err < 0) {
      return FinishResult(out_result, pump_err, start_ms, mode_label, pump_msg);
    }
    const bool have_a = a_pump.Prime(&ctrl, pump_err, pump_msg);
    if (pump_err < 0) {
      return FinishResult(out_result, pump_err, start_ms, mode_label, pump_msg);
    }
    if (!have_v && !have_a) {
      break;
    }

    int wr = 0;
    if (have_v && !have_a) {
      wr = v_pump.WriteCurrent(out_ctx.get(), muxed_us);
    } else if (!have_v && have_a) {
      wr = a_pump.WriteCurrent(out_ctx.get(), muxed_us);
    } else {
      const int cmp = av_compare_ts(v_pump.pkt->dts, v_dst->time_base,
                                    a_pump.pkt->dts, a_dst->time_base);
      if (cmp <= 0) {
        wr = v_pump.WriteCurrent(out_ctx.get(), muxed_us);
      } else {
        wr = a_pump.WriteCurrent(out_ctx.get(), muxed_us);
      }
    }
    if (wr < 0) {
      return FinishResult(out_result, wr, start_ms, mode_label,
                          "av_interleaved_write_frame failed: " + AvErrStr(wr));
    }
    ctrl.EmitProgress(muxed_us, false);
  }

  err = av_write_trailer(out_ctx.get());
  if (err < 0) {
    return FinishResult(out_result, err, start_ms, mode_label,
                        "av_write_trailer failed: " + AvErrStr(err));
  }

  const int64_t v_dur_us = v_pump.norm.CurrentDurationUs(v_dst->time_base);
  const int64_t a_dur_us = a_pump.norm.CurrentDurationUs(a_dst->time_base);
  const uint32_t v_pkts = v_pump.norm.packets_written;
  const uint32_t a_pkts = a_pump.norm.packets_written;

  out_ctx.reset();
  const int commit_rc = tmp_guard.CommitTo(output_path);
  if (commit_rc < 0) {
    return FinishResult(out_result, commit_rc, start_ms, mode_label,
                        "Atomic rename failed: " + std::string(std::strerror(-commit_rc)));
  }

  const int64_t out_bytes = QueryFileSizeBytes(output_path);
  const int64_t elapsed_ms = std::max<int64_t>(0, NowMs() - start_ms);
  ctrl.EmitProgress(std::max({muxed_us, v_dur_us, a_dur_us}), true);

  __android_log_print(
      ANDROID_LOG_INFO,
      kTag,
      "FFmpeg 8.1.4 mux complete (mode=%s, format=%s, vPkts=%u, aPkts=%u, "
      "videoDurationUs=%lld, audioDurationUs=%lld, outputBytes=%lld, page=%ld, elapsed=%lldms)",
      mode_label,
      fmt_name,
      v_pkts,
      a_pkts,
      static_cast<long long>(v_dur_us),
      static_cast<long long>(a_dur_us),
      static_cast<long long>(out_bytes),
      QueryPageSize(),
      static_cast<long long>(elapsed_ms));

  return FinishResult(out_result, 0, start_ms, mode_label, "",
                      out_bytes, v_dur_us, a_dur_us, v_pkts, a_pkts);
}

int32_t RemuxFileImpl(const char* input_path,
                      const char* output_path,
                      bool enable_faststart,
                      OfaFfmpegProgressFn progress_cb,
                      OfaFfmpegCancelCheckFn cancel_cb,
                      void* user_data,
                      OfaFfmpegResult* out_result) {
  const int64_t start_ms = NowMs();
  ResetResult(out_result);
  if (input_path == nullptr || input_path[0] == '\0' ||
      output_path == nullptr || output_path[0] == '\0') {
    return FinishResult(out_result, -EINVAL, start_ms, "error", "Invalid null or empty path");
  }

  const char* fmt_name = ResolveOutputFormatName(output_path);
  const char* mode_label = enable_faststart && IsIsobmffFormat(fmt_name)
                               ? "remux-faststart"
                               : "remux";

  OperationControl ctrl;
  ctrl.progress_cb = progress_cb;
  ctrl.cancel_cb = cancel_cb;
  ctrl.user_data = user_data;

  int err = 0;
  std::string err_msg;
  ScopedInputCtx in_ctx = OpenInputWithInterrupt(input_path, &ctrl, err, err_msg);
  if (!in_ctx) {
    return FinishResult(out_result, err < 0 ? err : -EIO, start_ms, mode_label, err_msg);
  }
  return RemuxInputContext(in_ctx.get(), output_path, enable_faststart, mode_label,
                           ctrl, start_ms, out_result);
}

int32_t ConcatRemuxImpl(const char* const* segment_paths,
                        size_t segment_count,
                        const char* init_segment_path,
                        const char* output_path,
                        bool enable_faststart,
                        OfaFfmpegProgressFn progress_cb,
                        OfaFfmpegCancelCheckFn cancel_cb,
                        void* user_data,
                        OfaFfmpegResult* out_result) {
  const int64_t start_ms = NowMs();
  ResetResult(out_result);
  if (segment_paths == nullptr || segment_count == 0 ||
      output_path == nullptr || output_path[0] == '\0') {
    return FinishResult(out_result, -EINVAL, start_ms, "error", "Invalid concat arguments");
  }

  OperationControl ctrl;
  ctrl.progress_cb = progress_cb;
  ctrl.cancel_cb = cancel_cb;
  ctrl.user_data = user_data;

  const std::string init_path = (init_segment_path != nullptr) ? std::string(init_segment_path) : std::string();

  // Mode A: fMP4/DASH concat with init segment via single-pass page-sized VirtualConcatReader.
  if (!init_path.empty()) {
    const char* mode_label = "concat-fmp4-faststart";
    VirtualConcatReader reader;
    if (!reader.Init(init_path, segment_paths, segment_count, &ctrl)) {
      return FinishResult(out_result, -ENOENT, start_ms, mode_label,
                          "Failed to initialize fMP4 init/segment reader");
    }

    const size_t io_buf_size = GetDynamicIoBufferSize();
    auto* io_buf = static_cast<uint8_t*>(av_malloc(io_buf_size));
    if (io_buf == nullptr) {
      return FinishResult(out_result, -ENOMEM, start_ms, mode_label, "av_malloc failed");
    }
    ScopedAvIoCtx avio(avio_alloc_context(io_buf,
                                          static_cast<int>(io_buf_size),
                                          0,
                                          &reader,
                                          &VirtualConcatReader::ReadPacket,
                                          nullptr,
                                          &VirtualConcatReader::Seek));
    if (!avio) {
      av_free(io_buf);
      return FinishResult(out_result, -ENOMEM, start_ms, mode_label, "avio_alloc_context failed");
    }

    AVFormatContext* raw_in = avformat_alloc_context();
    if (raw_in == nullptr) {
      return FinishResult(out_result, -ENOMEM, start_ms, mode_label, "avformat_alloc_context failed");
    }
    raw_in->pb = avio.get();
    raw_in->flags |= AVFMT_FLAG_CUSTOM_IO;
    raw_in->interrupt_callback.callback = &AvioInterruptCallback;
    raw_in->interrupt_callback.opaque = &ctrl;

    int err = avformat_open_input(&raw_in, nullptr, nullptr, nullptr);
    if (err < 0 || raw_in == nullptr) {
      return FinishResult(out_result, err < 0 ? err : -EIO, start_ms, mode_label,
                          "avformat_open_input(fMP4) failed: " + AvErrStr(err));
    }
    ScopedInputCtx in_ctx(raw_in);
    err = avformat_find_stream_info(in_ctx.get(), nullptr);
    if (err < 0) {
      return FinishResult(out_result, err, start_ms, mode_label,
                          "avformat_find_stream_info(fMP4) failed: " + AvErrStr(err));
    }
    return RemuxInputContext(in_ctx.get(), output_path, enable_faststart, mode_label,
                             ctrl, start_ms, out_result);
  }

  // Mode B: Standalone HLS segments (.ts / .aac / .mp4) joined sequentially with continuous DTS/PTS.
  const char* fmt_name = ResolveOutputFormatName(output_path);
  const char* mode_label = enable_faststart && IsIsobmffFormat(fmt_name)
                               ? "concat-hls-faststart"
                               : "concat-hls";

  TempFileGuard tmp_guard(MakeAtomicTempPath(output_path));
  ScopedOutputCtx out_ctx;
  std::vector<StreamNormalizer> out_norms;
  std::vector<int> out_is_video;
  std::vector<int> out_is_audio;
  std::vector<ScopedBsfCtx> out_bsfs;
  ScopedPacket pkt(av_packet_alloc());
  ScopedPacket bsf_pkt(av_packet_alloc());
  if (!pkt || !bsf_pkt) {
    return FinishResult(out_result, -ENOMEM, start_ms, mode_label, "av_packet_alloc failed");
  }

  int64_t muxed_us = 0;
  for (size_t seg_idx = 0; seg_idx < segment_count; ++seg_idx) {
    if (ctrl.IsCancelled()) {
      return FinishResult(out_result, AVERROR_EXIT, start_ms, mode_label, "Cancelled");
    }
    const char* seg_path = segment_paths[seg_idx];
    if (seg_path == nullptr || seg_path[0] == '\0') {
      continue;
    }

    int err = 0;
    std::string err_msg;
    ScopedInputCtx seg_ctx = OpenInputWithInterrupt(seg_path, &ctrl, err, err_msg);
    if (!seg_ctx) {
      return FinishResult(out_result, err < 0 ? err : -EIO, start_ms, mode_label, err_msg);
    }

    if (!out_ctx) {
      out_ctx = AllocOutputContext(tmp_guard.path(), fmt_name, &ctrl, err, err_msg);
      if (!out_ctx) {
        return FinishResult(out_result, err < 0 ? err : -EINVAL, start_ms, mode_label, err_msg);
      }

      for (unsigned int i = 0; i < seg_ctx->nb_streams; ++i) {
        AVStream* s = seg_ctx->streams[i];
        if (s == nullptr || s->codecpar == nullptr) continue;
        const AVMediaType mt = s->codecpar->codec_type;
        if (mt != AVMEDIA_TYPE_VIDEO && mt != AVMEDIA_TYPE_AUDIO) continue;
        if (mt == AVMEDIA_TYPE_VIDEO && (s->disposition & AV_DISPOSITION_ATTACHED_PIC)) continue;

        AVStream* dst = avformat_new_stream(out_ctx.get(), nullptr);
        if (dst == nullptr) {
          return FinishResult(out_result, -ENOMEM, start_ms, mode_label, "avformat_new_stream failed");
        }
        err = avcodec_parameters_copy(dst->codecpar, s->codecpar);
        if (err < 0) {
          return FinishResult(out_result, err, start_ms, mode_label,
                              "codecpar copy failed: " + AvErrStr(err));
        }
        dst->codecpar->codec_tag = 0;
        dst->time_base = s->time_base;
        if (mt == AVMEDIA_TYPE_VIDEO) {
          dst->avg_frame_rate = s->avg_frame_rate;
          out_is_video.push_back(1);
          out_is_audio.push_back(0);
          out_bsfs.emplace_back(nullptr);
        } else {
          out_is_video.push_back(0);
          out_is_audio.push_back(1);
          ScopedBsfCtx bsf = MaybeCreateAacAdtsToAscBsf(seg_ctx.get(), s, fmt_name);
          if (bsf != nullptr) {
            err = avcodec_parameters_copy(dst->codecpar, bsf->par_out);
            if (err < 0) {
              return FinishResult(out_result, err, start_ms, mode_label,
                                  "BSF codecpar copy failed: " + AvErrStr(err));
            }
            dst->codecpar->codec_tag = 0;
          }
          out_bsfs.push_back(std::move(bsf));
        }
        out_norms.emplace_back();
      }
      if (out_ctx->nb_streams == 0) {
        return FinishResult(out_result, AVERROR_STREAM_NOT_FOUND, start_ms, mode_label,
                            "No video/audio streams in first segment");
      }
      err = OpenOutputAndWriteHeader(out_ctx.get(), tmp_guard.path(), fmt_name,
                                     enable_faststart, &ctrl, err_msg);
      if (err < 0) {
        return FinishResult(out_result, err, start_ms, mode_label, err_msg);
      }
    }

    // Match this segment's video/audio streams by media type to output streams.
    std::vector<int> seg_to_out(seg_ctx->nb_streams, -1);
    int v_out_slot = -1;
    int a_out_slot = -1;
    for (unsigned int o = 0; o < out_ctx->nb_streams; ++o) {
      if (v_out_slot < 0 && out_is_video[o]) v_out_slot = static_cast<int>(o);
      if (a_out_slot < 0 && out_is_audio[o]) a_out_slot = static_cast<int>(o);
    }
    const int sv = av_find_best_stream(seg_ctx.get(), AVMEDIA_TYPE_VIDEO, -1, -1, nullptr, 0);
    const int sa = av_find_best_stream(seg_ctx.get(), AVMEDIA_TYPE_AUDIO, -1, -1, nullptr, 0);
    if (sv >= 0 && v_out_slot >= 0) seg_to_out[sv] = v_out_slot;
    if (sa >= 0 && a_out_slot >= 0) seg_to_out[sa] = a_out_slot;

    auto write_seg_pkt = [&](AVPacket* p, int dst_idx, AVRational in_tb) -> int {
      AVStream* out_st = out_ctx->streams[dst_idx];
      out_norms[dst_idx].Normalize(p, in_tb, out_st->time_base, dst_idx);
      if (p->dts != AV_NOPTS_VALUE) {
        muxed_us = std::max(muxed_us, av_rescale_q(p->dts, out_st->time_base, AV_TIME_BASE_Q));
      }
      const int wr = av_interleaved_write_frame(out_ctx.get(), p);
      av_packet_unref(p);
      if (wr >= 0) {
        out_norms[dst_idx].packets_written++;
      }
      return wr;
    };

    while (true) {
      if (ctrl.IsCancelled()) {
        return FinishResult(out_result, AVERROR_EXIT, start_ms, mode_label, "Cancelled");
      }
      const int rr = av_read_frame(seg_ctx.get(), pkt.get());
      if (rr == AVERROR_EOF) break;
      if (rr < 0) {
        return FinishResult(out_result, rr, start_ms, mode_label,
                            "Segment av_read_frame failed: " + AvErrStr(rr));
      }
      const unsigned int sidx = static_cast<unsigned int>(pkt->stream_index);
      if (sidx >= seg_to_out.size() || seg_to_out[sidx] < 0) {
        av_packet_unref(pkt.get());
        continue;
      }
      const int dst_idx = seg_to_out[sidx];
      AVStream* in_st = seg_ctx->streams[sidx];
      if (out_bsfs[dst_idx] != nullptr) {
        const int sr = av_bsf_send_packet(out_bsfs[dst_idx].get(), pkt.get());
        av_packet_unref(pkt.get());
        if (sr < 0) {
          return FinishResult(out_result, sr, start_ms, mode_label,
                              "BSF send failed: " + AvErrStr(sr));
        }
        while (av_bsf_receive_packet(out_bsfs[dst_idx].get(), bsf_pkt.get()) == 0) {
          const int wr = write_seg_pkt(bsf_pkt.get(), dst_idx, out_bsfs[dst_idx]->time_base_out);
          if (wr < 0) {
            return FinishResult(out_result, wr, start_ms, mode_label,
                                "av_interleaved_write_frame failed: " + AvErrStr(wr));
          }
        }
      } else {
        const int wr = write_seg_pkt(pkt.get(), dst_idx, in_st->time_base);
        if (wr < 0) {
          return FinishResult(out_result, wr, start_ms, mode_label,
                              "av_interleaved_write_frame failed: " + AvErrStr(wr));
        }
      }
    }

    for (auto& norm : out_norms) {
      norm.AdvanceSegmentBoundary();
    }
    if (progress_cb != nullptr) {
      const double frac = std::clamp(
          static_cast<double>(seg_idx + 1) / static_cast<double>(segment_count), 0.0, 0.999);
      progress_cb(user_data, frac, muxed_us, 0);
    }
  }

  if (!out_ctx) {
    return FinishResult(out_result, -EINVAL, start_ms, mode_label, "No valid segments provided");
  }

  for (unsigned int o = 0; o < out_bsfs.size(); ++o) {
    if (out_bsfs[o] == nullptr) continue;
    av_bsf_send_packet(out_bsfs[o].get(), nullptr);
    while (av_bsf_receive_packet(out_bsfs[o].get(), bsf_pkt.get()) == 0) {
      AVStream* out_st = out_ctx->streams[o];
      out_norms[o].Normalize(bsf_pkt.get(), out_bsfs[o]->time_base_out, out_st->time_base, static_cast<int>(o));
      const int wr = av_interleaved_write_frame(out_ctx.get(), bsf_pkt.get());
      av_packet_unref(bsf_pkt.get());
      if (wr < 0) {
        return FinishResult(out_result, wr, start_ms, mode_label,
                            "Final BSF write failed: " + AvErrStr(wr));
      }
      out_norms[o].packets_written++;
    }
  }

  const int tr = av_write_trailer(out_ctx.get());
  if (tr < 0) {
    return FinishResult(out_result, tr, start_ms, mode_label,
                        "av_write_trailer failed: " + AvErrStr(tr));
  }

  uint32_t v_pkts = 0;
  uint32_t a_pkts = 0;
  int64_t v_dur_us = 0;
  int64_t a_dur_us = 0;
  for (unsigned int o = 0; o < out_ctx->nb_streams; ++o) {
    if (out_is_video[o]) {
      v_pkts += out_norms[o].packets_written;
      v_dur_us = std::max(v_dur_us, out_norms[o].CurrentDurationUs(out_ctx->streams[o]->time_base));
    }
    if (out_is_audio[o]) {
      a_pkts += out_norms[o].packets_written;
      a_dur_us = std::max(a_dur_us, out_norms[o].CurrentDurationUs(out_ctx->streams[o]->time_base));
    }
  }

  out_ctx.reset();
  const int commit_rc = tmp_guard.CommitTo(output_path);
  if (commit_rc < 0) {
    return FinishResult(out_result, commit_rc, start_ms, mode_label,
                        "Atomic rename failed: " + std::string(std::strerror(-commit_rc)));
  }

  const int64_t out_bytes = QueryFileSizeBytes(output_path);
  ctrl.EmitProgress(std::max({muxed_us, v_dur_us, a_dur_us}), true);
  return FinishResult(out_result, 0, start_ms, mode_label, "",
                      out_bytes, v_dur_us, a_dur_us, v_pkts, a_pkts);
}

int32_t ExtractAudioImpl(const char* input_path,
                         const char* output_path,
                         const char* target_codec_or_copy,
                         int32_t bitrate_kbps,
                         OfaFfmpegProgressFn progress_cb,
                         OfaFfmpegCancelCheckFn cancel_cb,
                         void* user_data,
                         OfaFfmpegResult* out_result) {
  const int64_t start_ms = NowMs();
  ResetResult(out_result);
  if (input_path == nullptr || input_path[0] == '\0' ||
      output_path == nullptr || output_path[0] == '\0') {
    return FinishResult(out_result, -EINVAL, start_ms, "error", "Invalid null or empty path");
  }

  const std::string codec_req =
      target_codec_or_copy != nullptr ? LowerAscii(target_codec_or_copy) : std::string("copy");

  OperationControl ctrl;
  ctrl.progress_cb = progress_cb;
  ctrl.cancel_cb = cancel_cb;
  ctrl.user_data = user_data;

  int err = 0;
  std::string err_msg;
  ScopedInputCtx in_ctx = OpenInputWithInterrupt(input_path, &ctrl, err, err_msg);
  if (!in_ctx) {
    return FinishResult(out_result, err < 0 ? err : -EIO, start_ms, "audio-extract", err_msg);
  }

  const int a_idx = av_find_best_stream(in_ctx.get(), AVMEDIA_TYPE_AUDIO, -1, -1, nullptr, 0);
  if (a_idx < 0) {
    return FinishResult(out_result, a_idx, start_ms, "audio-extract", "No audio stream found");
  }
  AVStream* a_src = in_ctx->streams[a_idx];
  ctrl.total_duration_us = StreamDurationUs(in_ctx.get(), a_src);

  AVCodecID dst_codec_id = AV_CODEC_ID_AAC;
  if (codec_req == "flac") {
    dst_codec_id = AV_CODEC_ID_FLAC;
  } else if (codec_req == "pcm" || codec_req == "pcm_s16le" || codec_req == "wav") {
    dst_codec_id = AV_CODEC_ID_PCM_S16LE;
  }

  const bool stream_copy =
      codec_req.empty() || codec_req == "copy" || a_src->codecpar->codec_id == dst_codec_id;
  const char* fmt_name = ResolveOutputFormatName(output_path);
  const char* mode_label = stream_copy ? "audio-stream-copy" : "audio-transcode-swr";

  TempFileGuard tmp_guard(MakeAtomicTempPath(output_path));
  ScopedOutputCtx out_ctx = AllocOutputContext(tmp_guard.path(), fmt_name, &ctrl, err, err_msg);
  if (!out_ctx) {
    return FinishResult(out_result, err < 0 ? err : -EINVAL, start_ms, mode_label, err_msg);
  }

  AVStream* a_dst = avformat_new_stream(out_ctx.get(), nullptr);
  if (a_dst == nullptr) {
    return FinishResult(out_result, -ENOMEM, start_ms, mode_label, "avformat_new_stream failed");
  }

  if (stream_copy) {
    err = avcodec_parameters_copy(a_dst->codecpar, a_src->codecpar);
    if (err < 0) {
      return FinishResult(out_result, err, start_ms, mode_label,
                          "Audio codecpar copy failed: " + AvErrStr(err));
    }
    a_dst->codecpar->codec_tag = 0;
    a_dst->time_base = a_src->time_base;
    av_dict_copy(&a_dst->metadata, a_src->metadata, 0);

    ScopedBsfCtx bsf = MaybeCreateAacAdtsToAscBsf(in_ctx.get(), a_src, fmt_name);
    if (bsf != nullptr) {
      err = avcodec_parameters_copy(a_dst->codecpar, bsf->par_out);
      if (err < 0) {
        return FinishResult(out_result, err, start_ms, mode_label,
                            "BSF codecpar copy failed: " + AvErrStr(err));
      }
      a_dst->codecpar->codec_tag = 0;
    }

    err = OpenOutputAndWriteHeader(out_ctx.get(), tmp_guard.path(), fmt_name,
                                   IsIsobmffFormat(fmt_name), &ctrl, err_msg);
    if (err < 0) {
      return FinishResult(out_result, err, start_ms, mode_label, err_msg);
    }

    SingleStreamPump pump{
        .in_ctx = in_ctx.get(),
        .in_stream = a_src,
        .out_stream = a_dst,
        .bsf_ctx = bsf.get(),
        .pkt = ScopedPacket(av_packet_alloc()),
        .norm = {},
    };
    if (!pump.pkt) {
      return FinishResult(out_result, -ENOMEM, start_ms, mode_label, "av_packet_alloc failed");
    }

    int64_t muxed_us = 0;
    while (true) {
      int p_err = 0;
      std::string p_msg;
      if (!pump.Prime(&ctrl, p_err, p_msg)) {
        if (p_err < 0) return FinishResult(out_result, p_err, start_ms, mode_label, p_msg);
        break;
      }
      const int wr = pump.WriteCurrent(out_ctx.get(), muxed_us);
      if (wr < 0) {
        return FinishResult(out_result, wr, start_ms, mode_label,
                            "av_interleaved_write_frame failed: " + AvErrStr(wr));
      }
      ctrl.EmitProgress(muxed_us, false);
    }

    err = av_write_trailer(out_ctx.get());
    if (err < 0) {
      return FinishResult(out_result, err, start_ms, mode_label,
                          "av_write_trailer failed: " + AvErrStr(err));
    }
    const int64_t a_dur_us = pump.norm.CurrentDurationUs(a_dst->time_base);
    const uint32_t a_pkts = pump.norm.packets_written;
    out_ctx.reset();
    const int commit_rc = tmp_guard.CommitTo(output_path);
    if (commit_rc < 0) {
      return FinishResult(out_result, commit_rc, start_ms, mode_label,
                          "Atomic rename failed: " + std::string(std::strerror(-commit_rc)));
    }
    const int64_t out_bytes = QueryFileSizeBytes(output_path);
    ctrl.EmitProgress(a_dur_us, true);
    return FinishResult(out_result, 0, start_ms, mode_label, "", out_bytes, 0, a_dur_us, 0, a_pkts);
  }

  // Decode -> SwrContext (FFmpeg 8.1 AVChannelLayout) -> AVAudioFifo -> AAC/FLAC/PCM encode.
  const AVCodec* dec = avcodec_find_decoder(a_src->codecpar->codec_id);
  const AVCodec* enc = avcodec_find_encoder(dst_codec_id);
  if (dec == nullptr || enc == nullptr) {
    return FinishResult(out_result, AVERROR_DECODER_NOT_FOUND, start_ms, mode_label,
                        "Required audio decoder or encoder not built");
  }

  ScopedCodecCtx dec_ctx(avcodec_alloc_context3(dec));
  ScopedCodecCtx enc_ctx(avcodec_alloc_context3(enc));
  if (!dec_ctx || !enc_ctx) {
    return FinishResult(out_result, -ENOMEM, start_ms, mode_label, "avcodec_alloc_context3 failed");
  }
  err = avcodec_parameters_to_context(dec_ctx.get(), a_src->codecpar);
  if (err < 0) {
    return FinishResult(out_result, err, start_ms, mode_label,
                        "Decoder params failed: " + AvErrStr(err));
  }
  err = avcodec_open2(dec_ctx.get(), dec, nullptr);
  if (err < 0) {
    return FinishResult(out_result, err, start_ms, mode_label,
                        "Decoder open failed: " + AvErrStr(err));
  }

  enc_ctx->sample_rate = dec_ctx->sample_rate > 0 ? dec_ctx->sample_rate : 48000;
  if (dst_codec_id == AV_CODEC_ID_AAC) {
    enc_ctx->sample_fmt = AV_SAMPLE_FMT_FLTP;
    enc_ctx->bit_rate = static_cast<int64_t>(std::clamp(bitrate_kbps > 0 ? bitrate_kbps : 192, 64, 320)) * 1000;
  } else {
    enc_ctx->sample_fmt = AV_SAMPLE_FMT_S16;
  }
  if (dec_ctx->ch_layout.nb_channels <= 0) {
    av_channel_layout_default(&enc_ctx->ch_layout, 2);
  } else {
    err = av_channel_layout_copy(&enc_ctx->ch_layout, &dec_ctx->ch_layout);
    if (err < 0) {
      return FinishResult(out_result, err, start_ms, mode_label,
                          "av_channel_layout_copy failed: " + AvErrStr(err));
    }
  }
  if (out_ctx->oformat->flags & AVFMT_GLOBALHEADER) {
    enc_ctx->flags |= AV_CODEC_FLAG_GLOBAL_HEADER;
  }
  err = avcodec_open2(enc_ctx.get(), enc, nullptr);
  if (err < 0) {
    return FinishResult(out_result, err, start_ms, mode_label,
                        "Encoder open failed: " + AvErrStr(err));
  }
  err = avcodec_parameters_from_context(a_dst->codecpar, enc_ctx.get());
  if (err < 0) {
    return FinishResult(out_result, err, start_ms, mode_label,
                        "Encoder codecpar export failed: " + AvErrStr(err));
  }
  a_dst->time_base = AVRational{1, enc_ctx->sample_rate};

  SwrContext* raw_swr = nullptr;
  err = swr_alloc_set_opts2(&raw_swr,
                            &enc_ctx->ch_layout, enc_ctx->sample_fmt, enc_ctx->sample_rate,
                            &dec_ctx->ch_layout, dec_ctx->sample_fmt, dec_ctx->sample_rate,
                            0, nullptr);
  if (err < 0 || raw_swr == nullptr) {
    return FinishResult(out_result, err < 0 ? err : -ENOMEM, start_ms, mode_label,
                        "swr_alloc_set_opts2 failed");
  }
  ScopedSwrCtx swr(raw_swr);
  err = swr_init(swr.get());
  if (err < 0) {
    return FinishResult(out_result, err, start_ms, mode_label,
                        "swr_init failed: " + AvErrStr(err));
  }

  const int enc_frame_size = (enc_ctx->frame_size > 0) ? enc_ctx->frame_size : 1024;
  ScopedAudioFifo fifo(av_audio_fifo_alloc(enc_ctx->sample_fmt,
                                           enc_ctx->ch_layout.nb_channels,
                                           enc_frame_size * 4));
  if (!fifo) {
    return FinishResult(out_result, -ENOMEM, start_ms, mode_label, "av_audio_fifo_alloc failed");
  }

  err = OpenOutputAndWriteHeader(out_ctx.get(), tmp_guard.path(), fmt_name,
                                 IsIsobmffFormat(fmt_name), &ctrl, err_msg);
  if (err < 0) {
    return FinishResult(out_result, err, start_ms, mode_label, err_msg);
  }

  ScopedPacket in_pkt(av_packet_alloc());
  ScopedPacket out_pkt(av_packet_alloc());
  ScopedFrame dec_frame(av_frame_alloc());
  ScopedFrame swr_frame(av_frame_alloc());
  ScopedFrame enc_frame(av_frame_alloc());
  if (!in_pkt || !out_pkt || !dec_frame || !swr_frame || !enc_frame) {
    return FinishResult(out_result, -ENOMEM, start_ms, mode_label, "Allocation failed");
  }

  int64_t next_pts = 0;
  uint32_t audio_pkts = 0;
  int64_t muxed_us = 0;

  auto drain_encoder = [&]() -> int {
    while (true) {
      const int er = avcodec_receive_packet(enc_ctx.get(), out_pkt.get());
      if (er == AVERROR(EAGAIN) || er == AVERROR_EOF) return 0;
      if (er < 0) return er;
      av_packet_rescale_ts(out_pkt.get(), enc_ctx->time_base, a_dst->time_base);
      out_pkt->stream_index = a_dst->index;
      if (out_pkt->dts != AV_NOPTS_VALUE) {
        muxed_us = std::max(muxed_us, av_rescale_q(out_pkt->dts, a_dst->time_base, AV_TIME_BASE_Q));
      }
      const int wr = av_interleaved_write_frame(out_ctx.get(), out_pkt.get());
      av_packet_unref(out_pkt.get());
      if (wr < 0) return wr;
      audio_pkts++;
      ctrl.EmitProgress(muxed_us, false);
    }
  };

  auto flush_fifo = [&](bool flush_all) -> int {
    while (av_audio_fifo_size(fifo.get()) >= enc_frame_size ||
           (flush_all && av_audio_fifo_size(fifo.get()) > 0)) {
      const int n = std::min(av_audio_fifo_size(fifo.get()), enc_frame_size);
      av_frame_unref(enc_frame.get());
      enc_frame->nb_samples = n;
      enc_frame->format = enc_ctx->sample_fmt;
      int r = av_channel_layout_copy(&enc_frame->ch_layout, &enc_ctx->ch_layout);
      if (r < 0) return r;
      enc_frame->sample_rate = enc_ctx->sample_rate;
      r = av_frame_get_buffer(enc_frame.get(), 0);
      if (r < 0) return r;
      const int got = av_audio_fifo_read(fifo.get(),
                                         reinterpret_cast<void**>(enc_frame->data), n);
      if (got < n) return AVERROR_EXTERNAL;
      enc_frame->pts = next_pts;
      next_pts += got;
      r = avcodec_send_frame(enc_ctx.get(), enc_frame.get());
      if (r < 0) return r;
      r = drain_encoder();
      if (r < 0) return r;
    }
    return 0;
  };

  auto push_decoded = [&](AVFrame* f) -> int {
    const int64_t delay = swr_get_delay(swr.get(), dec_ctx->sample_rate);
    const int out_samples = static_cast<int>(
        av_rescale_rnd(delay + (f != nullptr ? f->nb_samples : 0),
                       enc_ctx->sample_rate, dec_ctx->sample_rate, AV_ROUND_UP));
    if (out_samples <= 0) return 0;

    av_frame_unref(swr_frame.get());
    swr_frame->nb_samples = out_samples;
    swr_frame->format = enc_ctx->sample_fmt;
    int r = av_channel_layout_copy(&swr_frame->ch_layout, &enc_ctx->ch_layout);
    if (r < 0) return r;
    r = av_frame_get_buffer(swr_frame.get(), 0);
    if (r < 0) return r;

    const uint8_t** src_ptr =
        f != nullptr ? const_cast<const uint8_t**>(f->data) : nullptr;
    const int src_nb = f != nullptr ? f->nb_samples : 0;
    const int conv = swr_convert(swr.get(), swr_frame->data, out_samples, src_ptr, src_nb);
    if (conv < 0) return conv;
    if (conv == 0) return 0;
    r = av_audio_fifo_realloc(fifo.get(), av_audio_fifo_size(fifo.get()) + conv);
    if (r < 0) return r;
    const int wrote = av_audio_fifo_write(fifo.get(),
                                          reinterpret_cast<void**>(swr_frame->data), conv);
    if (wrote < conv) return AVERROR_EXTERNAL;
    return flush_fifo(false);
  };

  while (true) {
    if (ctrl.IsCancelled()) {
      return FinishResult(out_result, AVERROR_EXIT, start_ms, mode_label, "Cancelled");
    }
    const int rr = av_read_frame(in_ctx.get(), in_pkt.get());
    if (rr == AVERROR_EOF) break;
    if (rr < 0) {
      return FinishResult(out_result, rr, start_ms, mode_label,
                          "av_read_frame failed: " + AvErrStr(rr));
    }
    if (in_pkt->stream_index != a_idx) {
      av_packet_unref(in_pkt.get());
      continue;
    }
    err = avcodec_send_packet(dec_ctx.get(), in_pkt.get());
    av_packet_unref(in_pkt.get());
    if (err < 0) {
      return FinishResult(out_result, err, start_ms, mode_label,
                          "avcodec_send_packet failed: " + AvErrStr(err));
    }
    while (avcodec_receive_frame(dec_ctx.get(), dec_frame.get()) == 0) {
      err = push_decoded(dec_frame.get());
      av_frame_unref(dec_frame.get());
      if (err < 0) {
        return FinishResult(out_result, err, start_ms, mode_label,
                            "Resample/encode failed: " + AvErrStr(err));
      }
    }
  }

  avcodec_send_packet(dec_ctx.get(), nullptr);
  while (avcodec_receive_frame(dec_ctx.get(), dec_frame.get()) == 0) {
    err = push_decoded(dec_frame.get());
    av_frame_unref(dec_frame.get());
    if (err < 0) {
      return FinishResult(out_result, err, start_ms, mode_label,
                          "Flush decode failed: " + AvErrStr(err));
    }
  }
  err = push_decoded(nullptr);
  if (err >= 0) err = flush_fifo(true);
  if (err >= 0) {
    avcodec_send_frame(enc_ctx.get(), nullptr);
    err = drain_encoder();
  }
  if (err >= 0) err = av_write_trailer(out_ctx.get());
  if (err < 0) {
    return FinishResult(out_result, err, start_ms, mode_label,
                        "Audio transcode finalize failed: " + AvErrStr(err));
  }

  const int64_t a_dur_us = av_rescale_q(next_pts, AVRational{1, enc_ctx->sample_rate}, AV_TIME_BASE_Q);
  out_ctx.reset();
  const int commit_rc = tmp_guard.CommitTo(output_path);
  if (commit_rc < 0) {
    return FinishResult(out_result, commit_rc, start_ms, mode_label,
                        "Atomic rename failed: " + std::string(std::strerror(-commit_rc)));
  }

  const int64_t out_bytes = QueryFileSizeBytes(output_path);
  ctrl.EmitProgress(a_dur_us, true);
  return FinishResult(out_result, 0, start_ms, mode_label, "", out_bytes, 0, a_dur_us, 0, audio_pkts);
}

int32_t ProbeJsonImpl(const char* input_path, char* json_out, size_t json_cap) {
  if (input_path == nullptr || input_path[0] == '\0' || json_out == nullptr || json_cap < 16) {
    return -EINVAL;
  }

  int err = 0;
  std::string err_msg;
  ScopedInputCtx ctx = OpenInputWithInterrupt(input_path, nullptr, err, err_msg);
  if (!ctx) {
    return err < 0 ? err : -EIO;
  }

  const std::string_view fmt_name =
      (ctx->iformat != nullptr && ctx->iformat->name != nullptr) ? ctx->iformat->name : "";
  const int64_t dur_us = (ctx->duration != AV_NOPTS_VALUE && ctx->duration > 0) ? ctx->duration : 0;
  const int64_t file_size = QueryFileSizeBytes(input_path);

  std::string json;
  json.reserve(512);
  json += "{\"format\":";
  AppendJsonEscaped(json, fmt_name);
  json += ",\"duration_us\":" + std::to_string(dur_us);
  json += ",\"size_bytes\":" + std::to_string(file_size);
  json += ",\"bit_rate\":" + std::to_string(std::max<int64_t>(0, ctx->bit_rate));

  const int v_idx = av_find_best_stream(ctx.get(), AVMEDIA_TYPE_VIDEO, -1, -1, nullptr, 0);
  if (v_idx >= 0) {
    AVStream* v = ctx->streams[v_idx];
    const AVCodecParameters* cp = v->codecpar;
    const char* cname = avcodec_get_name(cp->codec_id);
    const double fps =
        (v->avg_frame_rate.num > 0 && v->avg_frame_rate.den > 0)
            ? av_q2d(v->avg_frame_rate)
            : 0.0;
    char fps_buf[32] = {};
    std::snprintf(fps_buf, sizeof(fps_buf), "%.3f", std::isfinite(fps) ? fps : 0.0);

    json += ",\"video\":{\"codec\":";
    AppendJsonEscaped(json, cname != nullptr ? cname : "");
    json += ",\"width\":" + std::to_string(cp->width);
    json += ",\"height\":" + std::to_string(cp->height);
    json += ",\"fps\":";
    json += fps_buf;
    json += ",\"bit_rate\":" + std::to_string(std::max<int64_t>(0, cp->bit_rate));
    json += "}";
  } else {
    json += ",\"video\":null";
  }

  json += ",\"audio_streams\":[";
  bool first_audio = true;
  for (unsigned int i = 0; i < ctx->nb_streams; ++i) {
    AVStream* s = ctx->streams[i];
    if (s == nullptr || s->codecpar == nullptr ||
        s->codecpar->codec_type != AVMEDIA_TYPE_AUDIO) {
      continue;
    }
    if (!first_audio) json.push_back(',');
    first_audio = false;

    const AVCodecParameters* cp = s->codecpar;
    const char* cname = avcodec_get_name(cp->codec_id);
    const AVDictionaryEntry* lang = av_dict_get(s->metadata, "language", nullptr, 0);
    const AVDictionaryEntry* title = av_dict_get(s->metadata, "title", nullptr, 0);

    json += "{\"index\":" + std::to_string(i);
    json += ",\"codec\":";
    AppendJsonEscaped(json, cname != nullptr ? cname : "");
    json += ",\"sample_rate\":" + std::to_string(cp->sample_rate);
    json += ",\"channels\":" + std::to_string(cp->ch_layout.nb_channels);
    json += ",\"bit_rate\":" + std::to_string(std::max<int64_t>(0, cp->bit_rate));
    json += ",\"language\":";
    AppendJsonEscaped(json, (lang != nullptr && lang->value != nullptr) ? lang->value : "");
    json += ",\"title\":";
    AppendJsonEscaped(json, (title != nullptr && title->value != nullptr) ? title->value : "");
    json.push_back('}');
  }
  json += "]}";

  if (json.size() + 1 > json_cap) {
    return -ENOSPC;
  }
  std::memcpy(json_out, json.data(), json.size());
  json_out[json.size()] = '\0';
  return static_cast<int32_t>(json.size());
}

std::string BuildVersionString() {
  char buf[256] = {};
  std::snprintf(buf,
                sizeof(buf),
                "FFmpeg %s (libavformat %u.%u.%u, libavcodec %u.%u.%u, libavutil %u.%u.%u, libswresample %u.%u.%u)",
                av_version_info(),
                AV_VERSION_MAJOR(avformat_version()),
                AV_VERSION_MINOR(avformat_version()),
                AV_VERSION_MICRO(avformat_version()),
                AV_VERSION_MAJOR(avcodec_version()),
                AV_VERSION_MINOR(avcodec_version()),
                AV_VERSION_MICRO(avcodec_version()),
                AV_VERSION_MAJOR(avutil_version()),
                AV_VERSION_MINOR(avutil_version()),
                AV_VERSION_MICRO(avutil_version()),
                AV_VERSION_MAJOR(swresample_version()),
                AV_VERSION_MINOR(swresample_version()),
                AV_VERSION_MICRO(swresample_version()));
  return std::string(buf);
}

}  // namespace

// ============================================================================
// Direct C ABI Exports for Rust (liboneforall_rust.so)
// ============================================================================

extern "C" {

OFA_FFMPEG_EXPORT int32_t ofa_ffmpeg_version_info(char* out_buf, size_t out_cap) {
  try {
    if (out_buf == nullptr || out_cap == 0) {
      return -EINVAL;
    }
    const std::string ver = BuildVersionString();
    if (ver.size() + 1 > out_cap) {
      return -ENOSPC;
    }
    std::memcpy(out_buf, ver.data(), ver.size());
    out_buf[ver.size()] = '\0';
    return static_cast<int32_t>(ver.size());
  } catch (...) {
    return -EIO;
  }
}

OFA_FFMPEG_EXPORT int32_t ofa_ffmpeg_mux_adaptive(const char* video_path,
                                                  const char* audio_path,
                                                  const char* output_path,
                                                  const char* title_utf8,
                                                  int32_t enable_faststart,
                                                  OfaFfmpegProgressFn progress_cb,
                                                  OfaFfmpegCancelCheckFn cancel_cb,
                                                  void* user_data,
                                                  OfaFfmpegResult* out_result) {
  try {
    return MuxAdaptiveImpl(video_path,
                           audio_path,
                           output_path,
                           title_utf8,
                           enable_faststart != 0,
                           progress_cb,
                           cancel_cb,
                           user_data,
                           out_result);
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Unhandled exception in ofa_ffmpeg_mux_adaptive");
    return FinishResult(out_result, -EIO, NowMs(), "error", "Unhandled native exception");
  }
}

OFA_FFMPEG_EXPORT int32_t ofa_ffmpeg_remux_file(const char* input_path,
                                                const char* output_path,
                                                int32_t enable_faststart,
                                                OfaFfmpegProgressFn progress_cb,
                                                OfaFfmpegCancelCheckFn cancel_cb,
                                                void* user_data,
                                                OfaFfmpegResult* out_result) {
  try {
    return RemuxFileImpl(input_path,
                         output_path,
                         enable_faststart != 0,
                         progress_cb,
                         cancel_cb,
                         user_data,
                         out_result);
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Unhandled exception in ofa_ffmpeg_remux_file");
    return FinishResult(out_result, -EIO, NowMs(), "error", "Unhandled native exception");
  }
}

OFA_FFMPEG_EXPORT int32_t ofa_ffmpeg_concat_remux(const char* const* segment_paths,
                                                  size_t segment_count,
                                                  const char* init_segment_path,
                                                  const char* output_path,
                                                  int32_t enable_faststart,
                                                  OfaFfmpegProgressFn progress_cb,
                                                  OfaFfmpegCancelCheckFn cancel_cb,
                                                  void* user_data,
                                                  OfaFfmpegResult* out_result) {
  try {
    return ConcatRemuxImpl(segment_paths,
                           segment_count,
                           init_segment_path,
                           output_path,
                           enable_faststart != 0,
                           progress_cb,
                           cancel_cb,
                           user_data,
                           out_result);
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Unhandled exception in ofa_ffmpeg_concat_remux");
    return FinishResult(out_result, -EIO, NowMs(), "error", "Unhandled native exception");
  }
}

OFA_FFMPEG_EXPORT int32_t ofa_ffmpeg_extract_audio(const char* input_path,
                                                   const char* output_path,
                                                   const char* target_codec_or_copy,
                                                   int32_t bitrate_kbps,
                                                   OfaFfmpegProgressFn progress_cb,
                                                   OfaFfmpegCancelCheckFn cancel_cb,
                                                   void* user_data,
                                                   OfaFfmpegResult* out_result) {
  try {
    return ExtractAudioImpl(input_path,
                            output_path,
                            target_codec_or_copy,
                            bitrate_kbps,
                            progress_cb,
                            cancel_cb,
                            user_data,
                            out_result);
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Unhandled exception in ofa_ffmpeg_extract_audio");
    return FinishResult(out_result, -EIO, NowMs(), "error", "Unhandled native exception");
  }
}

OFA_FFMPEG_EXPORT int32_t ofa_ffmpeg_probe_json(const char* input_path,
                                                char* json_out,
                                                size_t json_cap) {
  try {
    return ProbeJsonImpl(input_path, json_out, json_cap);
  } catch (...) {
    __android_log_print(ANDROID_LOG_ERROR, kTag, "Unhandled exception in ofa_ffmpeg_probe_json");
    return -EIO;
  }
}

// ============================================================================
// Thin JNI Entry Points (Diagnostics / UI Only — Muxing Runs via Rust C ABI)
// ============================================================================

JNIEXPORT jint JNICALL JNI_OnLoad(JavaVM* /*vm*/, void* /*reserved*/) {
  __android_log_print(ANDROID_LOG_INFO,
                      kTag,
                      "liboneforall_ffmpeg loaded (%s, LGPL v2.1+, page_size=%ld bytes)",
                      av_version_info(),
                      QueryPageSize());
  return JNI_VERSION_1_6;
}

JNIEXPORT jstring JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeFfmpegBridge_nativeGetFfmpegVersion(
    JNIEnv* env, jclass /*clazz*/) {
  try {
    if (env == nullptr) return nullptr;
    const std::string ver = BuildVersionString();
    return env->NewStringUTF(ver.c_str());
  } catch (...) {
    return nullptr;
  }
}

JNIEXPORT jstring JNICALL
Java_com_oneforall_oneforall_nativebridge_NativeFfmpegBridge_nativeProbeMediaJson(
    JNIEnv* env, jclass /*clazz*/, jstring jpath) {
  try {
    if (env == nullptr || jpath == nullptr) {
      return env != nullptr ? env->NewStringUTF("{}") : nullptr;
    }
    ScopedUtf8String path(env, jpath);
    if (!path.non_empty()) {
      return env->NewStringUTF("{}");
    }
    std::string buf(16384, '\0');
    const int32_t rc = ProbeJsonImpl(path.ToString().c_str(), buf.data(), buf.size());
    if (rc < 0) {
      return env->NewStringUTF("{}");
    }
    return env->NewStringUTF(buf.c_str());
  } catch (...) {
    return env != nullptr ? env->NewStringUTF("{}") : nullptr;
  }
}

}  // extern "C"
