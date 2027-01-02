#ifndef ONEFORALL_FFMPEG_ENGINE_H_
#define ONEFORALL_FFMPEG_ENGINE_H_

#include <stddef.h>
#include <stdint.h>

#ifndef OFA_FFMPEG_EXPORT
#define OFA_FFMPEG_EXPORT __attribute__((visibility("default")))
#endif

#ifdef __cplusplus
extern "C" {
#endif

/**
 * Progress callback invoked periodically (throttled) during muxing/remuxing/extraction.
 * @param user_data Opaque caller context pointer.
 * @param progress_0_to_1 Estimated normalized completion strictly inside [0.0, 1.0].
 * @param muxed_us Current written media position in microseconds.
 * @param total_us Estimated total duration in microseconds (0 if unknown).
 */
typedef void (*OfaFfmpegProgressFn)(void* user_data,
                                    double progress_0_to_1,
                                    int64_t muxed_us,
                                    int64_t total_us);

/**
 * Lock-free cancellation check polled by both AVIOInterruptCB and the inner packet loop.
 * Return non-zero to abort the active operation immediately and clean up temp files.
 */
typedef int (*OfaFfmpegCancelCheckFn)(void* user_data);

/**
 * Structured outcome returned across the C ABI to Rust (liboneforall_rust.so).
 */
typedef struct OfaFfmpegResult {
  int32_t status_code;
  int64_t output_bytes;
  int64_t video_duration_us;
  int64_t audio_duration_us;
  int64_t elapsed_ms;
  uint32_t video_packets;
  uint32_t audio_packets;
  char path_mode[64];
  char error_msg[256];
} OfaFfmpegResult;

/**
 * Writes FFmpeg 8.1.4 version and libavformat/libavcodec/libavutil/libswresample versions
 * into out_buf (NUL-terminated). Returns byte length written (excluding NUL), or negative errno.
 */
OFA_FFMPEG_EXPORT int32_t ofa_ffmpeg_version_info(char* out_buf, size_t out_cap);

/**
 * Zero-copy interleaved adaptive video + audio stream-copy muxer with faststart and atomic write.
 * Writes to `<dir>/.oneforall_<name>.mux.tmp` and atomically renames to output_path on success.
 */
OFA_FFMPEG_EXPORT int32_t ofa_ffmpeg_mux_adaptive(const char* video_path,
                                                  const char* audio_path,
                                                  const char* output_path,
                                                  const char* title_utf8,
                                                  int32_t enable_faststart,
                                                  OfaFfmpegProgressFn progress_cb,
                                                  OfaFfmpegCancelCheckFn cancel_cb,
                                                  void* user_data,
                                                  OfaFfmpegResult* out_result);

/**
 * Zero-copy single-file container remuxer (e.g., HLS MPEG-TS/fMP4 -> MP4/MKV) with automatic
 * `aac_adtstoasc` bitstream filtering, timestamp normalization, faststart, and atomic write.
 */
OFA_FFMPEG_EXPORT int32_t ofa_ffmpeg_remux_file(const char* input_path,
                                                const char* output_path,
                                                int32_t enable_faststart,
                                                OfaFfmpegProgressFn progress_cb,
                                                OfaFfmpegCancelCheckFn cancel_cb,
                                                void* user_data,
                                                OfaFfmpegResult* out_result);

/**
 * Multi-segment HLS/DASH concat remuxer with zero shell invocations and zero temp list files.
 * - When init_segment_path is non-empty, streams [init_segment] + [segments...] seamlessly
 *   through a custom page-sized AVIOContext (fMP4/DASH).
 * - Otherwise demuxes each segment sequentially with cumulative DTS/PTS normalization (HLS TS/AAC).
 */
OFA_FFMPEG_EXPORT int32_t ofa_ffmpeg_concat_remux(const char* const* segment_paths,
                                                  size_t segment_count,
                                                  const char* init_segment_path,
                                                  const char* output_path,
                                                  int32_t enable_faststart,
                                                  OfaFfmpegProgressFn progress_cb,
                                                  OfaFfmpegCancelCheckFn cancel_cb,
                                                  void* user_data,
                                                  OfaFfmpegResult* out_result);

/**
 * Extracts audio from input_path into output_path:
 * - Stream-copies when target_codec_or_copy is NULL, "", "copy", or matches input codec.
 * - Otherwise decodes -> SwrContext (FFmpeg 8.1 AVChannelLayout) -> AVAudioFifo -> AAC/FLAC/PCM encode.
 */
OFA_FFMPEG_EXPORT int32_t ofa_ffmpeg_extract_audio(const char* input_path,
                                                   const char* output_path,
                                                   const char* target_codec_or_copy,
                                                   int32_t bitrate_kbps,
                                                   OfaFfmpegProgressFn progress_cb,
                                                   OfaFfmpegCancelCheckFn cancel_cb,
                                                   void* user_data,
                                                   OfaFfmpegResult* out_result);

/**
 * Fast container/codec/resolution/duration/audio-stream inspection returning compact JSON.
 * Returns byte length written (excluding NUL), or negative errno / FFmpeg error code.
 */
OFA_FFMPEG_EXPORT int32_t ofa_ffmpeg_probe_json(const char* input_path,
                                                char* json_out,
                                                size_t json_cap);

#ifdef __cplusplus
}  // extern "C"
#endif

#endif  // ONEFORALL_FFMPEG_ENGINE_H_
