#include "tool_supervisor.hpp"

#include <android/log.h>
#include <array>
#include <cerrno>
#include <chrono>
#include <csignal>
#include <cstring>
#include <fcntl.h>
#include <poll.h>
#include <sys/wait.h>
#include <unistd.h>

extern char** environ;

namespace oneforall {

namespace {

constexpr const char* kTag = "OneForAllTools";

bool SetNonBlocking(int fd) noexcept {
  const int flags = ::fcntl(fd, F_GETFL, 0);
  if (flags < 0) return false;
  return ::fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0;
}

bool CreatePipeCloexec(UniqueFd& read_end, UniqueFd& write_end) noexcept {
  int fds[2] = {-1, -1};
  if (::pipe2(fds, O_CLOEXEC) != 0) {
    return false;
  }
  read_end.Reset(fds[0]);
  write_end.Reset(fds[1]);
  return true;
}

void ConsumeChunk(std::string& pending, const char* data, size_t len,
                  const std::function<void(std::string_view)>& emit) {
  pending.append(data, len);
  size_t start = 0;
  for (size_t i = 0; i < pending.size(); ++i) {
    if (pending[i] == '\n' || pending[i] == '\r') {
      if (i > start) {
        emit(std::string_view(pending.data() + start, i - start));
      }
      start = i + 1;
    }
  }
  if (start > 0) {
    pending.erase(0, start);
  }
  // Cap single unbounded line without delimiters to prevent runaway memory growth
  if (pending.size() > 8192) {
    emit(std::string_view(pending.data(), pending.size()));
    pending.clear();
  }
}

void SendSignalToProcessTree(pid_t pid, int sig) noexcept {
  if (pid <= 0) return;
  if (::kill(-pid, sig) != 0 && errno == ESRCH) {
    ::kill(pid, sig);
  }
}

}  // namespace

ToolSupervisor& ToolSupervisor::Instance() noexcept {
  static ToolSupervisor instance;
  return instance;
}

ToolSupervisor::~ToolSupervisor() noexcept {
  CancelAll(500);
}

std::vector<std::string> ToolSupervisor::BuildEnvironment(const ToolSpawnRequest& request) {
  std::unordered_map<std::string, std::string> env_map;

  if (environ != nullptr) {
    for (char** entry = environ; *entry != nullptr; ++entry) {
      std::string_view kv(*entry);
      const size_t eq = kv.find('=');
      if (eq != std::string_view::npos && eq > 0) {
        env_map.emplace(std::string(kv.substr(0, eq)), std::string(kv.substr(eq + 1)));
      }
    }
  }

  for (const auto& [k, v] : request.extra_env) {
    if (!k.empty()) {
      env_map[k] = v;
    }
  }

  if (request.use_orbot_proxy) {
    const std::string socks_url =
        "socks5h://127.0.0.1:" + std::to_string(request.orbot_socks_port);
    const std::string http_url =
        "http://127.0.0.1:" + std::to_string(request.orbot_http_port);
    env_map["ALL_PROXY"] = socks_url;
    env_map["all_proxy"] = socks_url;
    env_map["HTTP_PROXY"] = http_url;
    env_map["http_proxy"] = http_url;
    env_map["HTTPS_PROXY"] = http_url;
    env_map["https_proxy"] = http_url;
    env_map["NO_PROXY"] = "127.0.0.1,localhost,::1";
    env_map["no_proxy"] = "127.0.0.1,localhost,::1";
  }

  std::vector<std::string> serialized;
  serialized.reserve(env_map.size());
  for (const auto& [k, v] : env_map) {
    serialized.push_back(k + "=" + v);
  }
  return serialized;
}

void ToolSupervisor::PushOutputLine(const std::shared_ptr<ProcessRecord>& record,
                                    int32_t stream_id, std::string_view line) noexcept {
  if (line.empty()) return;
  try {
    if (record->callback) {
      record->callback(record->proc_id, stream_id, line);
    }

    std::string tagged;
    tagged.reserve(line.size() + 7);
    tagged.append(stream_id == 1 ? "[out] " : "[err] ");
    tagged.append(line.data(), line.size());
    tagged.push_back('\n');

    std::lock_guard<std::mutex> lock(record->output_mutex);
    while (record->buffered_bytes + tagged.size() > kMaxBufferedOutputBytes &&
           !record->output_lines.empty()) {
      record->buffered_bytes -= record->output_lines.front().size();
      record->output_lines.pop_front();
    }
    record->buffered_bytes += tagged.size();
    record->output_lines.push_back(std::move(tagged));
  } catch (...) {
    // Drop output line on OOM rather than terminating the native library.
  }
}

void ToolSupervisor::ReaderLoop(std::shared_ptr<ProcessRecord> record, UniqueFd stdout_fd,
                                UniqueFd stderr_fd) noexcept {
  std::string pending_out;
  std::string pending_err;
  std::array<char, 4096> chunk{};

  while (stdout_fd.valid() || stderr_fd.valid()) {
    std::array<struct pollfd, 2> pfds{};
    nfds_t count = 0;
    int out_idx = -1;
    int err_idx = -1;

    if (stdout_fd.valid()) {
      out_idx = static_cast<int>(count);
      pfds[count].fd = stdout_fd.get();
      pfds[count].events = POLLIN;
      ++count;
    }
    if (stderr_fd.valid()) {
      err_idx = static_cast<int>(count);
      pfds[count].fd = stderr_fd.get();
      pfds[count].events = POLLIN;
      ++count;
    }

    const int ready = ::poll(pfds.data(), count, 200);
    if (ready < 0) {
      if (errno == EINTR) continue;
      break;
    }
    if (ready == 0) {
      continue;
    }

    auto drain_fd = [&](int idx, UniqueFd& fd, std::string& pending, int32_t stream_id) {
      if (idx < 0) return;
      const short revents = pfds[idx].revents;
      if ((revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL)) == 0) return;

      while (true) {
        const ssize_t n = ::read(fd.get(), chunk.data(), chunk.size());
        if (n > 0) {
          ConsumeChunk(pending, chunk.data(), static_cast<size_t>(n),
                       [&](std::string_view line) { PushOutputLine(record, stream_id, line); });
        } else if (n == 0) {
          if (!pending.empty()) {
            PushOutputLine(record, stream_id, pending);
            pending.clear();
          }
          fd.Reset();
          break;
        } else {
          if (errno == EINTR) continue;
          if (errno == EAGAIN || errno == EWOULDBLOCK) break;
          fd.Reset();
          break;
        }
      }
    };

    drain_fd(out_idx, stdout_fd, pending_out, 1);
    drain_fd(err_idx, stderr_fd, pending_err, 2);
  }

  // Always reap child with waitpid to guarantee zero zombie processes.
  int status = 0;
  pid_t waited = -1;
  do {
    waited = ::waitpid(record->pid, &status, 0);
  } while (waited < 0 && errno == EINTR);

  if (waited == record->pid) {
    if (WIFEXITED(status)) {
      record->exit_code.store(WEXITSTATUS(status), std::memory_order_release);
      record->term_signal.store(0, std::memory_order_release);
    } else if (WIFSIGNALED(status)) {
      record->term_signal.store(WTERMSIG(status), std::memory_order_release);
      record->exit_code.store(128 + WTERMSIG(status), std::memory_order_release);
    }
  }

  record->running.store(false, std::memory_order_release);
  {
    std::lock_guard<std::mutex> lock(record->exit_mutex);
    record->reaped = true;
  }
  record->exit_cv.notify_all();
}

int64_t ToolSupervisor::SpawnTool(const ToolSpawnRequest& request) noexcept {
  try {
    if (request.executable_path.empty()) {
      return -EINVAL;
    }
    if (::access(request.executable_path.c_str(), X_OK) != 0) {
      return -errno;
    }

    UniqueFd stdout_read;
    UniqueFd stdout_write;
    UniqueFd stderr_read;
    UniqueFd stderr_write;
    if (!CreatePipeCloexec(stdout_read, stdout_write) ||
        !CreatePipeCloexec(stderr_read, stderr_write)) {
      return -errno;
    }

    SetNonBlocking(stdout_read.get());
    SetNonBlocking(stderr_read.get());

    // Prepare all argv / envp buffers BEFORE fork() so child executes strictly
    // async-signal-safe syscalls.
    std::vector<std::string> argv_storage;
    argv_storage.reserve(1 + request.args.size());
    argv_storage.push_back(request.executable_path);
    for (const auto& arg : request.args) {
      argv_storage.push_back(arg);
    }
    std::vector<char*> argv_ptrs;
    argv_ptrs.reserve(argv_storage.size() + 1);
    for (auto& s : argv_storage) {
      argv_ptrs.push_back(s.data());
    }
    argv_ptrs.push_back(nullptr);

    std::vector<std::string> env_storage = BuildEnvironment(request);
    std::vector<char*> envp_ptrs;
    envp_ptrs.reserve(env_storage.size() + 1);
    for (auto& e : env_storage) {
      envp_ptrs.push_back(e.data());
    }
    envp_ptrs.push_back(nullptr);

    const char* exe_cstr = request.executable_path.c_str();
    const char* workdir_cstr =
        request.working_dir.empty() ? nullptr : request.working_dir.c_str();

    const pid_t child_pid = ::fork();
    if (child_pid < 0) {
      return -errno;
    }

    if (child_pid == 0) {
      // Child process: async-signal-safe syscalls only.
      ::setpgid(0, 0);

      const int devnull = ::open("/dev/null", O_RDONLY);
      if (devnull >= 0) {
        ::dup2(devnull, STDIN_FILENO);
        if (devnull > STDERR_FILENO) {
          ::close(devnull);
        }
      }

      ::dup2(stdout_write.get(), STDOUT_FILENO);
      ::dup2(stderr_write.get(), STDERR_FILENO);

      // Clear FD_CLOEXEC on standard descriptors after dup2 (dup2 clears it automatically).
      stdout_read.Reset();
      stdout_write.Reset();
      stderr_read.Reset();
      stderr_write.Reset();

      if (workdir_cstr != nullptr) {
        if (::chdir(workdir_cstr) != 0) {
          ::_exit(126);
        }
      }

      ::execve(exe_cstr, argv_ptrs.data(), envp_ptrs.data());
      ::_exit(127);
    }

    // Parent closes write ends immediately so EOF is observed as soon as child exits.
    stdout_write.Reset();
    stderr_write.Reset();
    ::setpgid(child_pid, child_pid);

    auto record = std::make_shared<ProcessRecord>();
    record->proc_id = next_proc_id_.fetch_add(1, std::memory_order_relaxed);
    record->pid = child_pid;
    record->callback = request.output_callback;

    {
      std::lock_guard<std::mutex> lock(registry_mutex_);
      processes_.emplace(record->proc_id, record);
    }

    record->reader_thread = std::thread(ReaderLoop, record, std::move(stdout_read),
                                        std::move(stderr_read));

    __android_log_print(ANDROID_LOG_INFO, kTag, "Spawned supervised tool id=%lld pid=%d exe=%s",
                        static_cast<long long>(record->proc_id), static_cast<int>(child_pid),
                        exe_cstr);
    return record->proc_id;
  } catch (...) {
    return -ENOMEM;
  }
}

int32_t ToolSupervisor::PollOutput(int64_t proc_id, std::string& out_text,
                                   size_t max_bytes) noexcept {
  try {
    out_text.clear();
    std::shared_ptr<ProcessRecord> record;
    {
      std::lock_guard<std::mutex> lock(registry_mutex_);
      auto it = processes_.find(proc_id);
      if (it == processes_.end()) {
        return -ESRCH;
      }
      record = it->second;
    }

    std::lock_guard<std::mutex> lock(record->output_mutex);
    while (!record->output_lines.empty()) {
      const std::string& front = record->output_lines.front();
      if (!out_text.empty() && out_text.size() + front.size() > max_bytes) {
        break;
      }
      out_text.append(front);
      record->buffered_bytes -= front.size();
      record->output_lines.pop_front();
    }
    return static_cast<int32_t>(out_text.size());
  } catch (...) {
    return -ENOMEM;
  }
}

ToolProcessStatus ToolSupervisor::GetStatus(int64_t proc_id) noexcept {
  ToolProcessStatus status{};
  std::shared_ptr<ProcessRecord> record;
  {
    std::lock_guard<std::mutex> lock(registry_mutex_);
    auto it = processes_.find(proc_id);
    if (it == processes_.end()) {
      return status;
    }
    record = it->second;
  }
  status.exists = true;
  status.running = record->running.load(std::memory_order_acquire);
  status.pid = static_cast<int32_t>(record->pid);
  status.exit_code = record->exit_code.load(std::memory_order_acquire);
  status.term_signal = record->term_signal.load(std::memory_order_acquire);
  return status;
}

int32_t ToolSupervisor::CancelTool(int64_t proc_id, int32_t grace_timeout_ms) noexcept {
  std::shared_ptr<ProcessRecord> record;
  {
    std::lock_guard<std::mutex> lock(registry_mutex_);
    auto it = processes_.find(proc_id);
    if (it == processes_.end()) {
      return -ESRCH;
    }
    record = it->second;
  }

  record->cancel_requested.store(true, std::memory_order_release);

  if (record->running.load(std::memory_order_acquire)) {
    SendSignalToProcessTree(record->pid, SIGTERM);

    const auto timeout = std::chrono::milliseconds(grace_timeout_ms > 0 ? grace_timeout_ms : 100);
    std::unique_lock<std::mutex> lock(record->exit_mutex);
    const bool exited = record->exit_cv.wait_for(lock, timeout, [&] { return record->reaped; });
    if (!exited) {
      lock.unlock();
      SendSignalToProcessTree(record->pid, SIGKILL);
      lock.lock();
      record->exit_cv.wait(lock, [&] { return record->reaped; });
    }
  }

  return ReapAndForget(proc_id);
}

int32_t ToolSupervisor::ReapAndForget(int64_t proc_id) noexcept {
  std::shared_ptr<ProcessRecord> record;
  {
    std::lock_guard<std::mutex> lock(registry_mutex_);
    auto it = processes_.find(proc_id);
    if (it == processes_.end()) {
      return 0;
    }
    record = it->second;
    if (record->running.load(std::memory_order_acquire)) {
      return -EBUSY;
    }
    processes_.erase(it);
  }

  if (record->reader_thread.joinable()) {
    record->reader_thread.join();
  }
  return 0;
}

void ToolSupervisor::CancelAll(int32_t grace_timeout_ms) noexcept {
  std::vector<int64_t> ids;
  {
    std::lock_guard<std::mutex> lock(registry_mutex_);
    ids.reserve(processes_.size());
    for (const auto& [id, _] : processes_) {
      ids.push_back(id);
    }
  }
  for (int64_t id : ids) {
    CancelTool(id, grace_timeout_ms);
  }
}

}  // namespace oneforall
