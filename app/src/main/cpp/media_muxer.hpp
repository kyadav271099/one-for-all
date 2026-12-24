#pragma once

#include <cstdint>
#include <string>

namespace oneforall {

// Native C++20 lossless stream-copy remuxer backed by Android NDK libmediandk.so
// (AMediaExtractor + AMediaMuxer). Copies all video and audio samples strictly in
// native code with zero per-frame JVM/JNI transitions.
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
