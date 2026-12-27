#pragma once

#include <cstdint>
#include <string>

namespace oneforall {

// Native C++20 lossless stream-copy remuxer featuring:
//   - Direct zero-copy ISOBMFF fast-start MP4 remuxing (isobmff-direct-faststart, io=mmap8m)
//   - Direct zero-copy EBML/Matroska/WebM remuxing (webm-direct-faststart, io=mmap8m)
//   - Automatic Android NDK libmediandk.so (AMediaExtractor + AMediaMuxer) fallback
// Copies all video and audio samples strictly in native code with zero per-frame JVM/JNI transitions
// and runtime sysconf(_SC_PAGESIZE) alignment (16 KB compliant).
//
// Return values:
//   0        on success (output file fsync'd before close)
//   < 0      on failure (negative errno or muxer-specific error code <= -1001)
class MediaMuxerEngine {
 public:
  static int32_t MuxAdaptiveFiles(const std::string& video_path,
                                  const std::string& audio_path,
                                  const std::string& output_path,
                                  bool is_webm) noexcept;
};

}  // namespace oneforall
