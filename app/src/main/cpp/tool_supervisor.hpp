#pragma once

#include "storage_allocator.hpp"

#include <atomic>
#include <condition_variable>
#include <cstdint>
#include <deque>
#include <functional>
#include <memory>
#include <mutex>
#include <string>
#include <string_view>
#include <sys/types.h>
#include <thread>
#include <unordered_map>
#include <utility>
#include <vector>

namespace oneforall {

struct ToolSpawnRequest {
  std::string executable_path;
  std::vector<std::string> args;
  std::string working_dir;
  std::vector<std::pair<std::string, std::string>> extra_env;
  bool use_orbot_proxy = false;
  uint16_t orbot_socks_port = 9050;
  uint16_t orbot_http_port = 8118;
  // Optional streaming callback: (proc_id, stream_id [1=stdout, 2=stderr], line)
  std::function<void(int64_t, int32_t, std::string_view)> output_callback;
};

struct ToolProcessStatus {
  bool exists = false;
  bool running = false;
  int32_t pid = -1;
  int32_t exit_code = -1;
  int32_t term_signal = 0;
};

// Native POSIX fork/execve/pipe/poll subprocess supervisor for aria2c, ffmpeg, and yt-dlp.
// Guarantees non-blocking stdout/stderr progress streaming, Orbot proxy env injection,
// SIGTERM -> SIGKILL cancellation, and zero zombie processes via waitpid.
class ToolSupervisor {
 public:
  static ToolSupervisor& Instance() noexcept;

  ToolSupervisor() noexcept = default;
  ~ToolSupervisor() noexcept;

  ToolSupervisor(const ToolSupervisor&) = delete;
  ToolSupervisor& operator=(const ToolSupervisor&) = delete;

  // Spawns a supervised native tool. Returns positive proc_id on success or negative errno.
  int64_t SpawnTool(const ToolSpawnRequest& request) noexcept;

  // Drains buffered stdout/stderr progress lines (prefixed with "[out] " / "[err] ") into
  // out_text without blocking. Returns bytes copied (>= 0) or negative errno.
  int32_t PollOutput(int64_t proc_id, std::string& out_text, size_t max_bytes = 65536) noexcept;

  // Queries current running/exit status of a supervised process.
  ToolProcessStatus GetStatus(int64_t proc_id) noexcept;

  // Cancels a process group cleanly with SIGTERM, escalating to SIGKILL after grace_timeout_ms.
  // Waits until reaped so no zombie remains. Returns 0 on success or negative errno.
  int32_t CancelTool(int64_t proc_id, int32_t grace_timeout_ms = 1500) noexcept;

  // Removes a finished process entry from the registry and joins its reader thread.
  int32_t ReapAndForget(int64_t proc_id) noexcept;

  // Cancels and reaps every tracked subprocess (called on pause/destroy).
  void CancelAll(int32_t grace_timeout_ms = 1000) noexcept;

 private:
  static constexpr size_t kMaxBufferedOutputBytes = 256 * 1024;

  struct ProcessRecord {
    int64_t proc_id = -1;
    pid_t pid = -1;
    std::atomic<bool> running{true};
    std::atomic<bool> cancel_requested{false};
    std::atomic<int32_t> exit_code{-1};
    std::atomic<int32_t> term_signal{0};

    std::function<void(int64_t, int32_t, std::string_view)> callback;

    std::mutex output_mutex;
    std::deque<std::string> output_lines;
    size_t buffered_bytes = 0;

    std::mutex exit_mutex;
    std::condition_variable exit_cv;
    bool reaped = false;

    std::thread reader_thread;
  };

  static void ReaderLoop(std::shared_ptr<ProcessRecord> record, UniqueFd stdout_fd,
                         UniqueFd stderr_fd) noexcept;
  static void PushOutputLine(const std::shared_ptr<ProcessRecord>& record, int32_t stream_id,
                             std::string_view line) noexcept;
  static std::vector<std::string> BuildEnvironment(const ToolSpawnRequest& request);

  std::mutex registry_mutex_;
  std::atomic<int64_t> next_proc_id_{1};
  std::unordered_map<int64_t, std::shared_ptr<ProcessRecord>> processes_;
};

}  // namespace oneforall
