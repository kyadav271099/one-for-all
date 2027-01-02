package com.oneforall.oneforall.bridge

import android.content.Context
import android.net.Uri
import android.os.Process
import android.os.SystemClock
import android.system.Os
import android.util.Log
import android.webkit.CookieManager
import com.oneforall.oneforall.AppExecutors
import com.oneforall.oneforall.nativebridge.NativeRustBridge
import com.oneforall.oneforall.ui.browser.BrowserTabManager
import com.yausername.youtubedl_android.YoutubeDL
import com.yausername.youtubedl_android.YoutubeDLRequest
import java.io.BufferedReader
import java.io.BufferedWriter
import java.io.File
import java.io.InputStreamReader
import java.io.OutputStreamWriter
import java.util.ArrayDeque
import java.util.Locale
import java.util.concurrent.Callable
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CountDownLatch
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.Semaphore
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import org.json.JSONObject

/**
 * Thin YTDLnis-style process runner wrapping `io.github.junkfood02.youtubedl-android:library:0.18.1`
 * (embedded CPython + `yt-dlp` + QuickJS `libqjs.so`).
 *
 * Architectural invariants:
 * - ZERO media format parsing, ZERO format ranking/sorting, ZERO metadata caching, and ZERO speed
 *   math live in Kotlin — raw JSON stdout and raw progress byte counts are forwarded verbatim into
 *   the native Rust core.
 * - **Warm Persistent Python `yt_dlp` Daemon Pool (2 isolated slots)**:
 *   Eliminates the 5–10s Python 3.12 + `yt_dlp` cold-import penalty and TLS/player-JS cold start.
 *   Each slot keeps a persistent `yt_dlp_warm_worker.py` subprocess with its own isolated cache dir
 *   (`ytdlp_cache/yt_cache_slot_0`, `ytdlp_cache/yt_cache_slot_1`) and auto-restarts on crash,
 *   timeout (65s), cancel, or `yt-dlp` binary update.
 * - **2 Concurrent Pinned Slots (`Semaphore(2, true)`)**:
 *   Up to 2 user-initiated (`pinned=true`) resolves run concurrently with isolated cache dirs and
 *   per-slot cancellation flags (`ActiveFetchState.cancelled`), while speculative (`pinned=false`)
 *   probes yield immediately whenever both pinned slots are busy.
 * - **Zero-Regression Fallback**:
 *   If a warm worker fails to spawn, crashes, times out, or returns an error, `fetchInfoJson` falls
 *   back seamlessly to the proven `YoutubeDL.getInstance().execute(...)` strategy=0/1/2 runner.
 */
object YtDlpEngineBridge {
  private const val TAG = "YtDlpEngineBridge"
  private const val UPDATE_STAMP_FILE = "yt_dlp_last_update_ts"
  private const val COOKIES_CACHE_FILE = "yt_cookies.txt"
  private const val YTDLP_CACHE_DIR_NAME = "ytdlp_cache"
  private const val SLOT_CACHE_PREFIX = "yt_cache_slot_"
  private const val WARM_WORKER_SCRIPT_FILE = "yt_dlp_warm_worker.py"
  private const val MAX_PINNED_SLOTS = 2
  private const val PINNED_SLOT_WAIT_MS = 90_000L
  private const val WARM_WORKER_READY_TIMEOUT_MS = 20_000L
  private const val WARM_WORKER_REQ_TIMEOUT_MS = 30_000L
  private const val INIT_FAILURE_COOLDOWN_MS = 30_000L
  private const val WARM_WORKER_STDERR_RING_MAX = 12
  private const val MIN_YTDLP_VERSION = "2026.01.01"
  private const val PREFS_NAME = "oneforall_ytdlp_meta"
  private const val PREF_KEY_VERSION = "installed_version"
  private const val PREF_KEY_UPDATED_AT_MS = "updated_at_ms"
  private const val STARTUP_MAX_STALE_MS = 7L * 24L * 60L * 60L * 1000L
  private const val UPDATE_INTERVAL_MS = 12L * 60L * 60L * 1000L
  private const val BACKGROUND_UPDATE_DELAY_MS = 30_000L
  private const val PROGRESS_EMIT_INTERVAL_MS = 200L
  private const val FAST_YOUTUBE_EXTRACTOR_ARGS =
    "youtube:skip=translated_subs,hls"
  private const val AUDIO_RETRY_FORMAT_SELECTOR =
    "bestaudio[format_note*=original][ext=m4a]/bestaudio[format_note*=original][ext=webm]/bestaudio[format_note*=original]/bestaudio[language_preference>=0][ext=m4a]/bestaudio[language_preference>=0][ext=webm]/bestaudio[language_preference>=0]/bestaudio[ext=m4a]/bestaudio[ext=webm]/bestaudio/best"
  private const val AUDIO_ULTIMATE_FORMAT_SELECTOR =
    "bestaudio[format_note*=original]/bestaudio[language_preference>=0]/bestaudio/best"
  private const val STRATEGY1_ALT_CLIENT_EXTRACTOR_ARGS =
    "youtube:player_client=web_safari,mweb,android_sdkless,tv_simply;skip=translated_subs,hls"
  private const val VIDEO_ULTIMATE_FORMAT_SELECTOR = "best[height<=2160]/best"
  private const val GENERIC_VIDEO_FALLBACK_SELECTOR = "bestvideo+bestaudio/best"
  private const val SLIM_JSON_PRINT_TEMPLATE =
    "%(.{id,title,duration,thumbnail,webpage_url,uploader,channel,formats})j"
  private const val WARM_READY_PREFIX = "__OFA_READY__:"
  private const val WARM_OK_PREFIX = "__OFA_OK__:"
  private const val WARM_ERR_PREFIX = "__OFA_ERR__:"
  private val ALLOWED_FORWARD_HEADERS =
    setOf("referer", "user-agent", "origin", "cookie", "accept", "accept-language")

  private val LOGIN_COOKIE_NAMES =
    setOf("SID", "HSID", "SSID", "SAPISID", "__Secure-3PSID")
  private val VIDEO_4K_ITAGS = setOf("401", "313", "315", "337", "571")
  private val VIDEO_2K_ITAGS = setOf("400", "271", "308", "336")
  private const val MAX_ERROR_SUMMARY_CHARS = 400

  private const val WARM_WORKER_SCRIPT = """import contextlib
try:
    import fcntl
except ImportError:
    fcntl = None
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import traceback

if len(sys.argv) < 2:
    sys.stderr.write("missing yt-dlp zipapp path\n")
    sys.stderr.flush()
    sys.exit(2)

_ytdlp_zip = sys.argv[1]
_CACHE_DIR = sys.argv[2] if len(sys.argv) >= 3 and sys.argv[2] else (os.environ.get("XDG_CACHE_HOME") or os.environ.get("TMPDIR") or os.environ.get("HOME") or "")
_APP_CACHE_DIR = sys.argv[3] if len(sys.argv) >= 4 and sys.argv[3] else (os.path.dirname(_CACHE_DIR) if _CACHE_DIR else "")
_NATIVE_LIB_DIR = sys.argv[4] if len(sys.argv) >= 5 and sys.argv[4] else ""

_SAFE_MIN_PATH = ((_NATIVE_LIB_DIR + ":/system/bin") if _NATIVE_LIB_DIR else "/system/bin")
os.environ["PATH"] = _SAFE_MIN_PATH
os.environ.setdefault("COLUMNS", "120")
os.environ.setdefault("LINES", "40")
os.environ.setdefault("TERM", "dumb")
os.environ.setdefault("NO_COLOR", "1")

if _CACHE_DIR:
    try:
        os.makedirs(_CACHE_DIR, exist_ok=True)
        os.environ["TMPDIR"] = _CACHE_DIR
        os.environ["TMP"] = _CACHE_DIR
        os.environ["TEMP"] = _CACHE_DIR
        os.environ["HOME"] = _CACHE_DIR
        os.environ["PWD"] = _CACHE_DIR
        os.environ["XDG_CACHE_HOME"] = _CACHE_DIR
        os.environ["XDG_CONFIG_HOME"] = _CACHE_DIR
        os.chdir(_CACHE_DIR)
    except OSError:
        pass

if _ytdlp_zip not in sys.path:
    sys.path.insert(0, _ytdlp_zip)

import yt_dlp


class _SilentLogger:
    def debug(self, msg):
        pass

    def info(self, msg):
        pass

    def warning(self, msg):
        pass

    def error(self, msg):
        pass


_SLIM_KEYS = (
    "id",
    "title",
    "duration",
    "thumbnail",
    "webpage_url",
    "uploader",
    "channel",
    "formats",
)
_SILENT_LOGGER = _SilentLogger()
_MEM_CACHE = {}
_MEM_CACHE_MAX = 128
_PREPROCESSED_CACHE = {}
_PREPROCESSED_CACHE_MAX = 16
_EJS_SOLVE_CACHE = {}
_EJS_SOLVE_CACHE_MAX = 256
_PERSISTENT_PLAYER_CACHE = {}
_PERSISTENT_PLAYER_CACHE_MAX = 16
_PERSISTENT_CODE_CACHE = {}
_PERSISTENT_CODE_CACHE_MAX = 32
_PLAYER_SHA256_TO_HASH = {}
_LAST_UNHASHED_BUNDLE_SHA256 = ""
_LOGGED_CACHE_EVENTS = set()
_LAST_URL_PLAYER_HASH = ""
_REQ_EJS_STATE = {"cache": "none", "qjs_calls": 0, "qjs_ms": 0, "bundle_bytes": 0}
_JSON_DECODER = json.JSONDecoder()
_PLAYER_HASH_RE = re.compile(r"(?:player/|/)([0-9a-f]{8})(?:/|_|-|\.|\x22|'|$)", re.IGNORECASE)
_SIGFUNC_KEY_HASH_RE = re.compile(r"^([0-9a-f]{8})(?:[-_].*)?$", re.IGNORECASE)
_HEX_HASH_RE = re.compile(r"\b([0-9a-f]{8})\b", re.IGNORECASE)
_EJS_TYPE_RE = re.compile(r'"type"\s*:\s*"(?:player|preprocessed)"')
_QJS_BASENAMES = ("libqjs.so", "qjs")
_EJS_MAX_SCRIPT_FILE_BYTES = 12 * 1024 * 1024
_EJS_INDEX_FILENAME = "ejs_bundle_index.json"
_EJS_SHARED_DIR = os.path.join(_APP_CACHE_DIR, "ytdlp_ejs_bundles") if _APP_CACHE_DIR else ""
_EJS_LOCK_DIR = _EJS_SHARED_DIR or _CACHE_DIR or _APP_CACHE_DIR or tempfile.gettempdir()
_EJS_BUNDLE_MAX_AGE_SECS = 14 * 24 * 60 * 60
_EJS_BUNDLE_KEEP_NEWEST = 4


def _log_cache_once(event_key, message):
    if event_key in _LOGGED_CACHE_EVENTS:
        return
    if len(_LOGGED_CACHE_EVENTS) >= 256:
        _LOGGED_CACHE_EVENTS.clear()
    _LOGGED_CACHE_EVENTS.add(event_key)
    try:
        sys.stderr.write("__OFA_CACHE__:" + message + "\n")
        sys.stderr.flush()
    except Exception:
        pass


def _extract_player_hash(*candidates):
    for item in candidates:
        if not item:
            continue
        s = str(item).strip()
        if not s or len(s) > 512:
            continue
        m = _PLAYER_HASH_RE.search(s)
        if m:
            return m.group(1).lower()
    for item in candidates:
        if not item:
            continue
        s = str(item).strip()
        if not s or len(s) > 128:
            continue
        # Never regex-scan JavaScript bodies for arbitrary 8-hex literals.
        if any(tok in s for tok in ("\n", "\r", ";", "{", "}", "function", "var ")):
            continue
        m = _SIGFUNC_KEY_HASH_RE.match(s)
        if m:
            return m.group(1).lower()
        low = s.lower()
        if "nsig" in low or "ejs" in low or "sigfunc" in low or "player" in low:
            m2 = _HEX_HASH_RE.search(s)
            if m2:
                return m2.group(1).lower()
    return ""


def _atomic_write_text(path, content):
    if not path or not content:
        return False
    parent = os.path.dirname(path)
    if parent:
        os.makedirs(parent, exist_ok=True)
    tmp_path = path + ".tmp." + str(os.getpid()) + "." + str(time.time_ns())
    try:
        with open(tmp_path, "w", encoding="utf-8") as fh:
            fh.write(content)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp_path, path)
        return True
    except Exception:
        try:
            os.unlink(tmp_path)
        except Exception:
            pass
        raise


def _ejs_bundle_dirs():
    dirs = []
    for d in (_EJS_SHARED_DIR, _APP_CACHE_DIR, _CACHE_DIR):
        if d and d not in dirs:
            dirs.append(d)
    return dirs


def _evict_old_ejs_bundles(directory):
    if not directory or not os.path.isdir(directory):
        return
    try:
        now = time.time()
        groups = {}
        for fn in os.listdir(directory):
            if fn == _EJS_INDEX_FILENAME or fn.startswith(".ofa_ejs_") or fn.endswith(".lock"):
                continue
            key = ""
            if fn.startswith("oneforall_ejs_bundle_") and fn.endswith(".json"):
                key = fn[len("oneforall_ejs_bundle_"):-len(".json")]
            elif fn.startswith("ejs_bundle_") and fn.endswith(".js"):
                key = fn[len("ejs_bundle_"):-len(".js")]
            if not key:
                continue
            full = os.path.join(directory, fn)
            try:
                mt = os.path.getmtime(full)
            except Exception:
                continue
            entry = groups.setdefault(key, {"mtime": mt, "paths": []})
            if mt > entry["mtime"]:
                entry["mtime"] = mt
            entry["paths"].append(full)
        ordered = sorted(groups.items(), key=lambda item: item[1]["mtime"], reverse=True)
        for idx, (_key, info) in enumerate(ordered):
            if idx < _EJS_BUNDLE_KEEP_NEWEST:
                continue
            if (now - info["mtime"]) >= _EJS_BUNDLE_MAX_AGE_SECS or idx >= (_EJS_BUNDLE_KEEP_NEWEST * 3):
                for p in info["paths"]:
                    try:
                        os.unlink(p)
                    except Exception:
                        pass
    except Exception:
        pass


def _read_ejs_bundle_index(directory):
    idx_path = os.path.join(directory, _EJS_INDEX_FILENAME)
    if not os.path.isfile(idx_path):
        return {"by_key": {}}
    try:
        with open(idx_path, "r", encoding="utf-8") as fh:
            data = json.load(fh)
        if isinstance(data, dict) and isinstance(data.get("by_key"), dict):
            return data
    except Exception:
        pass
    return {"by_key": {}}


def _update_ejs_bundle_index(directory, aliases, primary_key, sha256_key, json_name, js_name):
    idx = _read_ejs_bundle_index(directory)
    by_key = idx.setdefault("by_key", {})
    entry = {
        "player_hash": primary_key,
        "sha256": sha256_key or "",
        "json": json_name,
        "js": js_name,
    }
    for alias in aliases:
        clean = str(alias or "").strip().lower()
        if clean:
            by_key[clean] = entry
    # Keep index bounded.
    if len(by_key) > 64:
        for old_key in list(by_key.keys())[:-64]:
            by_key.pop(old_key, None)
    idx["latest"] = entry
    idx_path = os.path.join(directory, _EJS_INDEX_FILENAME)
    try:
        _atomic_write_text(idx_path, json.dumps(idx, ensure_ascii=False, separators=(",", ":")))
    except Exception:
        pass


def _load_ejs_bundle(*keys):
    for raw_key in keys:
        key = str(raw_key or "").strip().lower()
        if not key:
            continue
        cached = _PREPROCESSED_CACHE.get(key)
        if isinstance(cached, dict) and cached.get("preprocessed_player"):
            return cached, key
        for d in _ejs_bundle_dirs():
            candidate_names = ["oneforall_ejs_bundle_" + key + ".json"]
            idx = _read_ejs_bundle_index(d)
            mapped = idx.get("by_key", {}).get(key)
            if isinstance(mapped, dict):
                mapped_json = str(mapped.get("json") or "").strip()
                if mapped_json and mapped_json not in candidate_names:
                    candidate_names.insert(0, mapped_json)
            for fname in candidate_names:
                path = os.path.join(d, fname)
                if not os.path.isfile(path):
                    continue
                try:
                    with open(path, "r", encoding="utf-8") as fh:
                        obj = json.load(fh)
                    pre = obj.get("preprocessed_player") if isinstance(obj, dict) else None
                    if isinstance(pre, str) and len(pre) >= 64:
                        if len(_PREPROCESSED_CACHE) >= _PREPROCESSED_CACHE_MAX:
                            _PREPROCESSED_CACHE.pop(next(iter(_PREPROCESSED_CACHE)), None)
                        _PREPROCESSED_CACHE[key] = obj
                        _log_cache_once(
                            ("ejs_bundle_disk_hit", key),
                            "ejs_bundle_disk_hit player=" + key + " bytes=" + str(len(pre)),
                        )
                        return obj, key
                except Exception:
                    continue
    return None, ""


def _ejs_bundle_exists_on_disk(*keys):
    for raw_key in keys:
        key = str(raw_key or "").strip().lower()
        if not key:
            continue
        if key in _PREPROCESSED_CACHE:
            return True
        for d in _ejs_bundle_dirs():
            if os.path.isfile(os.path.join(d, "oneforall_ejs_bundle_" + key + ".json")):
                return True
            idx = _read_ejs_bundle_index(d)
            mapped = idx.get("by_key", {}).get(key)
            if isinstance(mapped, dict):
                mapped_json = str(mapped.get("json") or "").strip()
                if mapped_json and os.path.isfile(os.path.join(d, mapped_json)):
                    return True
    return False


def _store_ejs_bundle(player_hash, sha256_key, pre_js, preamble, suffix):
    global _LAST_UNHASHED_BUNDLE_SHA256
    if not isinstance(pre_js, str) or len(pre_js) < 64:
        return 0
    clean_hash = str(player_hash or "").strip().lower()
    clean_sha = str(sha256_key or "").strip().lower()
    primary_key = clean_hash or clean_sha
    if not primary_key:
        return 0
    if clean_hash and clean_sha:
        _PLAYER_SHA256_TO_HASH[clean_sha] = clean_hash
        if _LAST_UNHASHED_BUNDLE_SHA256 == clean_sha:
            _LAST_UNHASHED_BUNDLE_SHA256 = ""
    elif clean_sha and not clean_hash:
        _LAST_UNHASHED_BUNDLE_SHA256 = clean_sha
    bundle = {
        "player_hash": primary_key,
        "player_sha256": clean_sha,
        "preprocessed_player": pre_js,
        "solver_preamble": preamble or "",
        "solver_call_template": suffix or "",
    }
    encoded = json.dumps(bundle, ensure_ascii=False, separators=(",", ":"))
    aliases = [primary_key]
    if clean_sha and clean_sha not in aliases:
        aliases.append(clean_sha)
    primary_json_name = "oneforall_ejs_bundle_" + primary_key + ".json"
    primary_js_name = "ejs_bundle_" + primary_key + ".js"
    for alias in aliases:
        if len(_PREPROCESSED_CACHE) >= _PREPROCESSED_CACHE_MAX and alias not in _PREPROCESSED_CACHE:
            _PREPROCESSED_CACHE.pop(next(iter(_PREPROCESSED_CACHE)), None)
        _PREPROCESSED_CACHE[alias] = bundle
    for d in _ejs_bundle_dirs():
        if d == _EJS_SHARED_DIR and d:
            try:
                os.makedirs(d, exist_ok=True)
            except Exception:
                continue
        if not os.path.isdir(d):
            continue
        for alias in aliases:
            out_json = os.path.join(d, "oneforall_ejs_bundle_" + alias + ".json")
            out_js = os.path.join(d, "ejs_bundle_" + alias + ".js")
            try:
                _atomic_write_text(out_json, encoded)
            except Exception:
                pass
            try:
                _atomic_write_text(out_js, pre_js)
            except Exception:
                pass
        _update_ejs_bundle_index(d, aliases, primary_key, clean_sha, primary_json_name, primary_js_name)
        if d == _EJS_SHARED_DIR:
            _evict_old_ejs_bundles(d)
    _log_cache_once(
        ("ejs_bundle_store", primary_key),
        "ejs_bundle_store player=" + primary_key + " bytes=" + str(len(pre_js)) + " preamble=" + str(len(preamble or "")),
    )
    return len(pre_js)


def _alias_bundle_to_player_hash(player_hash):
    global _LAST_UNHASHED_BUNDLE_SHA256
    clean = str(player_hash or "").strip().lower()
    if not clean or clean in _PREPROCESSED_CACHE:
        return
    target_sha = ""
    for sha_key, mapped_hash in list(_PLAYER_SHA256_TO_HASH.items()):
        if mapped_hash == clean:
            target_sha = sha_key
            break
    if not target_sha and _LAST_UNHASHED_BUNDLE_SHA256:
        target_sha = _LAST_UNHASHED_BUNDLE_SHA256
    if not target_sha:
        return
    bundle = _PREPROCESSED_CACHE.get(target_sha)
    if not (isinstance(bundle, dict) and bundle.get("preprocessed_player")):
        bundle, _ = _load_ejs_bundle(target_sha)
    if isinstance(bundle, dict) and bundle.get("preprocessed_player"):
        _LAST_UNHASHED_BUNDLE_SHA256 = ""
        _store_ejs_bundle(
            clean,
            target_sha,
            bundle.get("preprocessed_player", ""),
            bundle.get("solver_preamble", ""),
            bundle.get("solver_call_template", ""),
        )


def _is_qjs_invocation(cmd_args):
    if not cmd_args:
        return False
    first = ""
    if isinstance(cmd_args, (list, tuple)):
        first = str(cmd_args[0] or "")
    elif isinstance(cmd_args, (str, os.PathLike)):
        s = str(cmd_args).strip()
        first = s.split()[0] if s else ""
    if not first:
        return False
    base = os.path.basename(first.strip('"').strip("'")).lower()
    return base in _QJS_BASENAMES or base.startswith("libqjs.so")


def _ejs_preprocess_lock_path(lock_key):
    safe_key = re.sub(r"[^0-9a-fA-F_-]", "", str(lock_key or "").strip().lower())[:32] or "global"
    return os.path.join(_EJS_LOCK_DIR, ".ofa_ejs_" + safe_key + ".lock")


@contextlib.contextmanager
def _ejs_preprocess_lock(lock_key):
    fh = None
    try:
        if fcntl is not None and _EJS_LOCK_DIR:
            os.makedirs(_EJS_LOCK_DIR, exist_ok=True)
            fh = open(_ejs_preprocess_lock_path(lock_key), "a+", encoding="utf-8")
            fcntl.flock(fh.fileno(), fcntl.LOCK_EX)
        yield
    finally:
        if fh is not None:
            try:
                if fcntl is not None:
                    fcntl.flock(fh.fileno(), fcntl.LOCK_UN)
            except Exception:
                pass
            try:
                fh.close()
            except Exception:
                pass


def _extract_embedded_ejs_request(text):
    if not text:
        return None
    stripped = text.lstrip()
    if stripped.startswith("{"):
        lead = len(text) - len(stripped)
        try:
            obj, end_idx = _JSON_DECODER.raw_decode(text, lead)
            if isinstance(obj, dict) and obj.get("type") in ("player", "preprocessed"):
                return obj, text[:lead], text[end_idx:]
        except Exception:
            pass
    for m in _EJS_TYPE_RE.finditer(text):
        search_end = m.start()
        for _ in range(16):
            brace_idx = text.rfind("{", 0, search_end)
            if brace_idx < 0:
                break
            try:
                obj, end_idx = _JSON_DECODER.raw_decode(text, brace_idx)
                if isinstance(obj, dict) and obj.get("type") in ("player", "preprocessed"):
                    return obj, text[:brace_idx], text[end_idx:]
            except Exception:
                pass
            search_end = brace_idx
    return None


def _extract_json_object_from_stdout(text):
    if not text:
        return None
    fallback = None
    start = 0
    while True:
        brace_idx = text.find("{", start)
        if brace_idx < 0:
            break
        try:
            obj, end_idx = _JSON_DECODER.raw_decode(text, brace_idx)
            if isinstance(obj, dict):
                if "responses" in obj or "preprocessed_player" in obj:
                    return obj
                fallback = obj
                start = max(end_idx, brace_idx + 1)
                continue
        except Exception:
            pass
        start = brace_idx + 1
    return fallback


def _read_preamble_from_args(cmd_args):
    if not isinstance(cmd_args, (list, tuple)):
        return ""
    parts = []
    for item in cmd_args[1:]:
        s = str(item or "")
        if not s or s.startswith("-") or len(s) > 512:
            continue
        if s.endswith(".js") and os.path.isfile(s):
            try:
                sz = os.path.getsize(s)
                if 64 <= sz <= 4 * 1024 * 1024:
                    with open(s, "r", encoding="utf-8", errors="ignore") as fh:
                        parts.append(fh.read())
            except Exception:
                pass
    return "\n".join(parts)


def _find_qjs_script_file_arg(cmd_args):
    if not isinstance(cmd_args, (list, tuple)):
        return -1, ""
    for idx in range(1, len(cmd_args)):
        s = str(cmd_args[idx] or "")
        if not s or s.startswith("-") or len(s) > 512:
            continue
        if s.endswith(".js") and os.path.isfile(s):
            try:
                sz = os.path.getsize(s)
                if 256 <= sz <= _EJS_MAX_SCRIPT_FILE_BYTES:
                    return idx, s
            except Exception:
                pass
    return -1, ""


def _solved_cache_path(player_key):
    safe_key = re.sub(r"[^0-9a-fA-F_-]", "", str(player_key or "").strip().lower())[:32]
    if not safe_key or not _CACHE_DIR:
        return ""
    return os.path.join(_CACHE_DIR, "oneforall_ejs_solved_" + safe_key + ".json")


def _load_solved_cache_for_key(player_key):
    if not player_key:
        return {}
    if player_key in _EJS_SOLVE_CACHE:
        return _EJS_SOLVE_CACHE[player_key]
    path = _solved_cache_path(player_key)
    if path and os.path.isfile(path):
        try:
            with open(path, "r", encoding="utf-8") as fh:
                loaded = json.load(fh)
            if isinstance(loaded, dict):
                if len(_EJS_SOLVE_CACHE) >= _EJS_SOLVE_CACHE_MAX:
                    _EJS_SOLVE_CACHE.pop(next(iter(_EJS_SOLVE_CACHE)), None)
                _EJS_SOLVE_CACHE[player_key] = loaded
                return loaded
        except Exception:
            pass
    bucket = {}
    if len(_EJS_SOLVE_CACHE) >= _EJS_SOLVE_CACHE_MAX:
        _EJS_SOLVE_CACHE.pop(next(iter(_EJS_SOLVE_CACHE)), None)
    _EJS_SOLVE_CACHE[player_key] = bucket
    return bucket


def _save_solved_cache_for_key(player_key, bucket):
    if not player_key or not isinstance(bucket, dict) or not bucket:
        return
    path = _solved_cache_path(player_key)
    if not path:
        return
    try:
        _atomic_write_text(path, json.dumps(bucket, ensure_ascii=False, separators=(",", ":")))
    except Exception:
        pass


def _lookup_cached_ejs_response(player_key, requests):
    if not player_key or not isinstance(requests, list) or not requests:
        return None
    bucket = _load_solved_cache_for_key(player_key)
    if not bucket:
        return None
    responses = []
    for req in requests:
        if not isinstance(req, dict):
            return None
        rtype = str(req.get("type") or "")
        challenges = req.get("challenges")
        if rtype not in ("n", "sig") or not isinstance(challenges, list) or not challenges:
            return None
        data_out = {}
        for ch in challenges:
            ckey = rtype + ":" + str(ch)
            if ckey not in bucket:
                return None
            data_out[str(ch)] = bucket[ckey]
        responses.append({"type": "result", "data": data_out})
    return {"type": "result", "responses": responses}


def _record_solved_ejs_response(player_key, requests, out_obj):
    if not player_key or not isinstance(requests, list) or not isinstance(out_obj, dict):
        return
    responses = out_obj.get("responses")
    if not isinstance(responses, list):
        return
    bucket = _load_solved_cache_for_key(player_key)
    changed = False
    for idx, resp in enumerate(responses):
        if idx >= len(requests) or not isinstance(resp, dict) or resp.get("type") == "error":
            continue
        req = requests[idx]
        if not isinstance(req, dict):
            continue
        rtype = str(req.get("type") or "")
        data = resp.get("data")
        if rtype not in ("n", "sig") or not isinstance(data, dict):
            continue
        for k, v in data.items():
            if isinstance(v, str) and v and (rtype != "n" or (v != k and not v.startswith("enhanced_except_"))):
                ckey = rtype + ":" + str(k)
                if bucket.get(ckey) != v:
                    bucket[ckey] = v
                    changed = True
    if changed:
        _save_solved_cache_for_key(player_key, bucket)


def _rewrite_qjs_input(raw_input, cmd_args):
    if raw_input is None:
        return raw_input, None, None
    was_bytes = isinstance(raw_input, (bytes, bytearray))
    try:
        text = raw_input.decode("utf-8", "ignore") if was_bytes else str(raw_input)
    except Exception:
        return raw_input, None, None
    if '"type"' not in text:
        _log_cache_once(
            ("qjs_diag_notype", len(text) > 0),
            "qjs_diag no_type_token input_len=" + str(len(text)) + " args=" + str(len(cmd_args) if isinstance(cmd_args, (list, tuple)) else 0),
        )
        return raw_input, None, None
    extracted = _extract_embedded_ejs_request(text)
    if not extracted:
        _log_cache_once(
            ("qjs_diag_noextract",),
            "qjs_diag extract_miss input_len=" + str(len(text)) + " has_player=" + str('"player"' in text) + " has_pre=" + str('"preprocessed_player"' in text),
        )
        return raw_input, None, None
    obj, preamble, suffix = extracted
    req_type = obj.get("type")
    requests = obj.get("requests") if isinstance(obj.get("requests"), list) else []
    if req_type == "preprocessed":
        pre_js = str(obj.get("preprocessed_player") or "")
        pre_len = len(pre_js)
        sha_key = hashlib.sha256(pre_js.encode("utf-8", "ignore")).hexdigest()[:16] if pre_len >= 64 else ""
        p_hash = _extract_player_hash(obj.get("player_url"), _LAST_URL_PLAYER_HASH)
        primary_key = p_hash or sha_key
        if _REQ_EJS_STATE["cache"] == "none":
            _REQ_EJS_STATE["cache"] = "hit"
        if pre_len > _REQ_EJS_STATE["bundle_bytes"]:
            _REQ_EJS_STATE["bundle_bytes"] = pre_len
        if pre_len >= 64 and not _ejs_bundle_exists_on_disk(p_hash, sha_key):
            effective_preamble = preamble if len(preamble.strip()) >= 64 else _read_preamble_from_args(cmd_args)
            if effective_preamble or suffix:
                _store_ejs_bundle(p_hash, sha_key, pre_js, effective_preamble, suffix)
        cached_resp = _lookup_cached_ejs_response(primary_key, requests)
        meta = {
            "player_hash": p_hash,
            "sha256_key": sha_key,
            "primary_key": primary_key,
            "requests": requests,
            "preamble": preamble if len(preamble.strip()) >= 64 else _read_preamble_from_args(cmd_args),
            "suffix": suffix,
        }
        return raw_input, meta, cached_resp

    raw_player = obj.get("player")
    if req_type != "player" or not isinstance(raw_player, str) or len(raw_player) < 1024:
        _log_cache_once(
            ("qjs_diag_skip", str(req_type)),
            "qjs_diag skip req_type=" + str(req_type) + " player_len=" + str(len(raw_player) if isinstance(raw_player, str) else -1),
        )
        return raw_input, None, None

    sha256_key = hashlib.sha256(raw_player.encode("utf-8", "ignore")).hexdigest()[:16]
    player_hash = _extract_player_hash(obj.get("player_url"), _LAST_URL_PLAYER_HASH)
    primary_key = player_hash or sha256_key
    if player_hash:
        _PLAYER_SHA256_TO_HASH[sha256_key] = player_hash

    cached_resp = _lookup_cached_ejs_response(primary_key, requests)
    if cached_resp is None and sha256_key != primary_key:
        cached_resp = _lookup_cached_ejs_response(sha256_key, requests)

    cached_bundle, hit_key = _load_ejs_bundle(player_hash, sha256_key)
    effective_preamble = preamble if len(preamble.strip()) >= 64 else _read_preamble_from_args(cmd_args)
    if cached_bundle is not None:
        pre_js = cached_bundle.get("preprocessed_player", "")
        obj["type"] = "preprocessed"
        obj["preprocessed_player"] = pre_js
        obj.pop("player", None)
        obj.pop("output_preprocessed", None)
        new_text = preamble + json.dumps(obj, ensure_ascii=False, separators=(",", ":")) + suffix
        _REQ_EJS_STATE["cache"] = "hit"
        if len(pre_js) > _REQ_EJS_STATE["bundle_bytes"]:
            _REQ_EJS_STATE["bundle_bytes"] = len(pre_js)
        _log_cache_once(
            ("ejs_qjs_hit", hit_key),
            "ejs_qjs_hit player=" + hit_key + " bytes=" + str(len(pre_js)),
        )
        meta = {
            "player_hash": player_hash,
            "sha256_key": sha256_key,
            "primary_key": hit_key or primary_key,
            "requests": requests,
            "preamble": cached_bundle.get("solver_preamble") or effective_preamble,
            "suffix": cached_bundle.get("solver_call_template") or suffix,
        }
        return (new_text.encode("utf-8") if was_bytes else new_text), meta, cached_resp

    # Cache miss: request preprocessed_player so QuickJS returns the compiled AST once.
    obj["output_preprocessed"] = True
    new_text = preamble + json.dumps(obj, ensure_ascii=False, separators=(",", ":")) + suffix
    _REQ_EJS_STATE["cache"] = "miss"
    meta = {
        "player_hash": player_hash,
        "sha256_key": sha256_key,
        "primary_key": primary_key,
        "requests": requests,
        "preamble": effective_preamble,
        "suffix": suffix,
    }
    return (new_text.encode("utf-8") if was_bytes else new_text), meta, cached_resp


def _capture_qjs_output(stdout_data, meta):
    if stdout_data is None:
        return
    try:
        out_text = stdout_data.decode("utf-8", "ignore") if isinstance(stdout_data, (bytes, bytearray)) else str(stdout_data)
    except Exception:
        return
    out_obj = _extract_json_object_from_stdout(out_text)
    if not isinstance(out_obj, dict):
        if meta is not None:
            _log_cache_once(
                ("qjs_diag_nojson_out",),
                "qjs_diag stdout_no_json len=" + str(len(out_text)),
            )
        return
    pre_out = out_obj.get("preprocessed_player")
    if isinstance(pre_out, str) and len(pre_out) >= 64:
        p_hash = (meta.get("player_hash") if meta else "") or _LAST_URL_PLAYER_HASH
        sha_key = (meta.get("sha256_key") if meta else "") or hashlib.sha256(pre_out.encode("utf-8", "ignore")).hexdigest()[:16]
        preamble = (meta.get("preamble") if meta else "") or ""
        suffix = (meta.get("suffix") if meta else "") or ""
        stored_len = _store_ejs_bundle(p_hash, sha_key, pre_out, preamble, suffix)
        if stored_len > _REQ_EJS_STATE["bundle_bytes"]:
            _REQ_EJS_STATE["bundle_bytes"] = stored_len
    elif meta is not None:
        _log_cache_once(
            ("qjs_diag_out_keys", tuple(sorted(out_obj.keys()))),
            "qjs_diag stdout_keys=" + ",".join(sorted(str(k) for k in out_obj.keys())[:8]) + " out_len=" + str(len(out_text)),
        )
    if meta is not None:
        p_key = meta.get("primary_key") or meta.get("player_hash") or _LAST_URL_PLAYER_HASH
        if p_key:
            _record_solved_ejs_response(p_key, meta.get("requests"), out_obj)
        s_key = meta.get("sha256_key")
        if s_key and s_key != p_key:
            _record_solved_ejs_response(s_key, meta.get("requests"), out_obj)


def _build_rust_n_solver_js(data):
    payload = data.get("data", data) if isinstance(data, dict) else data
    if isinstance(payload, list) and len(payload) == 2:
        args, code = payload[0], payload[1]
        if isinstance(args, list) and isinstance(code, str) and code.strip():
            clean_args = [str(a).strip() for a in args if str(a).strip()]
            if clean_args:
                return "var __ofa_n = function(" + ",".join(clean_args) + "){" + code.strip() + "};\n"
    if isinstance(payload, dict):
        args = payload.get("args")
        code = payload.get("code")
        if isinstance(args, list) and isinstance(code, str) and code.strip():
            clean_args = [str(a).strip() for a in args if str(a).strip()]
            if clean_args:
                return "var __ofa_n = function(" + ",".join(clean_args) + "){" + code.strip() + "};\n"
        for field in ("preprocessed", "script", "solver", "code", "n"):
            val = payload.get(field)
            if isinstance(val, str) and len(val) >= 64:
                if any(tok in val for tok in ("exportedRawValues", "module.exports", "exports.n", "function n(", "__ofa_n")):
                    return val.strip() + "\n"
    if isinstance(payload, str) and len(payload) >= 64:
        if any(tok in payload for tok in ("exportedRawValues", "module.exports", "exports.n", "function n(", "__ofa_n")):
            return payload.strip() + "\n"
    return ""


def _maybe_export_ejs_n_solver(section, key, data):
    global _LAST_URL_PLAYER_HASH
    sec_l = str(section or "").lower()
    if "ejs" not in sec_l and "nsig" not in sec_l and "sigfunc" not in sec_l:
        return
    player_hash = _extract_player_hash(key, data if isinstance(data, str) else "")
    if player_hash:
        _LAST_URL_PLAYER_HASH = player_hash
        _alias_bundle_to_player_hash(player_hash)
    if not _APP_CACHE_DIR or not os.path.isdir(_APP_CACHE_DIR) or not player_hash:
        return
    solver_js = _build_rust_n_solver_js(data)
    if not solver_js:
        return
    out_path = os.path.join(_APP_CACHE_DIR, "oneforall_ejs_n_" + player_hash + ".js")
    try:
        if os.path.isfile(out_path) and os.path.getsize(out_path) == len(solver_js.encode("utf-8")):
            return
        if _atomic_write_text(out_path, solver_js):
            _log_cache_once(
                ("export_rust", player_hash, len(solver_js)),
                "export_rust player=" + player_hash + " file=oneforall_ejs_n_" + player_hash + ".js bytes=" + str(len(solver_js)),
            )
    except Exception:
        pass


def _install_cache_and_ejs_hooks():
    try:
        from yt_dlp.cache import Cache as _YtdlpCache
        if not getattr(_YtdlpCache, "_ofa_hooked", False):
            _orig_load = _YtdlpCache.load
            _orig_store = _YtdlpCache.store

            def _ofa_load(self, section, key, *args, **kwargs):
                ckey = (str(section), str(key))
                if ckey in _MEM_CACHE:
                    val = _MEM_CACHE[ckey]
                    if val is not None:
                        _log_cache_once(
                            ("mem_hit", ckey[0], ckey[1]),
                            "mem_hit section=" + ckey[0] + " key=" + ckey[1][:64],
                        )
                        return val
                val = _orig_load(self, section, key, *args, **kwargs)
                if val is not None:
                    if len(_MEM_CACHE) >= _MEM_CACHE_MAX:
                        _MEM_CACHE.pop(next(iter(_MEM_CACHE)), None)
                    _MEM_CACHE[ckey] = val
                    _log_cache_once(
                        ("disk_hit", ckey[0], ckey[1]),
                        "disk_hit section=" + ckey[0] + " key=" + ckey[1][:64],
                    )
                    _maybe_export_ejs_n_solver(ckey[0], ckey[1], val)
                else:
                    _log_cache_once(
                        ("miss", ckey[0], ckey[1]),
                        "miss section=" + ckey[0] + " key=" + ckey[1][:64],
                    )
                return val

            def _ofa_store(self, section, key, data, *args, **kwargs):
                ckey = (str(section), str(key))
                if len(_MEM_CACHE) >= _MEM_CACHE_MAX and ckey not in _MEM_CACHE:
                    _MEM_CACHE.pop(next(iter(_MEM_CACHE)), None)
                _MEM_CACHE[ckey] = data
                res = _orig_store(self, section, key, data, *args, **kwargs)
                _log_cache_once(
                    ("store", ckey[0], ckey[1]),
                    "store section=" + ckey[0] + " key=" + ckey[1][:64],
                )
                _maybe_export_ejs_n_solver(ckey[0], ckey[1], data)
                return res

            _YtdlpCache.load = _ofa_load
            _YtdlpCache.store = _ofa_store
            _YtdlpCache._ofa_hooked = True
    except Exception as exc:
        _log_cache_once(("cache_hook_err",), "cache_hook_err=" + str(exc)[:120])

    # Universal QuickJS subprocess hook: sanitizes env["PATH"] before execve(), intercepts both
    # stdin and .js script-file invocations, serializes cold AST preprocessing across slots via
    # fcntl.flock, caches solved n/sig responses, and captures preprocessed_player bundles once.
    try:
        def _wrap_popen_class(cls):
            if cls is None or getattr(cls, "_ofa_qjs_hooked", False):
                return
            _orig_init = cls.__init__
            _orig_comm = cls.communicate

            def _ofa_init(self, args, *pargs, **kwargs):
                temp_patched_js = None
                file_meta = None
                raw_script_saved = None
                script_was_cold = False
                qjs_cmd_args = None
                if _is_qjs_invocation(args):
                    env_arg = kwargs.get("env")
                    clean_env = dict(os.environ if env_arg is None else env_arg)
                    clean_env["PATH"] = _SAFE_MIN_PATH
                    clean_env["COLUMNS"] = "120"
                    clean_env["LINES"] = "40"
                    clean_env["TERM"] = "dumb"
                    clean_env["NO_COLOR"] = "1"
                    if _CACHE_DIR:
                        clean_env["HOME"] = _CACHE_DIR
                        clean_env["TMPDIR"] = _CACHE_DIR
                        clean_env["XDG_CACHE_HOME"] = _CACHE_DIR
                    kwargs["env"] = clean_env
                    if not kwargs.get("cwd") and _CACHE_DIR and os.path.isdir(_CACHE_DIR):
                        kwargs["cwd"] = _CACHE_DIR
                    if isinstance(args, (list, tuple)):
                        qjs_cmd_args = list(args)
                        arg_idx, script_file = _find_qjs_script_file_arg(args)
                        if arg_idx >= 1 and script_file:
                            try:
                                with open(script_file, "r", encoding="utf-8", errors="ignore") as sfh:
                                    raw_script = sfh.read()
                                patched_script, file_meta, _ = _rewrite_qjs_input(raw_script, args)
                                if _REQ_EJS_STATE["cache"] == "miss":
                                    script_was_cold = True
                                    raw_script_saved = raw_script
                                if patched_script != raw_script and _CACHE_DIR:
                                    fd, tmp_js = tempfile.mkstemp(prefix="ofa_qjs_", suffix=".js", dir=_CACHE_DIR)
                                    try:
                                        with os.fdopen(fd, "w", encoding="utf-8") as tfh:
                                            tfh.write(patched_script)
                                    except Exception:
                                        try:
                                            os.unlink(tmp_js)
                                        except Exception:
                                            pass
                                        raise
                                    temp_patched_js = tmp_js
                                    new_args = list(args)
                                    new_args[arg_idx] = tmp_js
                                    args = new_args if isinstance(args, list) else tuple(new_args)
                                    qjs_cmd_args = list(new_args)
                            except Exception:
                                file_meta = None
                                raw_script_saved = None
                                script_was_cold = False
                self._ofa_file_meta = file_meta
                self._ofa_temp_js = temp_patched_js
                self._ofa_raw_script = raw_script_saved
                self._ofa_script_was_cold = script_was_cold
                self._ofa_qjs_cmd_args = qjs_cmd_args
                self._ofa_qjs_env = kwargs.get("env")
                self._ofa_qjs_cwd = kwargs.get("cwd")
                try:
                    _orig_init(self, args, *pargs, **kwargs)
                except Exception:
                    if temp_patched_js:
                        try:
                            os.unlink(temp_patched_js)
                        except Exception:
                            pass
                        self._ofa_temp_js = None
                    raise

            def _ofa_communicate(self, input=None, timeout=None):
                if getattr(self, "_ofa_in_qjs_hook", False):
                    return _orig_comm(self, input=input, timeout=timeout)
                cmd_args = getattr(self, "args", None)
                if not _is_qjs_invocation(cmd_args):
                    return _orig_comm(self, input=input, timeout=timeout)
                self._ofa_in_qjs_hook = True
                t0 = time.monotonic()
                temp_js = getattr(self, "_ofa_temp_js", None)
                file_meta = getattr(self, "_ofa_file_meta", None)
                lock_key = (
                    (file_meta.get("player_hash") if file_meta else "")
                    or _LAST_URL_PLAYER_HASH
                    or "global"
                )
                qjs_timeout = min(timeout, 20) if timeout is not None else 20
                try:
                    with _ejs_preprocess_lock(lock_key):
                        if input is not None:
                            patched_input, meta, cached_resp = _rewrite_qjs_input(input, cmd_args)
                            if cached_resp is not None and _REQ_EJS_STATE["cache"] == "hit":
                                try:
                                    if getattr(self, "stdin", None) is not None:
                                        self.stdin.close()
                                except Exception:
                                    pass
                                try:
                                    self.terminate()
                                    self.wait(timeout=1)
                                except Exception:
                                    pass
                                cached_json = json.dumps(cached_resp, ensure_ascii=False, separators=(",", ":")) + "\n"
                                is_bytes = isinstance(input, (bytes, bytearray))
                                return (
                                    (cached_json.encode("utf-8") if is_bytes else cached_json),
                                    (b"" if is_bytes else ""),
                                )
                            try:
                                out, err = _orig_comm(self, input=patched_input, timeout=qjs_timeout)
                            except subprocess.TimeoutExpired:
                                try:
                                    self.kill()
                                    self.wait(timeout=1)
                                except Exception:
                                    pass
                                is_bytes = isinstance(input, (bytes, bytearray))
                                return (b"" if is_bytes else ""), (b"qjs_timeout" if is_bytes else "qjs_timeout")
                            _capture_qjs_output(out, meta)
                            return out, err
                        # Double-check shared disk cache inside flock for script-file invocations so
                        # slot=1 reuses the bundle slot=0 just finished compiling instead of spending ~22s again.
                        if getattr(self, "_ofa_script_was_cold", False):
                            saved_raw = getattr(self, "_ofa_raw_script", None)
                            saved_args = getattr(self, "_ofa_qjs_cmd_args", None)
                            if saved_raw and saved_args:
                                re_patched, re_meta, re_cached = _rewrite_qjs_input(saved_raw, saved_args)
                                if _REQ_EJS_STATE["cache"] == "hit":
                                    is_text = bool(getattr(self, "text_mode", False))
                                    try:
                                        self.terminate()
                                        self.wait(timeout=1)
                                    except Exception:
                                        pass
                                    if re_cached is not None:
                                        cached_json = json.dumps(re_cached, ensure_ascii=False, separators=(",", ":")) + "\n"
                                        return (
                                            (cached_json if is_text else cached_json.encode("utf-8")),
                                            ("" if is_text else b""),
                                        )
                                    fast_idx, _ = _find_qjs_script_file_arg(saved_args)
                                    if fast_idx >= 1 and _CACHE_DIR:
                                        fast_js = None
                                        try:
                                            fd, fast_js = tempfile.mkstemp(prefix="ofa_qjs_hit_", suffix=".js", dir=_CACHE_DIR)
                                            with os.fdopen(fd, "w", encoding="utf-8") as ffh:
                                                ffh.write(re_patched)
                                            run_args = list(saved_args)
                                            run_args[fast_idx] = fast_js
                                            try:
                                                proc = subprocess.run(
                                                    run_args,
                                                    capture_output=True,
                                                    text=is_text,
                                                    timeout=qjs_timeout,
                                                    cwd=getattr(self, "_ofa_qjs_cwd", None) or (_CACHE_DIR if os.path.isdir(_CACHE_DIR) else None),
                                                    env=getattr(self, "_ofa_qjs_env", None),
                                                )
                                                self.returncode = proc.returncode
                                                _capture_qjs_output(proc.stdout, re_meta)
                                                return proc.stdout, proc.stderr
                                            except subprocess.TimeoutExpired:
                                                self.returncode = -9
                                                return ("" if is_text else b""), ("qjs_timeout" if is_text else b"qjs_timeout")
                                        finally:
                                            if fast_js:
                                                try:
                                                    os.unlink(fast_js)
                                                except Exception:
                                                    pass
                        try:
                            out, err = _orig_comm(self, input=None, timeout=qjs_timeout)
                        except subprocess.TimeoutExpired:
                            try:
                                self.kill()
                                self.wait(timeout=1)
                            except Exception:
                                pass
                            is_text = bool(getattr(self, "text_mode", False))
                            return ("" if is_text else b""), ("qjs_timeout" if is_text else b"qjs_timeout")
                        _capture_qjs_output(out, file_meta)
                        return out, err
                finally:
                    if temp_js:
                        try:
                            os.unlink(temp_js)
                        except Exception:
                            pass
                        self._ofa_temp_js = None
                    self._ofa_raw_script = None
                    self._ofa_script_was_cold = False
                    elapsed_ms = int((time.monotonic() - t0) * 1000)
                    _REQ_EJS_STATE["qjs_calls"] += 1
                    _REQ_EJS_STATE["qjs_ms"] += elapsed_ms
                    self._ofa_in_qjs_hook = False

            cls.__init__ = _ofa_init
            cls.communicate = _ofa_communicate
            cls._ofa_qjs_hooked = True

        _wrap_popen_class(subprocess.Popen)
        try:
            from yt_dlp.utils import Popen as _YtDlpPopen
            if _YtDlpPopen is not subprocess.Popen and (
                "communicate" in _YtDlpPopen.__dict__ or "__init__" in _YtDlpPopen.__dict__
            ):
                _wrap_popen_class(_YtDlpPopen)
        except Exception:
            pass
    except Exception as exc:
        _log_cache_once(("qjs_hook_err",), "qjs_hook_err=" + str(exc)[:120])

    # Hook YoutubeIE player URL loading so _LAST_URL_PLAYER_HASH is known before QuickJS executes.
    try:
        from yt_dlp.extractor.youtube._video import YoutubeIE as _YtIE
        if not getattr(_YtIE, "_ofa_player_hooked", False):
            for _meth_name in ("_load_player", "_download_player_url", "_extract_player_url"):
                if hasattr(_YtIE, _meth_name):
                    _orig_m = getattr(_YtIE, _meth_name)

                    def _make_player_wrapper(_fn):
                        def _wrapped(self, *args, **kwargs):
                            global _LAST_URL_PLAYER_HASH
                            for _a in args:
                                _h = _extract_player_hash(_a)
                                if _h:
                                    _LAST_URL_PLAYER_HASH = _h
                                    _alias_bundle_to_player_hash(_h)
                                    break
                            _res = _fn(self, *args, **kwargs)
                            if isinstance(_res, str):
                                _h2 = _extract_player_hash(_res)
                                if _h2:
                                    _LAST_URL_PLAYER_HASH = _h2
                                    _alias_bundle_to_player_hash(_h2)
                            return _res
                        return _wrapped

                    setattr(_YtIE, _meth_name, _make_player_wrapper(_orig_m))
            _YtIE._ofa_player_hooked = True
    except Exception:
        pass


_install_cache_and_ejs_hooks()


def _write_line(line):
    sys.stdout.write(line)
    sys.stdout.write("\n")
    sys.stdout.flush()


def _sanitize_error_line(err_text):
    clean = " ".join(str(err_text or "").replace("\r", " ").split())
    return clean[:400]


def _handle_prewarm_ejs(req):
    req_id = str(req.get("id") or "")
    player_hash = str(req.get("player_hash") or "").strip().lower()
    player_js_path = str(req.get("player_js_path") or "").strip()
    qjs_path = str(req.get("qjs_path") or "").strip()
    if not player_hash or not player_js_path or not os.path.isfile(player_js_path):
        _write_line("__OFA_ERR__:" + req_id + ":missing player_js_path")
        return
    if not qjs_path or not os.path.isfile(qjs_path):
        _write_line("__OFA_ERR__:" + req_id + ":missing qjs_path")
        return
    try:
        with open(player_js_path, "r", encoding="utf-8", errors="ignore") as fh:
            raw_player = fh.read()
    except Exception as exc:
        _write_line("__OFA_ERR__:" + req_id + ":read player failed: " + _sanitize_error_line(exc))
        return
    if len(raw_player) < 1024:
        _write_line("__OFA_ERR__:" + req_id + ":player_js too small")
        return
    sha256_key = hashlib.sha256(raw_player.encode("utf-8", "ignore")).hexdigest()[:16]
    existing_bundle, _ = _load_ejs_bundle(player_hash, sha256_key)
    if existing_bundle is not None:
        pre_existing = existing_bundle.get("preprocessed_player") or ""
        if len(pre_existing) >= 64:
            _store_ejs_bundle(
                player_hash,
                sha256_key,
                pre_existing,
                existing_bundle.get("solver_preamble") or "",
                existing_bundle.get("solver_call_template") or "",
            )
            _write_line("__OFA_OK__:" + req_id)
            _write_line(json.dumps({"bytes": len(pre_existing), "cached": True}))
            return
    preamble_parts = []
    try:
        import yt_dlp_ejs as _ejs_mod
        _lib_fn = getattr(_ejs_mod, "get_lib_code", None)
        _core_fn = getattr(_ejs_mod, "get_core_code", None)
        if callable(_lib_fn):
            preamble_parts.append(str(_lib_fn() or ""))
        if callable(_core_fn):
            preamble_parts.append(str(_core_fn() or ""))
    except Exception:
        pass
    if not "".join(preamble_parts).strip():
        try:
            from yt_dlp.extractor.youtube.jsc._builtin.ejs import EJSBaseJCP as _EjsBase
            for _attr in ("_get_solver_lib", "_get_solver_core"):
                _m = getattr(_EjsBase, _attr, None)
                if callable(_m):
                    _val = _m()
                    if isinstance(_val, str) and _val.strip():
                        preamble_parts.append(_val)
        except Exception:
            pass
    if not "".join(preamble_parts).strip() and (_CACHE_DIR or _APP_CACHE_DIR):
        try:
            _ejs_roots = []
            for _cand_root in (
                _EJS_SHARED_DIR,
                os.path.join(_CACHE_DIR, "youtube-ejs") if _CACHE_DIR else "",
                os.path.join(_CACHE_DIR, "ejs") if _CACHE_DIR else "",
                os.path.join(_APP_CACHE_DIR, "ytdlp_cache", "youtube-ejs") if _APP_CACHE_DIR else "",
                os.path.join(_APP_CACHE_DIR, "ytdlp_cache", "ejs") if _APP_CACHE_DIR else "",
            ):
                if _cand_root and _cand_root not in _ejs_roots:
                    _ejs_roots.append(_cand_root)
            _seen_js = set()
            _lib_chunks = []
            _core_chunks = []
            _other_chunks = []
            for _root in _ejs_roots:
                if not os.path.isdir(_root):
                    continue
                for _dp, _dns, _fns in os.walk(_root):
                    for _fn in sorted(_fns):
                        _fl = _fn.lower()
                        if not _fl.endswith(".js") or _fl.startswith("ofa_prewarm_") or _fl.endswith(".player.js"):
                            continue
                        _full = os.path.join(_dp, _fn)
                        if _full in _seen_js or not os.path.isfile(_full):
                            continue
                        _seen_js.add(_full)
                        try:
                            if os.path.getsize(_full) < 64 or os.path.getsize(_full) > 8 * 1024 * 1024:
                                continue
                            with open(_full, "r", encoding="utf-8", errors="ignore") as _fh:
                                _code = _fh.read()
                            if len(_code.strip()) < 64:
                                continue
                            if "lib" in _fl:
                                _lib_chunks.append(_code)
                            elif "core" in _fl:
                                _core_chunks.append(_code)
                            elif "ejs" in _fl or "solver" in _fl:
                                _other_chunks.append(_code)
                        except Exception:
                            pass
            _found = _lib_chunks + _core_chunks + _other_chunks
            if _found:
                preamble_parts.extend(_found)
        except Exception:
            pass
    preamble = "\n".join(p for p in preamble_parts if p and p.strip())
    if len(preamble.strip()) < 64:
        _write_line("__OFA_ERR__:" + req_id + ":yt_dlp_ejs_pending")
        return
    req_obj = {
        "type": "player",
        "player": raw_player,
        "requests": [],
        "output_preprocessed": True,
    }
    suffix = ");\n"
    full_preamble = preamble + "\njsc("
    js_payload = full_preamble + json.dumps(req_obj, ensure_ascii=False, separators=(",", ":")) + suffix
    tmp_path = None
    try:
        fd, tmp_path = tempfile.mkstemp(prefix="ofa_prewarm_", suffix=".js", dir=(_CACHE_DIR if _CACHE_DIR and os.path.isdir(_CACHE_DIR) else None))
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(js_payload)
        proc = subprocess.run(
            [qjs_path, "--script", tmp_path],
            capture_output=True,
            text=True,
            timeout=20,
            cwd=(_CACHE_DIR if _CACHE_DIR and os.path.isdir(_CACHE_DIR) else None),
            env={
                "PATH": _SAFE_MIN_PATH,
                "HOME": _CACHE_DIR or "",
                "TMPDIR": _CACHE_DIR or "",
                "XDG_CACHE_HOME": _CACHE_DIR or "",
            },
        )
        out_obj = _extract_json_object_from_stdout(proc.stdout or "")
        pre_js = out_obj.get("preprocessed_player") if isinstance(out_obj, dict) else ""
        if isinstance(pre_js, str) and len(pre_js) >= 64:
            stored = _store_ejs_bundle(player_hash, sha256_key, pre_js, full_preamble, suffix)
            _write_line("__OFA_OK__:" + req_id)
            _write_line(json.dumps({"bytes": stored, "cached": False}))
            return
        _write_line("__OFA_ERR__:" + req_id + ":prewarm_empty_output")
    except Exception as exc:
        _write_line("__OFA_ERR__:" + req_id + ":prewarm_failed: " + _sanitize_error_line(exc))
    finally:
        if tmp_path:
            try:
                os.unlink(tmp_path)
            except Exception:
                pass


def _handle_request(req):
    if str(req.get("cmd") or "") == "prewarm_ejs":
        _handle_prewarm_ejs(req)
        return
    req_id = str(req.get("id") or "")
    url = str(req.get("url") or "").strip()
    if not url:
        _write_line("__OFA_ERR__:" + req_id + ":empty url")
        return

    strategy = int(req.get("strategy") or 0)
    cookie_file = req.get("cookie_file")
    cache_dir = req.get("cache_dir") or _CACHE_DIR
    qjs_path = req.get("qjs_path")
    use_rc = bool(req.get("use_remote_components", True))
    proxy = req.get("proxy")

    _REQ_EJS_STATE["cache"] = "none"
    _REQ_EJS_STATE["qjs_calls"] = 0
    _REQ_EJS_STATE["qjs_ms"] = 0
    _REQ_EJS_STATE["bundle_bytes"] = 0

    ydl_opts = {
        "quiet": True,
        "no_warnings": True,
        "no_color": True,
        "noprogress": True,
        "nocheckcertificate": True,
        "noplaylist": True,
        "extract_flat": False,
        "ignore_no_formats_error": True,
        "check_formats": None,
        "writesubtitles": False,
        "writeautomaticsub": False,
        "writethumbnail": False,
        "writeinfojson": False,
        "getcomments": False,
        "socket_timeout": 10,
        "retries": 1,
        "skip_download": True,
        "logger": _SILENT_LOGGER,
    }
    is_yt = bool(req.get("is_youtube", False))
    po_token = str(req.get("po_token") or "").strip()
    visitor_data = str(req.get("visitor_data") or "").strip()
    if strategy == 0 and is_yt:
        yt_args = {
            "skip": ["translated_subs", "hls"],
        }
        if visitor_data:
            yt_args["visitor_data"] = [visitor_data]
        if po_token:
            yt_args["po_token"] = ["web.gvs+" + po_token]
        ydl_opts["extractor_args"] = {"youtube": yt_args}
    elif is_yt and (visitor_data or po_token):
        yt_args = {}
        if visitor_data:
            yt_args["visitor_data"] = [visitor_data]
        if po_token:
            yt_args["po_token"] = ["web.gvs+" + po_token]
        ydl_opts["extractor_args"] = {"youtube": yt_args}
    if cache_dir:
        ydl_opts["cachedir"] = str(cache_dir)
    if cookie_file and os.path.isfile(str(cookie_file)):
        ydl_opts["cookiefile"] = str(cookie_file)
    if qjs_path and os.path.isfile(str(qjs_path)):
        ydl_opts["js_runtimes"] = {"quickjs": {"path": str(qjs_path)}}
    if use_rc:
        ydl_opts["remote_components"] = ["ejs:github"]
    if proxy:
        ydl_opts["proxy"] = str(proxy)

    try:
        with contextlib.redirect_stdout(sys.stderr):
            with yt_dlp.YoutubeDL(ydl_opts) as ydl:
                _yt_ie = None
                try:
                    _yt_ie = ydl.get_info_extractor("Youtube")
                    if _yt_ie is not None:
                        _pc = getattr(_yt_ie, "_player_cache", None)
                        if isinstance(_pc, dict):
                            _pc.update(_PERSISTENT_PLAYER_CACHE)
                        _cc = getattr(_yt_ie, "_code_cache", None)
                        if isinstance(_cc, dict):
                            _cc.update(_PERSISTENT_CODE_CACHE)
                except Exception:
                    _yt_ie = None
                try:
                    info = ydl.extract_info(url, download=False)
                finally:
                    if _yt_ie is not None:
                        try:
                            _pc = getattr(_yt_ie, "_player_cache", None)
                            if isinstance(_pc, dict):
                                for _pk, _pv in _pc.items():
                                    _h = _extract_player_hash(_pk)
                                    if _h:
                                        global _LAST_URL_PLAYER_HASH
                                        _LAST_URL_PLAYER_HASH = _h
                                        _alias_bundle_to_player_hash(_h)
                                    if len(_PERSISTENT_PLAYER_CACHE) >= _PERSISTENT_PLAYER_CACHE_MAX and _pk not in _PERSISTENT_PLAYER_CACHE:
                                        _PERSISTENT_PLAYER_CACHE.pop(next(iter(_PERSISTENT_PLAYER_CACHE)), None)
                                    _PERSISTENT_PLAYER_CACHE[_pk] = _pv
                            _cc = getattr(_yt_ie, "_code_cache", None)
                            if isinstance(_cc, dict):
                                for _ck, _cv in _cc.items():
                                    if len(_PERSISTENT_CODE_CACHE) >= _PERSISTENT_CODE_CACHE_MAX and _ck not in _PERSISTENT_CODE_CACHE:
                                        _PERSISTENT_CODE_CACHE.pop(next(iter(_PERSISTENT_CODE_CACHE)), None)
                                    _PERSISTENT_CODE_CACHE[_ck] = _cv
                        except Exception:
                            pass
                if not isinstance(info, dict):
                    _write_line("__OFA_ERR__:" + req_id + ":yt-dlp returned empty info")
                    return
                slim = {}
                for k in _SLIM_KEYS:
                    if k == "formats":
                        slim[k] = info.get(k) or []
                    else:
                        slim[k] = info.get(k)
                sanitized = ydl.sanitize_info(slim)
        if cache_dir and os.path.isdir(str(cache_dir)):
            try:
                subdirs = sorted([d for d in os.listdir(str(cache_dir)) if os.path.isdir(os.path.join(str(cache_dir), d))])
                _log_cache_once(("subdirs", tuple(subdirs)), "subdirs=" + ",".join(subdirs))
            except Exception:
                pass
        try:
            sys.stderr.write(
                "__OFA_EJS__:ejs_cache=" + str(_REQ_EJS_STATE["cache"])
                + " qjs_calls=" + str(_REQ_EJS_STATE["qjs_calls"])
                + " qjs_ms=" + str(_REQ_EJS_STATE["qjs_ms"])
                + " bundle_bytes=" + str(_REQ_EJS_STATE["bundle_bytes"])
                + "\n"
            )
            sys.stderr.flush()
        except Exception:
            pass
        payload = json.dumps(
            sanitized,
            ensure_ascii=False,
            separators=(",", ":"),
            default=str,
        )
        _write_line("__OFA_OK__:" + req_id)
        _write_line(payload)
    except Exception as exc:
        try:
            sys.stderr.write(
                "__OFA_EJS__:ejs_cache=" + str(_REQ_EJS_STATE["cache"])
                + " qjs_calls=" + str(_REQ_EJS_STATE["qjs_calls"])
                + " qjs_ms=" + str(_REQ_EJS_STATE["qjs_ms"])
                + " bundle_bytes=" + str(_REQ_EJS_STATE["bundle_bytes"])
                + "\n"
            )
            sys.stderr.flush()
        except Exception:
            pass
        err_msg = _sanitize_error_line(exc)
        if not err_msg:
            err_msg = _sanitize_error_line(traceback.format_exc(limit=2))
        _write_line("__OFA_ERR__:" + req_id + ":" + err_msg)


def _main():
    ver = getattr(getattr(yt_dlp, "version", None), "__version__", "unknown")
    _write_line("__OFA_READY__:" + str(ver))
    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        if line == "__OFA_QUIT__":
            break
        try:
            req = json.loads(line)
        except Exception as exc:
            _write_line("__OFA_ERR__::invalid request json: " + _sanitize_error_line(exc))
            continue
        if not isinstance(req, dict):
            _write_line("__OFA_ERR__::request must be json object")
            continue
        _handle_request(req)


if __name__ == "__main__":
    _main()
"""

  // Lazily compiled so attachApplicationContext() during Application.onCreate() does zero regex work
  private val validFormatIdRegex by lazy(LazyThreadSafetyMode.PUBLICATION) {
    Regex("^[A-Za-z0-9_+.-]{1,64}$")
  }
  private val safeFormatSelectorRegex by lazy(LazyThreadSafetyMode.PUBLICATION) {
    Regex("^[A-Za-z0-9_+./\\[<>=,\\]-]{1,128}$")
  }
  private val safeHostRegex by lazy(LazyThreadSafetyMode.PUBLICATION) {
    Regex("^[A-Za-z0-9._:\\[\\]-]{1,128}$")
  }
  private val totalSizeRegex by lazy(LazyThreadSafetyMode.PUBLICATION) {
    Regex(
      """of\s+~?\s*([0-9]+(?:\.[0-9]+)?)\s*(KiB|MiB|GiB|TiB|KB|MB|GB|TB|B)\b""",
      RegexOption.IGNORE_CASE,
    )
  }

  private data class ActiveFetchState(
    val seq: Long,
    val slotId: Int,
    val videoId: String?,
    @Volatile var processId: String,
    val isDownloadPinned: Boolean,
    val cancelled: AtomicBoolean = AtomicBoolean(false),
    val exitedLatch: CountDownLatch = CountDownLatch(1),
  )

  private data class WarmOutcome(
    val json: String? = null,
    val error: String = "",
    val cancelled: Boolean = false,
    val daemonFailed: Boolean = false,
  )

  private data class TrackAttemptResult(
    val succeeded: Boolean,
    val cancelled: Boolean = false,
    val errorText: String = "",
  )

  private class FetchSlot(val slotId: Int) {
    val activeFetch = AtomicReference<ActiveFetchState?>(null)
    val warmWorker = YtDlpWarmWorker(slotId)
  }

  private class YtDlpWarmWorker(val slotId: Int) {
    private val execLock = Any()
    private val procLock = Any()
    private val stderrLock = Any()
    private val stderrTail = ArrayDeque<String>(WARM_WORKER_STDERR_RING_MAX)
    private val readerExecutor: ExecutorService =
      Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "ytdlp-warm-reader-$slotId").apply { isDaemon = true }
      }

    @Volatile private var process: java.lang.Process? = null
    @Volatile private var stdinWriter: BufferedWriter? = null
    @Volatile private var stdoutReader: BufferedReader? = null
    @Volatile private var loadedVersion: String = "unknown"
    @Volatile var lastEjsStats: String = "ejs_cache=none qjs_calls=0 qjs_ms=0 bundle_bytes=0"

    fun isAlive(): Boolean {
      val proc = process ?: return false
      return runCatching { proc.isAlive }.getOrDefault(false)
    }

    fun prewarm(ctx: Context): Boolean =
      synchronized(execLock) {
        ensureStartedLocked(ctx)
      }

    fun execute(
      ctx: Context,
      reqId: String,
      url: String,
      strategy: Int,
      isYouTubeTarget: Boolean,
      poToken: String,
      visitorData: String,
      cookieFile: File?,
      cacheDir: File?,
      qjsFile: File?,
      useRemoteComponents: Boolean,
      proxy: String?,
      fetchState: ActiveFetchState,
    ): WarmOutcome {
      return synchronized(execLock) {
        if (fetchState.cancelled.get()) {
          return@synchronized WarmOutcome(cancelled = true)
        }
        if (!ensureStartedLocked(ctx)) {
          return@synchronized WarmOutcome(
            error = "warm worker unavailable (${getStderrSummary()})",
            daemonFailed = true,
          )
        }
        if (fetchState.cancelled.get()) {
          return@synchronized WarmOutcome(cancelled = true)
        }
        val writer = stdinWriter
        val reader = stdoutReader
        if (writer == null || reader == null || !isAlive()) {
          restartLocked()
          if (!ensureStartedLocked(ctx)) {
            return@synchronized WarmOutcome(
              error = "warm worker respawn failed (${getStderrSummary()})",
              daemonFailed = true,
            )
          }
        }
        val activeWriter = stdinWriter ?: return@synchronized WarmOutcome(error = "warm stdin closed", daemonFailed = true)
        val activeReader = stdoutReader ?: return@synchronized WarmOutcome(error = "warm stdout closed", daemonFailed = true)

        val payload =
          JSONObject().apply {
            put("id", reqId)
            put("url", url)
            put("strategy", strategy)
            put("is_youtube", isYouTubeTarget)
            put("use_remote_components", useRemoteComponents)
            if (poToken.isNotEmpty()) {
              put("po_token", poToken)
            }
            if (visitorData.isNotEmpty()) {
              put("visitor_data", visitorData)
            }
            if (cookieFile != null && cookieFile.isFile) {
              put("cookie_file", cookieFile.absolutePath)
            } else {
              put("cookie_file", JSONObject.NULL)
            }
            if (cacheDir != null) {
              put("cache_dir", cacheDir.absolutePath)
            } else {
              put("cache_dir", JSONObject.NULL)
            }
            if (qjsFile != null && qjsFile.isFile) {
              put("qjs_path", qjsFile.absolutePath)
            } else {
              put("qjs_path", JSONObject.NULL)
            }
            if (!proxy.isNullOrBlank()) {
              put("proxy", proxy)
            } else {
              put("proxy", JSONObject.NULL)
            }
          }.toString()

        lastEjsStats = "ejs_cache=none qjs_calls=0 qjs_ms=0 bundle_bytes=0"
        try {
          activeWriter.write(payload)
          activeWriter.newLine()
          activeWriter.flush()
        } catch (err: Throwable) {
          restartLocked()
          if (fetchState.cancelled.get()) {
            return@synchronized WarmOutcome(cancelled = true)
          }
          return@synchronized WarmOutcome(
            error = "warm stdin write failed: ${err.message.orEmpty()}",
            daemonFailed = true,
          )
        }

        val okHeader = "$WARM_OK_PREFIX$reqId"
        val errPrefix = "$WARM_ERR_PREFIX$reqId:"
        val deadlineMs = SystemClock.elapsedRealtime() + WARM_WORKER_REQ_TIMEOUT_MS

        try {
          while (true) {
            if (fetchState.cancelled.get()) {
              restartLocked()
              return@synchronized WarmOutcome(cancelled = true)
            }
            val remainingMs = (deadlineMs - SystemClock.elapsedRealtime()).coerceAtLeast(1L)
            val line = readLineWithTimeout(activeReader, remainingMs)
            if (line == null) {
              restartLocked()
              if (fetchState.cancelled.get()) {
                return@synchronized WarmOutcome(cancelled = true)
              }
              return@synchronized WarmOutcome(
                error = "warm worker EOF (${getStderrSummary()})",
                daemonFailed = true,
              )
            }
            when {
              line == okHeader -> {
                val jsonRemainingMs = (deadlineMs - SystemClock.elapsedRealtime()).coerceAtLeast(1L)
                val jsonLine = readLineWithTimeout(activeReader, jsonRemainingMs)
                if (jsonLine.isNullOrBlank() || !jsonLine.trimStart().startsWith("{")) {
                  restartLocked()
                  if (fetchState.cancelled.get()) {
                    return@synchronized WarmOutcome(cancelled = true)
                  }
                  return@synchronized WarmOutcome(
                    error = "warm worker returned malformed json payload",
                    daemonFailed = true,
                  )
                }
                return@synchronized WarmOutcome(json = jsonLine.trim())
              }
              line.startsWith(errPrefix) -> {
                return@synchronized WarmOutcome(
                  error = line.removePrefix(errPrefix).trim().ifEmpty { "warm worker error" },
                  daemonFailed = false,
                )
              }
              line.startsWith(WARM_ERR_PREFIX) && line.contains(":invalid request json") -> {
                return@synchronized WarmOutcome(
                  error = line.substringAfter(":").trim(),
                  daemonFailed = true,
                )
              }
              else -> {
                // Skip any unexpected stray line while waiting for our exact reqId header.
                if (SystemClock.elapsedRealtime() >= deadlineMs) {
                  restartLocked()
                  return@synchronized WarmOutcome(
                    error = "warm worker timed out waiting for response",
                    daemonFailed = true,
                  )
                }
              }
            }
          }
        } catch (_: TimeoutException) {
          restartLocked()
          if (fetchState.cancelled.get()) {
            return@synchronized WarmOutcome(cancelled = true)
          }
          return@synchronized WarmOutcome(
            error = "warm worker timed out after ${WARM_WORKER_REQ_TIMEOUT_MS}ms",
            daemonFailed = true,
          )
        } catch (err: Throwable) {
          restartLocked()
          if (fetchState.cancelled.get()) {
            return@synchronized WarmOutcome(cancelled = true)
          }
          return@synchronized WarmOutcome(
            error = "warm worker read failed: ${err.message.orEmpty()} (${getStderrSummary()})",
            daemonFailed = true,
          )
        }
        WarmOutcome(error = "warm worker loop terminated unexpectedly", daemonFailed = true)
      }
    }

    fun prewarmEjsBundle(
      ctx: Context,
      reqId: String,
      playerHash: String,
      playerJsPath: String,
      qjsFile: File,
    ): Boolean {
      return synchronized(execLock) {
        if (!ensureStartedLocked(ctx)) {
          return@synchronized false
        }
        val activeWriter = stdinWriter ?: return@synchronized false
        val activeReader = stdoutReader ?: return@synchronized false
        val payload =
          JSONObject().apply {
            put("cmd", "prewarm_ejs")
            put("id", reqId)
            put("player_hash", playerHash)
            put("player_js_path", playerJsPath)
            put("qjs_path", qjsFile.absolutePath)
          }.toString()
        try {
          activeWriter.write(payload)
          activeWriter.newLine()
          activeWriter.flush()
          val okHeader = "$WARM_OK_PREFIX$reqId"
          val errPrefix = "$WARM_ERR_PREFIX$reqId:"
          val deadlineMs = SystemClock.elapsedRealtime() + 65_000L
          while (true) {
            val remainingMs = (deadlineMs - SystemClock.elapsedRealtime()).coerceAtLeast(1L)
            val line = readLineWithTimeout(activeReader, remainingMs) ?: return@synchronized false
            when {
              line == okHeader -> {
                readLineWithTimeout(activeReader, (deadlineMs - SystemClock.elapsedRealtime()).coerceAtLeast(1L))
                return@synchronized true
              }
              line.startsWith(errPrefix) -> {
                val errDetail = line.removePrefix(errPrefix).trim()
                if (errDetail.contains("yt_dlp_ejs_unavailable", ignoreCase = true)) {
                  if (ejsUnavailableInSession.compareAndSet(false, true)) {
                    Log.i(TAG, "Background EJS pre-warm slot=$slotId skipped ($playerHash): $errDetail (deduplicated for session)")
                  }
                } else if (errDetail.contains("yt_dlp_ejs_pending", ignoreCase = true)) {
                  Log.i(TAG, "Background EJS pre-warm slot=$slotId deferred ($playerHash): solver assets not cached yet")
                } else {
                  Log.i(TAG, "Background EJS pre-warm slot=$slotId skipped ($playerHash): $errDetail")
                }
                return@synchronized false
              }
              SystemClock.elapsedRealtime() >= deadlineMs -> return@synchronized false
            }
          }
        } catch (err: Throwable) {
          Log.w(TAG, "Background EJS pre-warm slot=$slotId failed ($playerHash): ${err.message}")
          return@synchronized false
        }
        false
      }
    }

    /**
     * Thread-safe non-blocking abort callable from any thread to kill a hung or superseded warm
     * worker without waiting on [execLock].
     */
    fun abortActive() {
      val proc =
        synchronized(procLock) {
          val p = process
          process = null
          stdinWriter = null
          stdoutReader = null
          p
        } ?: return
      runCatching { proc.outputStream?.close() }
      runCatching { proc.inputStream?.close() }
      runCatching { proc.errorStream?.close() }
      runCatching { proc.destroyForcibly() }
    }

    private fun ensureStartedLocked(ctx: Context): Boolean {
      if (isAlive() && stdinWriter != null && stdoutReader != null) {
        return true
      }
      restartLocked()
      val paths = resolvePythonRuntimePaths(ctx) ?: return false
      val scriptFile = ensureWarmWorkerScript(ctx) ?: return false
      synchronized(stderrLock) { stderrTail.clear() }

      val appCacheDir = ctx.cacheDir.apply { if (!exists()) mkdirs() }
      val ytdlpCacheDir = resolveYtDlpCacheDir(ctx)
      val startMs = SystemClock.elapsedRealtime()
      val pb =
        ProcessBuilder(
          paths.pythonBin.absolutePath,
          "-u",
          scriptFile.absolutePath,
          paths.ytdlpZip.absolutePath,
          ytdlpCacheDir.absolutePath,
          appCacheDir.absolutePath,
          ctx.applicationInfo.nativeLibraryDir.orEmpty(),
        ).apply {
          directory(ytdlpCacheDir)
          redirectErrorStream(false)
          environment().apply {
            put("PYTHONHOME", paths.pythonHome)
            put("HOME", ytdlpCacheDir.absolutePath)
            put("PWD", ytdlpCacheDir.absolutePath)
            put("XDG_CACHE_HOME", ytdlpCacheDir.absolutePath)
            put("XDG_CONFIG_HOME", ytdlpCacheDir.absolutePath)
            put("LD_LIBRARY_PATH", paths.ldLibraryPath)
            put("SSL_CERT_FILE", paths.sslCertFile)
            put("TMPDIR", ytdlpCacheDir.absolutePath)
            put("TMP", ytdlpCacheDir.absolutePath)
            put("TEMP", ytdlpCacheDir.absolutePath)
            put("PATH", buildMinimalSafePath(ctx.applicationInfo.nativeLibraryDir))
            put("PYTHONDONTWRITEBYTECODE", "1")
            put("PYTHONPYCACHEPREFIX", File(appCacheDir, "pycache").apply { if (!exists()) mkdirs() }.absolutePath)
            put("COLUMNS", "120")
            put("LINES", "40")
            put("TERM", "dumb")
            put("NO_COLOR", "1")
          }
        }

      val spawned =
        runCatching { pb.start() }.getOrElse { err ->
          Log.w(TAG, "Warm worker slot=$slotId failed to spawn: ${err.message}")
          return false
        }
      val writer = BufferedWriter(OutputStreamWriter(spawned.outputStream, Charsets.UTF_8))
      val reader = BufferedReader(InputStreamReader(spawned.inputStream, Charsets.UTF_8), 64 * 1024)
      startStderrDrain(spawned)

      synchronized(procLock) {
        process = spawned
        stdinWriter = writer
        stdoutReader = reader
      }

      return try {
        val readyLine = readLineWithTimeout(reader, WARM_WORKER_READY_TIMEOUT_MS)
        if (readyLine != null && readyLine.startsWith(WARM_READY_PREFIX)) {
          loadedVersion = readyLine.removePrefix(WARM_READY_PREFIX).trim().ifEmpty { "unknown" }
          if (!isYtDlpVersionOutdated(loadedVersion)) {
            saveCachedYtDlpVersion(ctx, loadedVersion, updateTimestamp = false)
          }
          val elapsedMs = (SystemClock.elapsedRealtime() - startMs).coerceAtLeast(0L)
          Log.i(TAG, "Warm yt-dlp worker slot=$slotId ready in ${elapsedMs}ms (yt-dlp=$loadedVersion)")
          true
        } else {
          Log.w(
            TAG,
            "Warm worker slot=$slotId did not emit ready marker (line='$readyLine', stderr=${getStderrSummary()})",
          )
          restartLocked()
          false
        }
      } catch (err: Throwable) {
        Log.w(
          TAG,
          "Warm worker slot=$slotId startup failed: ${err.message} (stderr=${getStderrSummary()})",
        )
        restartLocked()
        false
      }
    }

    private fun startStderrDrain(spawned: java.lang.Process) {
      val thread =
        Thread(
          {
            runCatching {
              BufferedReader(InputStreamReader(spawned.errorStream, Charsets.UTF_8)).use { errReader ->
                while (true) {
                  val line = errReader.readLine() ?: break
                  val clean = line.trim()
                  if (clean.isEmpty()) continue
                  if (clean.startsWith("__OFA_EJS__:")) {
                    lastEjsStats = clean.removePrefix("__OFA_EJS__:").trim()
                    continue
                  }
                  if (clean.startsWith("__OFA_CACHE__:")) {
                    Log.i(TAG, "warm-worker slot=$slotId ${clean.removePrefix("__OFA_CACHE__:")}")
                    continue
                  }
                  synchronized(stderrLock) {
                    if (stderrTail.size >= WARM_WORKER_STDERR_RING_MAX) {
                      stderrTail.removeFirst()
                    }
                    stderrTail.addLast(clean.take(200))
                  }
                }
              }
            }
          },
          "ytdlp-warm-stderr-$slotId",
        )
      thread.isDaemon = true
      thread.start()
    }

    private fun getStderrSummary(): String =
      synchronized(stderrLock) {
        stderrTail.joinToString(" | ").ifEmpty { "none" }.take(300)
      }

    private fun readLineWithTimeout(reader: BufferedReader, timeoutMs: Long): String? {
      val future = readerExecutor.submit(Callable { reader.readLine() })
      return try {
        future.get(timeoutMs, TimeUnit.MILLISECONDS)
      } catch (e: TimeoutException) {
        future.cancel(true)
        throw e
      }
    }

    private fun restartLocked() {
      val proc =
        synchronized(procLock) {
          val p = process
          process = null
          stdinWriter = null
          stdoutReader = null
          p
        } ?: return
      runCatching { proc.outputStream?.close() }
      runCatching { proc.inputStream?.close() }
      runCatching { proc.errorStream?.close() }
      runCatching { proc.destroyForcibly() }
    }
  }

  private data class PythonRuntimePaths(
    val pythonBin: File,
    val ytdlpZip: File,
    val pythonHome: String,
    val ldLibraryPath: String,
    val sslCertFile: String,
  )

  private val bgScope by lazy(LazyThreadSafetyMode.PUBLICATION) {
    CoroutineScope(SupervisorJob() + AppExecutors.ioDispatcher)
  }
  private val initMutex by lazy(LazyThreadSafetyMode.PUBLICATION) { Mutex() }
  private val slotLock = Any()
  private val pinnedSlotSemaphore = Semaphore(MAX_PINNED_SLOTS, true)
  private val slots = Array(MAX_PINNED_SLOTS) { idx -> FetchSlot(idx) }
  private val updateLock = Any()
  private val updateScheduled = AtomicBoolean(false)
  private val sessionUpdateAttempted = AtomicBoolean(false)
  private val sessionUpdateUpdated = AtomicBoolean(false)
  private val updateInProgress = AtomicBoolean(false)
  private val remoteComponentsSupported = AtomicBoolean(true)
  private val prewarmTriggered = AtomicBoolean(false)
  private val procSeq = AtomicLong(0L)
  private val activeFetchSeq = AtomicLong(0L)
  private val activeFetchCount = AtomicInteger(0)
  private val activeSpeculativeCount = AtomicInteger(0)
  private val activeDownloadProcs = ConcurrentHashMap<String, String>()
  private val activeNativeDownloadProcs = ConcurrentHashMap<String, java.lang.Process>()
  private val cancelledProcessIds = ConcurrentHashMap.newKeySet<String>()
  private val pinnedVideoIds: ConcurrentHashMap.KeySetView<String, Boolean> =
    ConcurrentHashMap.newKeySet<String>()
  private val ejsPrewarmedHashes: ConcurrentHashMap.KeySetView<String, Boolean> =
    ConcurrentHashMap.newKeySet<String>()
  private val ejsUnavailableInSession = AtomicBoolean(false)
  private val orbotProxyUrl = AtomicReference<String?>(null)

  @Volatile private var appContext: Context? = null
  @Volatile private var initialized: Boolean = false
  @Volatile private var lastInitFailureMs: Long = 0L

  fun attachApplicationContext(context: Context) {
    appContext = context.applicationContext
  }

  /**
   * Proactively pre-warms both Slot 0 and Slot 1 in parallel asynchronously in the background
   * strictly after startup initialization and any immediate version update finish, so the first
   * user videos never pay a ~3.1–3.4s cold Python startup penalty or hit update races.
   */
  fun prewarmWarmWorkerAsync(context: Context? = appContext) {
    val ctx = (context ?: appContext)?.applicationContext ?: return
    if (!initialized) {
      if (!prewarmTriggered.compareAndSet(false, true)) return
      bgScope.launch {
        runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND) }
        if (!ensureInitialized(ctx)) {
          prewarmTriggered.set(false)
        }
      }
      return
    }
    if (updateInProgress.get()) return
    launchBothWarmWorkersParallel(ctx)
  }

  private fun launchBothWarmWorkersParallel(ctx: Context) {
    val first = slots.firstOrNull() ?: return
    val secondary = slots.drop(1)
    bgScope.launch {
      runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND) }
      if (!first.warmWorker.isAlive()) {
        first.warmWorker.prewarm(ctx)
      }
      for (slot in secondary) {
        if (!slot.warmWorker.isAlive()) {
          slot.warmWorker.prewarm(ctx)
        }
      }
    }
  }

  /**
   * One-shot deduplicated background EJS bundle pre-warm triggered from Rust when a local cached
   * `player.js` lacks `oneforall_ejs_bundle_<hash>.json` and native `n`-extraction missed.
   * Never downloads any video; runs strictly on an idle warm worker.
   */
  fun prewarmEjsBundleForPlayer(playerHash: String, playerJsPath: String) {
    val cleanHash = playerHash.trim().lowercase(Locale.ROOT)
    if (cleanHash.isEmpty() || cleanHash.any { !it.isLetterOrDigit() && it != '_' && it != '-' }) {
      return
    }
    val jsFile = File(playerJsPath.trim())
    if (!jsFile.isFile || jsFile.length() < 1024L) {
      return
    }
    val ctx = appContext ?: return
    if (!initialized || updateInProgress.get() || ejsUnavailableInSession.get()) {
      return
    }
    val bundleInSharedDir = File(ctx.cacheDir, "ytdlp_ejs_bundles/oneforall_ejs_bundle_$cleanHash.json")
    val bundleInAppCache = File(ctx.cacheDir, "oneforall_ejs_bundle_$cleanHash.json")
    val bundleInYtdlpCache = File(resolveYtDlpCacheDir(ctx), "oneforall_ejs_bundle_$cleanHash.json")
    if (bundleInSharedDir.isFile || bundleInAppCache.isFile || bundleInYtdlpCache.isFile) {
      return
    }
    if (!ejsPrewarmedHashes.add(cleanHash)) {
      return
    }
    val qjsFile = resolveQuickJsBinary(ctx) ?: return
    bgScope.launch {
      runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND) }
      val idleSlot = slots.firstOrNull { it.activeFetch.get() == null }
      if (idleSlot == null) {
        ejsPrewarmedHashes.remove(cleanHash)
        return@launch
      }
      val reqId = "prewarm_${cleanHash}_${procSeq.incrementAndGet()}"
      val ok =
        idleSlot.warmWorker.prewarmEjsBundle(
          ctx = ctx,
          reqId = reqId,
          playerHash = cleanHash,
          playerJsPath = jsFile.absolutePath,
          qjsFile = qjsFile,
        )
      if (ok) {
        Log.i(TAG, "Background EJS bundle pre-warm finished for player=$cleanHash (slot=${idleSlot.slotId})")
      }
    }
  }

  /**
   * Synchronizes the user's explicit Orbot Tor SOCKS5h toggle into `yt-dlp`.
   * `--proxy` is passed ONLY when [enabled] is `true`; clearnet YouTube fetches never route
   * over Tor when Orbot is OFF.
   */
  fun setOrbotProxy(enabled: Boolean, host: String = "127.0.0.1", socksPort: Int = 9050) {
    if (!enabled) {
      orbotProxyUrl.set(null)
      return
    }
    val cleanHost = host.trim().ifEmpty { "127.0.0.1" }
    val safeHost = if (safeHostRegex.matches(cleanHost)) cleanHost else "127.0.0.1"
    val safePort = socksPort.coerceIn(1, 65535)
    orbotProxyUrl.set("socks5h://$safeHost:$safePort")
  }

  /**
   * Synchronizes Rust's ref-counted download-pinned YouTube video IDs so speculative browse/preview
   * probes or tab switches never destroy an active download's `yt-dlp` metadata resolve process.
   */
  fun setVideoPinned(videoId: String, pinned: Boolean) {
    val cleanVid = videoId.trim()
    if (cleanVid.isEmpty()) return
    if (pinned) {
      pinnedVideoIds.add(cleanVid)
    } else {
      pinnedVideoIds.remove(cleanVid)
    }
  }

  private fun isStatePinned(state: ActiveFetchState): Boolean =
    state.isDownloadPinned || (state.videoId != null && pinnedVideoIds.contains(state.videoId))

  private fun resolveQuickJsBinary(ctx: Context): File? {
    val nativeDir = ctx.applicationInfo?.nativeLibraryDir ?: return null
    val qjsFile = File(nativeDir, "libqjs.so")
    return qjsFile.takeIf { it.exists() && it.canExecute() }
  }

  private fun resolvePythonRuntimePaths(ctx: Context): PythonRuntimePaths? {
    val nativeDir = ctx.applicationInfo?.nativeLibraryDir ?: return null
    val pythonBin = File(nativeDir, "libpython.so")
    if (!pythonBin.isFile || !pythonBin.canExecute()) {
      return null
    }
    val baseDir = File(ctx.noBackupFilesDir, "youtubedl-android")
    val ytdlpZip = File(File(baseDir, "yt-dlp"), "yt-dlp")
    if (!ytdlpZip.isFile) {
      return null
    }
    val packagesDir = File(baseDir, "packages")
    val pythonDir = File(packagesDir, "python")
    if (!pythonDir.isDirectory) {
      return null
    }
    val ffmpegDir = File(packagesDir, "ffmpeg")
    val aria2cDir = File(packagesDir, "aria2c")
    val pythonHome = "${pythonDir.absolutePath}/usr"
    val ldLibraryPath =
      listOf(
        "${pythonDir.absolutePath}/usr/lib",
        "${ffmpegDir.absolutePath}/usr/lib",
        "${aria2cDir.absolutePath}/usr/lib",
      ).joinToString(":")
    val sslCertFile = "${pythonDir.absolutePath}/usr/etc/tls/cert.pem"
    return PythonRuntimePaths(
      pythonBin = pythonBin,
      ytdlpZip = ytdlpZip,
      pythonHome = pythonHome,
      ldLibraryPath = ldLibraryPath,
      sslCertFile = sslCertFile,
    )
  }

  private fun ensureWarmWorkerScript(ctx: Context): File? =
    runCatching {
      val scriptFile = File(ctx.cacheDir, WARM_WORKER_SCRIPT_FILE)
      val existing = if (scriptFile.isFile) scriptFile.readText(Charsets.UTF_8) else null
      if (existing != WARM_WORKER_SCRIPT) {
        scriptFile.parentFile?.mkdirs()
        scriptFile.writeText(WARM_WORKER_SCRIPT, Charsets.UTF_8)
        runCatching {
          scriptFile.setReadable(false, false)
          scriptFile.setReadable(true, true)
          scriptFile.setWritable(false, false)
          scriptFile.setWritable(true, true)
        }
      }
      scriptFile
    }.onFailure { err ->
      Log.w(TAG, "Failed writing $WARM_WORKER_SCRIPT_FILE: ${err.message}")
    }.getOrNull()

  private fun shutdownAllWarmWorkers() {
    slots.forEach { it.warmWorker.abortActive() }
  }

  private fun resolveYtDlpCacheDir(ctx: Context): File =
    File(ctx.cacheDir, YTDLP_CACHE_DIR_NAME).apply {
      if (!exists()) {
        mkdirs()
      }
    }

  private fun resolveSlotCacheDir(ctx: Context, @Suppress("UNUSED_PARAMETER") slotId: Int): File =
    resolveYtDlpCacheDir(ctx)

  private fun clearSlotCacheDir(ctx: Context, slotId: Int) {
    runCatching {
      val sharedDir = resolveYtDlpCacheDir(ctx)
      val slotDir = File(sharedDir, "$SLOT_CACHE_PREFIX$slotId")
      if (slotDir.exists()) {
        slotDir.listFiles()?.forEach { child -> child.deleteRecursively() }
      }
      val nsigDir = File(sharedDir, "youtube-nsig")
      if (nsigDir.exists()) {
        nsigDir.deleteRecursively()
      }
      Log.i(TAG, "Cleared yt-dlp solver cache for slot=$slotId (${sharedDir.absolutePath})")
    }.onFailure { err ->
      Log.w(TAG, "Failed to clear yt-dlp slot=$slotId cache dir: ${err.message}")
    }
  }

  private fun clearYtDlpCacheDir(ctx: Context) {
    runCatching {
      val dir = File(ctx.cacheDir, YTDLP_CACHE_DIR_NAME)
      if (dir.exists()) {
        dir.listFiles()?.forEach { child -> child.deleteRecursively() }
      } else {
        dir.mkdirs()
      }
      Log.i(TAG, "Cleared yt-dlp persistent cache dir (${dir.absolutePath})")
    }.onFailure { err ->
      Log.w(TAG, "Failed to clear yt-dlp cache dir: ${err.message}")
    }
  }

  /**
   * Thread-safe lazy background initialization of embedded CPython + `yt-dlp` + QuickJS (`libqjs.so`).
   * Never blocks the main thread; logs the exact `yt-dlp` version and `libqjs.so` path. If the
   * bundled binary reports `unknown` or is older than [MIN_YTDLP_VERSION], starts a single
   * immediate non-blocking STABLE update; otherwise schedules a 12h background check.
   */
  suspend fun ensureInitialized(context: Context): Boolean {
    val ctx = context.applicationContext
    appContext = ctx
    if (initialized) {
      scheduleBackgroundUpdate(ctx)
      return true
    }
    val failAtFast = lastInitFailureMs
    if (failAtFast > 0L && (SystemClock.elapsedRealtime() - failAtFast) < INIT_FAILURE_COOLDOWN_MS) {
      return false
    }
    return withContext(AppExecutors.ioDispatcher) {
      initMutex.withLock {
        if (initialized) {
          scheduleBackgroundUpdate(ctx)
          return@withLock true
        }
        val failAtLocked = lastInitFailureMs
        if (failAtLocked > 0L &&
          (SystemClock.elapsedRealtime() - failAtLocked) < INIT_FAILURE_COOLDOWN_MS
        ) {
          return@withLock false
        }
        val nativeDir = ctx.applicationInfo?.nativeLibraryDir
        val pythonZipExists = nativeDir != null && File(nativeDir, "libpython.zip.so").exists()
        val qjsFile = nativeDir?.let { File(it, "libqjs.so") }
        val qjsExists = qjsFile?.exists() == true
        Log.i(
          TAG,
          "YtDlpEngineBridge: nativeLibraryDir ready (python=$pythonZipExists, qjs=$qjsExists)",
        )
        var initVersion: String? = null
        val ok =
          runCatching {
            YoutubeDL.getInstance().init(ctx)
            resolveSlotCacheDir(ctx, 0)
            resolveSlotCacheDir(ctx, 1)
            initialized = true
            lastInitFailureMs = 0L
            val (version, verSrc) = readInstalledYtDlpVersionWithSource(ctx)
            initVersion = version
            Log.i(
              TAG,
              "Embedded youtubedl-android initialized (yt-dlp=${version.ifBlank { "unknown" }}, verSrc=$verSrc, " +
                "qjsExists=$qjsExists, qjsExec=${qjsFile?.canExecute() == true}, qjsPath=${qjsFile?.absolutePath})",
            )
            true
          }.onFailure { err ->
            lastInitFailureMs = SystemClock.elapsedRealtime()
            Log.e(
              TAG,
              "Failed to initialize embedded youtubedl-android (cooling down ${INIT_FAILURE_COOLDOWN_MS / 1000L}s): ${err.message}",
              err,
            )
          }.getOrDefault(false)
        if (ok) {
          if (shouldTriggerStartupUpdate(ctx, initVersion)) {
            triggerImmediateStartupUpdate(ctx, initVersion)
          } else {
            launchBothWarmWorkersParallel(ctx)
            scheduleBackgroundUpdate(ctx)
          }
        }
        ok
      }
    }
  }

  /**
   * Blocking helper strictly for Rust JNI background worker threads (`tokio::task::spawn_blocking`).
   */
  fun ensureInitializedBlocking(context: Context? = appContext): Boolean {
    if (initialized) return true
    val ctx = context ?: appContext ?: return false
    return runBlocking(AppExecutors.ioDispatcher) { ensureInitialized(ctx) }
  }

  private fun parseVersionFromPythonText(text: String): String {
    val match = Regex("""__version__\s*=\s*['"]([0-9]{4}\.[0-9]{1,2}\.[0-9]{1,2}[^'"]*)['"]""").find(text)
    return match?.groupValues?.getOrNull(1)?.trim().orEmpty()
  }

  private fun readVersionFromYtDlpZip(zipFile: File): String {
    if (!zipFile.isFile) return ""
    return runCatching {
      java.util.zip.ZipFile(zipFile).use { zip ->
        val entry = zip.getEntry("yt_dlp/version.py") ?: return@use ""
        val content = zip.getInputStream(entry).bufferedReader(Charsets.UTF_8).use { it.readText() }
        parseVersionFromPythonText(content)
      }
    }.getOrDefault("")
  }

  private fun findVersionPyShallow(root: File, maxDepth: Int): File? {
    if (!root.isDirectory || maxDepth < 0) return null
    val direct = File(root, "yt_dlp/version.py")
    if (direct.isFile) return direct
    if (maxDepth == 0) return null
    val children = root.listFiles() ?: return null
    for (child in children) {
      if (child.isDirectory) {
        val found = findVersionPyShallow(child, maxDepth - 1)
        if (found != null) return found
      }
    }
    return null
  }

  private fun findYtDlpZipShallow(root: File, maxDepth: Int): File? {
    if (!root.isDirectory || maxDepth < 0) return null
    val children = root.listFiles() ?: return null
    for (child in children) {
      if (child.isFile && child.name.equals("yt-dlp", ignoreCase = true) && child.length() > 64_000L) {
        return child
      }
    }
    if (maxDepth == 0) return null
    for (child in children) {
      if (child.isDirectory) {
        val found = findYtDlpZipShallow(child, maxDepth - 1)
        if (found != null) return found
      }
    }
    return null
  }

  private fun saveCachedYtDlpVersion(ctx: Context, version: String, updateTimestamp: Boolean) {
    val clean = version.trim()
    if (clean.isEmpty() || clean.equals("unknown", ignoreCase = true)) return
    runCatching {
      val prefs = ctx.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
      val editor = prefs.edit().putString(PREF_KEY_VERSION, clean)
      if (updateTimestamp) {
        editor.putLong(PREF_KEY_UPDATED_AT_MS, System.currentTimeMillis())
      }
      editor.apply()
    }
  }

  /**
   * Resolves the installed `yt-dlp` version without relying solely on `YoutubeDL.version(ctx)`
   * (which can return blank/`unknown` on cold start):
   * 1. `YoutubeDL.getInstance().version(ctx)`
   * 2. Direct `__version__` read from `yt_dlp/version.py` inside the `yt-dlp` zipapp
   * 3. Direct `__version__` read from an unpacked `yt_dlp/version.py` under `noBackupFilesDir/youtubedl-android`
   * 4. Cached `SharedPreferences` version from the last verified boot/update
   */
  private fun readInstalledYtDlpVersionWithSource(ctx: Context): Pair<String, String> {
    val sdkVer = runCatching { YoutubeDL.getInstance().version(ctx) }.getOrNull().orEmpty().trim()
    if (sdkVer.isNotEmpty() && !sdkVer.equals("unknown", ignoreCase = true)) {
      saveCachedYtDlpVersion(ctx, sdkVer, updateTimestamp = false)
      return sdkVer to "sdk"
    }
    val noBackupBase = File(ctx.noBackupFilesDir, "youtubedl-android")
    val filesBase = File(ctx.filesDir, "youtubedl-android")
    val zipCandidates =
      listOf(
        File(File(noBackupBase, "yt-dlp"), "yt-dlp") to "nobackup_zip",
        File(File(File(noBackupBase, "packages"), "yt-dlp"), "yt-dlp") to "nobackup_packages_zip",
        File(File(filesBase, "yt-dlp"), "yt-dlp") to "files_zip",
        File(File(File(filesBase, "packages"), "yt-dlp"), "yt-dlp") to "files_packages_zip",
      )
    for ((zipFile, src) in zipCandidates) {
      val zipVer = readVersionFromYtDlpZip(zipFile)
      if (zipVer.isNotEmpty()) {
        saveCachedYtDlpVersion(ctx, zipVer, updateTimestamp = false)
        return zipVer to src
      }
    }
    for ((root, src) in listOf(noBackupBase to "nobackup_scan_zip", filesBase to "files_scan_zip")) {
      val scannedZip = findYtDlpZipShallow(root, maxDepth = 3)
      if (scannedZip != null) {
        val zipVer = readVersionFromYtDlpZip(scannedZip)
        if (zipVer.isNotEmpty()) {
          saveCachedYtDlpVersion(ctx, zipVer, updateTimestamp = false)
          return zipVer to src
        }
      }
    }
    for ((root, src) in listOf(noBackupBase to "nobackup_unpacked_py", filesBase to "files_unpacked_py")) {
      val unpackedFile = findVersionPyShallow(root, maxDepth = 4)
      if (unpackedFile != null) {
        val pyVer = runCatching { parseVersionFromPythonText(unpackedFile.readText(Charsets.UTF_8)) }.getOrDefault("")
        if (pyVer.isNotEmpty()) {
          saveCachedYtDlpVersion(ctx, pyVer, updateTimestamp = false)
          return pyVer to src
        }
      }
    }
    val prefs = runCatching { ctx.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE) }.getOrNull()
    val prefVer = prefs?.getString(PREF_KEY_VERSION, "").orEmpty().trim()
    return if (prefVer.isNotEmpty() && !prefVer.equals("unknown", ignoreCase = true)) {
      prefVer to "prefs"
    } else {
      "" to "none"
    }
  }

  private fun readInstalledYtDlpVersion(ctx: Context): String =
    readInstalledYtDlpVersionWithSource(ctx).first

  /**
   * Fast SharedPreferences-only lookup for the Settings summary card. Never calls
   * `YoutubeDL.version()` or scans zip files on disk. Invoke from `Dispatchers.IO`.
   */
  fun readCachedVersionForUi(ctx: Context): String {
    val prefs = runCatching { ctx.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE) }.getOrNull()
    val prefVer = prefs?.getString(PREF_KEY_VERSION, "").orEmpty().trim()
    return if (prefVer.isNotEmpty() && !prefVer.equals("unknown", ignoreCase = true)) {
      prefVer
    } else {
      ""
    }
  }

  private fun shouldTriggerStartupUpdate(ctx: Context, version: String?): Boolean {
    if (isYtDlpVersionOutdated(version)) {
      return true
    }
    val prefs = runCatching { ctx.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE) }.getOrNull()
    val prefUpdatedAtMs = prefs?.getLong(PREF_KEY_UPDATED_AT_MS, 0L) ?: 0L
    val stampFile = File(ctx.noBackupFilesDir, UPDATE_STAMP_FILE)
    val stampUpdatedAtMs =
      if (stampFile.isFile) {
        runCatching { stampFile.readText().trim().toLongOrNull() ?: 0L }.getOrDefault(0L)
      } else {
        0L
      }
    val updatedAtMs = maxOf(prefUpdatedAtMs, stampUpdatedAtMs)
    if (updatedAtMs > 0L) {
      val ageMs = System.currentTimeMillis() - updatedAtMs
      if (ageMs > STARTUP_MAX_STALE_MS) {
        return true
      }
      if (prefUpdatedAtMs == 0L && !version.isNullOrBlank()) {
        saveCachedYtDlpVersion(ctx, version, updateTimestamp = true)
      }
    } else if (!version.isNullOrBlank()) {
      saveCachedYtDlpVersion(ctx, version, updateTimestamp = true)
    }
    return false
  }

  /**
   * Returns `true` when the bundled `yt-dlp` version is missing, `unknown`, unparseable, or older
   * than [MIN_YTDLP_VERSION] (`2026.01.01`).
   */
  private fun isYtDlpVersionOutdated(version: String?): Boolean {
    val clean = version?.trim().orEmpty()
    if (clean.isEmpty() || clean.equals("unknown", ignoreCase = true)) {
      return true
    }
    val parts = clean.split('.').mapNotNull { segment -> segment.takeWhile { it.isDigit() }.toIntOrNull() }
    if (parts.size < 3) {
      return true
    }
    val minParts = MIN_YTDLP_VERSION.split('.').map { it.toInt() }
    for (i in 0 until 3) {
      if (parts[i] != minParts[i]) {
        return parts[i] < minParts[i]
      }
    }
    return false
  }

  private fun triggerImmediateStartupUpdate(ctx: Context, currentVersion: String?) {
    if (!sessionUpdateAttempted.compareAndSet(false, true)) return
    updateScheduled.set(true)
    bgScope.launch {
      runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND) }
      Log.i(
        TAG,
        "Bundled yt-dlp version '${currentVersion.orEmpty().ifBlank { "unknown" }}' is outdated (< $MIN_YTDLP_VERSION or >7d stale); updating immediately",
      )
      if (runYoutubeDlSelfUpdate(ctx, reason = "outdated_or_unknown_init")) {
        recordUpdateSuccessTimestamp(File(ctx.noBackupFilesDir, UPDATE_STAMP_FILE), System.currentTimeMillis())
      }
      // Prewarm both warm workers in parallel strictly after the startup update settles.
      launchBothWarmWorkersParallel(ctx)
    }
  }

  /**
   * Once-per-session on-demand self-update triggered when a YouTube extraction or single-track
   * fallback hits `HTTP Error 403` or `Requested format is not available`.
   * Returns `true` if `yt-dlp` was updated in this call (or by an in-flight startup update we
   * awaited), indicating the caller should retry with the freshly updated binary.
   */
  internal fun ensureUpToDateOn403(context: Context): Boolean {
    val ctx = context.applicationContext
    if (sessionUpdateAttempted.compareAndSet(false, true)) {
      Log.i(TAG, "Triggering once-per-session yt-dlp STABLE update after HTTP 403 / format error")
      val updated = runYoutubeDlSelfUpdate(ctx, reason = "on_demand_403")
      if (updated) {
        recordUpdateSuccessTimestamp(File(ctx.noBackupFilesDir, UPDATE_STAMP_FILE), System.currentTimeMillis())
      }
      return updated && sessionUpdateUpdated.get()
    }
    if (updateInProgress.get()) {
      Log.i(TAG, "Waiting for in-flight yt-dlp startup update before retrying after HTTP 403 / format error")
      synchronized(updateLock) {
        return sessionUpdateUpdated.get()
      }
    }
    return false
  }

  private fun scheduleBackgroundUpdate(ctx: Context) {
    if (sessionUpdateAttempted.get() || !updateScheduled.compareAndSet(false, true)) return
    bgScope.launch {
      delay(BACKGROUND_UPDATE_DELAY_MS)
      runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND) }
      runCatching {
        if (sessionUpdateAttempted.get()) {
          return@launch
        }
        val rustActiveDownloads =
          if (NativeRustBridge.isLoaded) {
            runCatching { NativeRustBridge.safeGetSnapshot().activeDownloads }.getOrDefault(0)
          } else {
            0
          }
        if (
          activeDownloadProcs.isNotEmpty() ||
            activeFetchCount.get() > 0 ||
            rustActiveDownloads > 0
        ) {
          Log.i(TAG, "Skipping background yt-dlp update while download/fetch is active")
          return@launch
        }
        val stampFile = File(ctx.noBackupFilesDir, UPDATE_STAMP_FILE)
        val nowMs = System.currentTimeMillis()
        val lastMs =
          if (stampFile.isFile) {
            stampFile.readText().trim().toLongOrNull() ?: 0L
          } else {
            0L
          }
        if (nowMs - lastMs < UPDATE_INTERVAL_MS) {
          return@launch
        }
        if (!sessionUpdateAttempted.compareAndSet(false, true)) {
          return@launch
        }
        if (runYoutubeDlSelfUpdate(ctx, reason = "background_12h")) {
          recordUpdateSuccessTimestamp(stampFile, nowMs)
        }
      }.onFailure { err ->
        Log.w(TAG, "Background yt-dlp update skipped: ${err.message}")
      }
    }
  }

  private fun recordUpdateSuccessTimestamp(stampFile: File, nowMs: Long) {
    runCatching {
      stampFile.parentFile?.mkdirs()
      stampFile.writeText(nowMs.toString())
    }
  }

  /**
   * Updates the bundled `yt-dlp` binary via `UpdateChannel.STABLE` (falling back to
   * `UpdateChannel.NIGHTLY` if `STABLE` fails) and restarts warm workers whenever the binary changes.
   */
  private fun runYoutubeDlSelfUpdate(ctx: Context, reason: String): Boolean =
    synchronized(updateLock) {
      updateInProgress.set(true)
      try {
        val beforeVer = runCatching { YoutubeDL.getInstance().version(ctx) }.getOrNull().orEmpty()
        val stableResult =
          runCatching {
            YoutubeDL.getInstance().updateYoutubeDL(ctx, YoutubeDL.UpdateChannel.STABLE)
          }
        if (stableResult.isSuccess) {
          val status = stableResult.getOrNull()
          val ver = readInstalledYtDlpVersion(ctx)
          if (ver.isNotBlank()) {
            saveCachedYtDlpVersion(ctx, ver, updateTimestamp = true)
          }
          val binaryChanged =
            status?.name?.equals("DONE", ignoreCase = true) == true ||
              (ver.isNotBlank() && ver != beforeVer)
          if (binaryChanged) {
            sessionUpdateUpdated.set(true)
            remoteComponentsSupported.set(true)
            shutdownAllWarmWorkers()
          }
          Log.i(
            TAG,
            "yt-dlp STABLE update ($reason) completed: status=$status, version=${ver.ifBlank { "unknown" }} (prev=${beforeVer.ifBlank { "unknown" }})",
          )
          return@synchronized true
        }

        Log.w(
          TAG,
          "yt-dlp STABLE update ($reason) failed (${stableResult.exceptionOrNull()?.message}); trying NIGHTLY",
        )
        val nightlyResult =
          runCatching {
            YoutubeDL.getInstance().updateYoutubeDL(ctx, YoutubeDL.UpdateChannel.NIGHTLY)
          }
        if (nightlyResult.isSuccess) {
          val status = nightlyResult.getOrNull()
          val ver = readInstalledYtDlpVersion(ctx)
          if (ver.isNotBlank()) {
            saveCachedYtDlpVersion(ctx, ver, updateTimestamp = true)
          }
          val binaryChanged =
            status?.name?.equals("DONE", ignoreCase = true) == true ||
              (ver.isNotBlank() && ver != beforeVer)
          if (binaryChanged) {
            sessionUpdateUpdated.set(true)
            remoteComponentsSupported.set(true)
            shutdownAllWarmWorkers()
          }
          Log.i(
            TAG,
            "yt-dlp NIGHTLY update ($reason) completed: status=$status, version=${ver.ifBlank { "unknown" }} (prev=${beforeVer.ifBlank { "unknown" }})",
          )
          return@synchronized true
        }

        Log.w(
          TAG,
          "yt-dlp NIGHTLY update ($reason) failed: ${nightlyResult.exceptionOrNull()?.message}",
        )
        false
      } finally {
        updateInProgress.set(false)
      }
    }

  /**
   * Reads live YouTube WebView cookies (including anonymous session cookies such as
   * `VISITOR_INFO1_LIVE`, `YSC`, `CONSENT`, `PREF`, and `__Secure-ROLLOUT_TOKEN`) off the main
   * thread and atomically writes a private `0600` Netscape `yt_cookies.txt` file in `cacheDir`
   * so concurrent warm workers never read a partially written file.
   */
  fun exportYouTubeCookies(context: Context): File? =
    exportYouTubeCookiesInternal(context = context, requireLoginCookies = false)

  fun exportYouTubeCookiesIfLoggedIn(context: Context): File? =
    exportYouTubeCookiesInternal(context = context, requireLoginCookies = true)

  private fun exportYouTubeCookiesInternal(
    context: Context,
    requireLoginCookies: Boolean,
  ): File? {
    return runCatching {
      val cm = CookieManager.getInstance()
      val merged = LinkedHashMap<String, String>()
      listOf("https://www.youtube.com", "https://m.youtube.com").forEach { origin ->
        val raw = cm.getCookie(origin).orEmpty()
        if (raw.isNotBlank()) {
          raw.split(';').forEach { pair ->
            val idx = pair.indexOf('=')
            if (idx > 0) {
              val name = pair.substring(0, idx).trim()
              val value = pair.substring(idx + 1).trim()
              if (
                name.isNotEmpty() &&
                  name.none { it == '\r' || it == '\n' || it == '\t' } &&
                  value.none { it == '\r' || it == '\n' || it == '\t' }
              ) {
                merged[name] = value
              }
            }
          }
        }
      }

      val target = File(context.cacheDir, COOKIES_CACHE_FILE)
      if (merged.isEmpty()) {
        if (target.exists()) target.delete()
        return null
      }
      if (requireLoginCookies && merged.keys.none { it in LOGIN_COOKIE_NAMES }) {
        if (target.exists()) target.delete()
        return null
      }

      val expiresEpoch = (System.currentTimeMillis() / 1000L) + 30L * 24L * 60L * 60L
      val sb = StringBuilder("# Netscape HTTP Cookie File\n")
      merged.forEach { (name, value) ->
        val secure =
          if (name.startsWith("__Secure-") || name.startsWith("__Host-")) "TRUE" else "FALSE"
        sb.append(".youtube.com\tTRUE\t/\t")
          .append(secure)
          .append('\t')
          .append(expiresEpoch)
          .append('\t')
          .append(name)
          .append('\t')
          .append(value)
          .append('\n')
      }
      target.parentFile?.mkdirs()
      @Suppress("DEPRECATION")
      val threadId = Thread.currentThread().id
      val tmpFile = File(context.cacheDir, "$COOKIES_CACHE_FILE.tmp.$threadId.${System.nanoTime()}")
      tmpFile.writeText(sb.toString())
      runCatching {
        tmpFile.setReadable(false, false)
        tmpFile.setReadable(true, true)
        tmpFile.setWritable(false, false)
        tmpFile.setWritable(true, true)
      }
      if (!tmpFile.renameTo(target)) {
        target.writeText(sb.toString())
        tmpFile.delete()
      }
      target
    }.onFailure { err ->
      Log.w(TAG, "exportYouTubeCookies skipped: ${err.message}")
    }.getOrNull()
  }

  /**
   * Exports host-matched live cookies from [CookieManager] for a non-YouTube URL (plus optional
   * iframe [referer]) into a private temporary Netscape cookie jar so generic HLS/DASH `yt-dlp`
   * fallbacks always preserve session/Cloudflare cookies across retries.
   * Caller MUST delete the returned file when finished.
   */
  private fun exportCookiesForUrl(
    context: Context,
    targetUrl: String,
    refererUrl: String?,
    originUrl: String? = null,
    headerCookie: String?,
    taskKey: String,
  ): File? {
    return runCatching {
      val cm = CookieManager.getInstance()
      val hostCookies = LinkedHashMap<String, LinkedHashMap<String, String>>()
      fun mergeCookieString(origin: String?, rawCookie: String?) {
        val raw = rawCookie?.trim().orEmpty()
        if (raw.isEmpty()) return
        val host =
          origin?.let { u ->
            runCatching { Uri.parse(u).host?.lowercase(Locale.US)?.trimEnd('.') }.getOrNull()
          }?.takeIf { it.isNotEmpty() } ?: return
        val map = hostCookies.getOrPut(host) { LinkedHashMap() }
        raw.split(';').forEach { pair ->
          val idx = pair.indexOf('=')
          if (idx > 0) {
            val name = pair.substring(0, idx).trim()
            val value = pair.substring(idx + 1).trim()
            if (
              name.isNotEmpty() &&
                name.none { it == '\r' || it == '\n' || it == '\t' } &&
                value.none { it == '\r' || it == '\n' || it == '\t' }
            ) {
              map[name] = value
            }
          }
        }
      }

      fun mergeParentDomainCookies(url: String?) {
        val rawUrl = url?.trim().orEmpty()
        if (rawUrl.isEmpty()) return
        val host =
          runCatching { Uri.parse(rawUrl).host?.lowercase(Locale.US)?.trimEnd('.') }
            .getOrNull()
            .orEmpty()
        val parts = host.split('.').filter { it.isNotEmpty() }
        if (parts.size >= 3) {
          val multiPartSuffix =
            setOf("co.uk", "org.uk", "ac.uk", "com.au", "net.au", "co.jp", "co.in", "com.br", "co.nz")
          val lastTwo = parts.takeLast(2).joinToString(".")
          val registrable =
            if (lastTwo in multiPartSuffix && parts.size >= 4) {
              parts.takeLast(3).joinToString(".")
            } else {
              lastTwo
            }
          val parentUrl = "https://$registrable/"
          mergeCookieString(parentUrl, runCatching { cm.getCookie(parentUrl) }.getOrNull())
          if (parts.size >= 4 && registrable != lastTwo) {
            val topUrl = "https://$lastTwo/"
            mergeCookieString(topUrl, runCatching { cm.getCookie(topUrl) }.getOrNull())
          }
        }
      }

      mergeCookieString(targetUrl, runCatching { cm.getCookie(targetUrl) }.getOrNull())
      mergeParentDomainCookies(targetUrl)
      if (!refererUrl.isNullOrBlank()) {
        mergeCookieString(refererUrl, runCatching { cm.getCookie(refererUrl) }.getOrNull())
        mergeParentDomainCookies(refererUrl)
      }
      if (!originUrl.isNullOrBlank()) {
        mergeCookieString(originUrl, runCatching { cm.getCookie(originUrl) }.getOrNull())
        mergeParentDomainCookies(originUrl)
      }
      if (!headerCookie.isNullOrBlank()) {
        mergeCookieString(targetUrl, headerCookie)
        if (!refererUrl.isNullOrBlank()) {
          mergeCookieString(refererUrl, headerCookie)
        }
        if (!originUrl.isNullOrBlank()) {
          mergeCookieString(originUrl, headerCookie)
        }
      }
      if (hostCookies.isEmpty() || hostCookies.values.all { it.isEmpty() }) {
        return null
      }

      val expiresEpoch = (System.currentTimeMillis() / 1000L) + 24L * 60L * 60L
      val sb = StringBuilder("# Netscape HTTP Cookie File\n")
      hostCookies.forEach { (host, pairs) ->
        val domainEntry = if (host.startsWith(".")) host else ".$host"
        pairs.forEach { (name, value) ->
          val secure =
            if (name.startsWith("__Secure-") || name.startsWith("__Host-")) "TRUE" else "FALSE"
          sb.append(domainEntry)
            .append("\tTRUE\t/\t")
            .append(secure)
            .append('\t')
            .append(expiresEpoch)
            .append('\t')
            .append(name)
            .append('\t')
            .append(value)
            .append('\n')
        }
      }
      val safeKey = taskKey.replace(Regex("""[^A-Za-z0-9_-]"""), "_").take(32)
      val tmpFile = File(context.cacheDir, "hls_cookies_${safeKey}_${System.nanoTime()}.txt")
      tmpFile.parentFile?.mkdirs()
      tmpFile.writeText(sb.toString(), Charsets.UTF_8)
      runCatching {
        tmpFile.setReadable(false, false)
        tmpFile.setReadable(true, true)
        tmpFile.setWritable(false, false)
        tmpFile.setWritable(true, true)
      }
      tmpFile
    }.onFailure { err ->
      Log.w(TAG, "exportCookiesForUrl skipped: ${err.message}")
    }.getOrNull()
  }

  /**
   * Cancels all currently running speculative metadata probes unconditionally while preserving
   * pinned download resolves across both slots.
   */
  fun cancelActiveFetch() {
    val toCancel =
      synchronized(slotLock) {
        slots.mapNotNull { slot ->
          val current = slot.activeFetch.get() ?: return@mapNotNull null
          if (isStatePinned(current)) return@mapNotNull null
          current.cancelled.set(true)
          slot.activeFetch.compareAndSet(current, null)
          slot to current
        }
      }
    toCancel.forEach { (slot, state) ->
      slot.warmWorker.abortActive()
      destroyProcessSafe(state.processId)
    }
  }

  /**
   * Cancels any active speculative metadata probe for a DIFFERENT YouTube [videoId].
   * Never kills an already in-flight fetch for the same video or any pinned download resolve.
   */
  fun cancelActiveFetchIfDifferent(videoId: String?) {
    val cleanVid = videoId?.trim()?.takeIf { it.isNotEmpty() }
    if (cleanVid == null) {
      cancelActiveFetch()
      return
    }
    val toCancel =
      synchronized(slotLock) {
        slots.mapNotNull { slot ->
          val current = slot.activeFetch.get() ?: return@mapNotNull null
          if (isStatePinned(current) || current.videoId == cleanVid) return@mapNotNull null
          current.cancelled.set(true)
          slot.activeFetch.compareAndSet(current, null)
          slot to current
        }
      }
    toCancel.forEach { (slot, state) ->
      slot.warmWorker.abortActive()
      destroyProcessSafe(state.processId)
    }
  }

  /**
   * Terminates an active `yt-dlp` subprocess by process ID or Rust task ID.
   */
  fun cancelProcess(processId: String) {
    val cleanId = processId.trim()
    if (cleanId.isEmpty() || !initialized) return
    val taskKey = cleanId.removePrefix("dl_")
    val candidates = linkedSetOf(cleanId)
    if (taskKey.isNotEmpty()) {
      activeDownloadProcs.remove(taskKey)?.let { candidates.add(it) }
      candidates.add(taskKey)
      candidates.add("dl_$taskKey")
    }
    candidates.forEach(::destroyProcessSafe)
  }

  private fun destroyProcessSafe(processId: String) {
    if (processId.isBlank() || !initialized) return
    if (cancelledProcessIds.size > 128) {
      cancelledProcessIds.clear()
    }
    cancelledProcessIds.add(processId)
    activeNativeDownloadProcs.remove(processId)?.let { proc ->
      runCatching { proc.destroy() }
      runCatching { proc.destroyForcibly() }
    }
    runCatching { YoutubeDL.getInstance().destroyProcessById(processId) }
  }

  private fun isCancellationThrowable(processId: String, err: Throwable): Boolean {
    if (cancelledProcessIds.remove(processId)) {
      return true
    }
    var cur: Throwable? = err
    var depth = 0
    while (cur != null && depth < 8) {
      if (
        cur is YoutubeDL.CanceledException ||
          cur is InterruptedException ||
          cur is java.io.InterruptedIOException ||
          cur is kotlinx.coroutines.CancellationException
      ) {
        return true
      }
      val msg = cur.message?.lowercase(Locale.US).orEmpty()
      if (msg.contains("canceled") || msg.contains("cancelled") || msg.contains("interrupted")) {
        return true
      }
      cur = cur.cause
      depth += 1
    }
    return false
  }

  private fun nextUniqueFetchProcessId(requestedId: String?): String {
    val seq = procSeq.incrementAndGet()
    val base = requestedId?.trim().orEmpty().ifEmpty { "yt_fetch" }
    return "${base}_$seq"
  }

  private fun allocateDownloadProcessId(taskKey: String): String {
    val nextId = "dl_${taskKey}_${procSeq.incrementAndGet()}"
    val previousId = activeDownloadProcs.put(taskKey, nextId)
    if (previousId != null && previousId != nextId) {
      destroyProcessSafe(previousId)
    }
    return nextId
  }

  private fun stripYouTubePlaylistParamIfWatchUrl(cleanUrl: String, videoId: String?): String {
    if (videoId == null) return cleanUrl
    if (
      cleanUrl.contains("/watch?", ignoreCase = true) &&
        cleanUrl.contains("list=", ignoreCase = true)
    ) {
      return "https://www.youtube.com/watch?v=$videoId"
    }
    return cleanUrl
  }

  private fun buildYouTubeStrategy0ExtractorArgs(
    poToken: String,
    visitorData: String,
  ): String {
    val sb = StringBuilder(FAST_YOUTUBE_EXTRACTOR_ARGS)
    if (visitorData.isNotEmpty() && !visitorData.contains(';')) {
      sb.append(";visitor_data=").append(visitorData)
    }
    if (poToken.isNotEmpty() && !poToken.contains(';')) {
      sb.append(";po_token=web.gvs+").append(poToken)
    }
    return sb.toString()
  }

  /**
   * Acquires one of the 2 isolated fetch slots:
   * - `pinned=true` acquires a permit from the fair FIFO `pinnedSlotSemaphore` (waiting up to
   *   90s without silently swallowing interruptions) and loops inside the permit until a free or
   *   preemptible speculative slot is assigned, preventing premature 1-4ms rejections when a prior
   *   task is mid-exit.
   * - `pinned=false` reserves at least 1 slot for pinned downloads (`availablePermits() >= 2` and
   *   no other speculative probe running) and yields immediately if pinned work is active.
   */
  private fun acquireSlot(
    incomingVideoId: String?,
    uniqueProcId: String,
    isDownloadPinned: Boolean,
  ): Pair<FetchSlot, ActiveFetchState>? {
    val deadlineMs = SystemClock.elapsedRealtime() + PINNED_SLOT_WAIT_MS
    var holdsPinnedPermit = false
    if (isDownloadPinned) {
      while (!holdsPinnedPermit) {
        val remainingMs = deadlineMs - SystemClock.elapsedRealtime()
        if (remainingMs <= 0L) {
          Log.w(TAG, "Timed out after ${PINNED_SLOT_WAIT_MS}ms waiting for pinned yt-dlp slot ($uniqueProcId)")
          return null
        }
        try {
          holdsPinnedPermit = pinnedSlotSemaphore.tryAcquire(remainingMs, TimeUnit.MILLISECONDS)
        } catch (_: InterruptedException) {
          Thread.currentThread().interrupt()
          Log.w(TAG, "Interrupted waiting for pinned yt-dlp slot ($uniqueProcId)")
          return null
        }
      }
    } else {
      if (pinnedSlotSemaphore.availablePermits() < MAX_PINNED_SLOTS || !activeSpeculativeCount.compareAndSet(0, 1)) {
        Log.i(TAG, "Skipping speculative yt-dlp fetch ($uniqueProcId) to keep pinned download slot free")
        return null
      }
    }

    while (true) {
      var superseded: Pair<FetchSlot, ActiveFetchState>? = null
      val chosen: Pair<FetchSlot, ActiveFetchState>? =
        synchronized(slotLock) {
          val freeSlot = slots.firstOrNull { it.activeFetch.get() == null }
          if (freeSlot != null) {
            val state =
              ActiveFetchState(
                seq = activeFetchSeq.incrementAndGet(),
                slotId = freeSlot.slotId,
                videoId = incomingVideoId,
                processId = uniqueProcId,
                isDownloadPinned = isDownloadPinned,
              )
            freeSlot.activeFetch.set(state)
            freeSlot to state
          } else if (isDownloadPinned) {
            // Immediately preempt any speculative (non-pinned) fetch holding a slot.
            val victimSlot =
              slots.firstOrNull { slot ->
                val st = slot.activeFetch.get()
                st != null && !isStatePinned(st)
              }
            if (victimSlot == null) {
              null
            } else {
              val victimState = victimSlot.activeFetch.get()
              if (victimState != null) {
                victimState.cancelled.set(true)
                superseded = victimSlot to victimState
              }
              val state =
                ActiveFetchState(
                  seq = activeFetchSeq.incrementAndGet(),
                  slotId = victimSlot.slotId,
                  videoId = incomingVideoId,
                  processId = uniqueProcId,
                  isDownloadPinned = true,
                )
              victimSlot.activeFetch.set(state)
              victimSlot to state
            }
          } else {
            null
          }
        }

      if (chosen != null) {
        superseded?.let { (victimSlot, victimState) ->
          Log.i(TAG, "Preempting speculative yt-dlp slot=${victimSlot.slotId} (${victimState.processId}) for pinned $uniqueProcId")
          victimSlot.warmWorker.abortActive()
          destroyProcessSafe(victimState.processId)
          runCatching { victimState.exitedLatch.await(300L, TimeUnit.MILLISECONDS) }
        }
        return chosen
      }

      if (!isDownloadPinned) {
        activeSpeculativeCount.compareAndSet(1, 0)
        Log.i(TAG, "Skipping speculative yt-dlp fetch ($uniqueProcId) while slots are occupied")
        return null
      }

      // We hold a pinned permit while a previous task is finishing its finally cleanup: wait briefly.
      if (SystemClock.elapsedRealtime() >= deadlineMs) {
        pinnedSlotSemaphore.release()
        Log.w(TAG, "Timed out after ${PINNED_SLOT_WAIT_MS}ms waiting for exiting yt-dlp slot ($uniqueProcId)")
        return null
      }
      try {
        Thread.sleep(25L)
      } catch (_: InterruptedException) {
        Thread.currentThread().interrupt()
        pinnedSlotSemaphore.release()
        Log.w(TAG, "Interrupted while acquiring yt-dlp slot ($uniqueProcId)")
        return null
      }
    }
  }

  /**
   * 2-slot concurrent metadata runner controlled strictly by Rust's 3-strategy extraction ladder:
   * - Tries the slot's warm persistent Python `yt_dlp` worker first (zero cold-import penalty).
   * - Falls back seamlessly to `YoutubeDL.getInstance().execute(...)` on any daemon error, crash,
   *   timeout, or empty response for zero regression.
   */
  fun fetchInfoJson(
    url: String,
    processId: String = "yt_fetch",
    strategy: Int = 0,
  ): String {
    val cleanUrl = url.trim()
    if (!isSafeHttpUrl(cleanUrl)) {
      return "__ERR__:Invalid or unsupported YouTube URL"
    }
    val ctx = appContext ?: return "__ERR__:Application context unavailable"
    if (!ensureInitializedBlocking(ctx)) {
      return "__ERR__:Embedded yt-dlp engine unavailable"
    }

    val incomingVideoId = BrowserTabManager.extractYouTubeVideoId(cleanUrl)
    val effectiveUrl = stripYouTubePlaylistParamIfWatchUrl(cleanUrl, incomingVideoId)
    val qjsFile = resolveQuickJsBinary(ctx)
    val isDownloadPinned =
      processId.trim().startsWith("yt_dl_") ||
        (incomingVideoId != null && pinnedVideoIds.contains(incomingVideoId))
    val uniqueProcId = nextUniqueFetchProcessId(processId)

    val acquired = acquireSlot(incomingVideoId, uniqueProcId, isDownloadPinned)
      ?: return if (isDownloadPinned) {
        "__ERR__:Timed out waiting for active download resolve"
      } else {
        "__YTDLP_CANCELLED__"
      }

    val (slot, currentState) = acquired
    activeFetchCount.incrementAndGet()

    return try {
      if (currentState.cancelled.get()) {
        return "__YTDLP_CANCELLED__"
      }
      // Only clear the slot cache on Strategy 2 (last-resort recovery); Strategy 0 and 1 MUST reuse
      // the cached player JS so resolves stay in the ~2-5s range instead of 20-28s cold downloads.
      if (strategy == 2) {
        if (currentState.cancelled.get()) {
          return "__YTDLP_CANCELLED__"
        }
        clearSlotCacheDir(ctx, slot.slotId)
      }
      val cacheDir = resolveSlotCacheDir(ctx, slot.slotId)
      val useNoCacheDir = false
      val isYouTubeTarget = incomingVideoId != null || isYouTubeUrl(effectiveUrl)
      val cookiesFile =
        when (strategy) {
          0 -> if (isYouTubeTarget) exportYouTubeCookies(ctx) else null
          else -> null
        }
      val hasCookies = cookiesFile != null && cookiesFile.isFile
      val poToken =
        if (isYouTubeTarget) BrowserTabManager.getLatestYoutubePoToken(incomingVideoId) else ""
      val visitorData =
        if (isYouTubeTarget) BrowserTabManager.getLatestYoutubeVisitorData(incomingVideoId) else ""
      val (extractorArgs, clientLabel) =
        if (!isYouTubeTarget) {
          null to "non_yt"
        } else if (strategy == 0) {
          val s0Args = buildYouTubeStrategy0ExtractorArgs(poToken, visitorData)
          val tokenTag =
            buildString {
              if (hasCookies) append(",cookies")
              if (poToken.isNotEmpty()) append(",pot")
              if (visitorData.isNotEmpty()) append(",vd")
            }
          s0Args to "default(fast$tokenTag)"
        } else if (strategy == 1) {
          STRATEGY1_ALT_CLIENT_EXTRACTOR_ARGS to "alt_clients(web_safari,mweb,android_sdkless,tv_simply,cookieless)"
        } else {
          null to "default(reset_cache,cookieless)"
        }
      if (currentState.cancelled.get()) {
        return "__YTDLP_CANCELLED__"
      }

      executeDumpSingleJson(
        ctx = ctx,
        slot = slot,
        cleanUrl = effectiveUrl,
        fetchState = currentState,
        processId = uniqueProcId,
        strategy = strategy,
        clientLabel = clientLabel,
        cacheDir = cacheDir,
        useNoCacheDir = useNoCacheDir,
        qjsFile = qjsFile,
        cookiesFile = cookiesFile,
        extractorArgs = extractorArgs,
        isYouTubeTarget = isYouTubeTarget,
        poToken = poToken,
        visitorData = visitorData,
      )
    } finally {
      activeFetchCount.decrementAndGet()
      currentState.exitedLatch.countDown()
      synchronized(slotLock) {
        slot.activeFetch.compareAndSet(currentState, null)
      }
      if (isDownloadPinned) {
        pinnedSlotSemaphore.release()
      } else {
        activeSpeculativeCount.updateAndGet { cur -> (cur - 1).coerceAtLeast(0) }
      }
      cancelledProcessIds.remove(currentState.processId)
      cancelledProcessIds.remove(uniqueProcId)
    }
  }

  private fun extractJsonObjectLine(rawStdout: String): String? {
    if (rawStdout.isBlank()) return null
    rawStdout
      .lineSequence()
      .map { it.trim() }
      .firstOrNull { it.startsWith("{") && it.endsWith("}") }
      ?.let { return it }
    val trimmed = rawStdout.trim()
    return trimmed.takeIf { it.startsWith("{") && it.endsWith("}") }
  }

  private fun isPrintTemplateSyntaxError(errorText: String): Boolean {
    val lower = errorText.lowercase(Locale.US)
    return lower.contains("--print") ||
      lower.contains("unrecognized") ||
      lower.contains("no such option") ||
      lower.contains("output template") ||
      lower.contains("invalid syntax")
  }

  private fun isRemoteComponentsUnsupportedError(errorText: String): Boolean {
    val lower = errorText.lowercase(Locale.US)
    return lower.contains("remote-components") &&
      (lower.contains("no such option") ||
        lower.contains("unrecognized") ||
        lower.contains("invalid option") ||
        lower.contains("unknown option") ||
        lower.contains("unexpected keyword"))
  }

  private fun is403OrFormatUnavailableError(errorText: String): Boolean {
    val lower = errorText.lowercase(Locale.US)
    return lower.contains("403") ||
      lower.contains("forbidden") ||
      lower.contains("requested format is not available") ||
      lower.contains("format is not available") ||
      lower.contains("no video formats")
  }

  private fun executeMetadataInvocation(
    cleanUrl: String,
    fetchState: ActiveFetchState,
    processId: String,
    strategy: Int,
    clientLabel: String,
    cacheDir: File,
    useNoCacheDir: Boolean,
    qjsFile: File?,
    cookiesFile: File?,
    extractorArgs: String?,
    activeProxy: String?,
    useSlimPrint: Boolean,
    modeLabel: String,
    allowRemoteComponentsRetry: Boolean = true,
  ): Pair<String, Boolean> {
    val useRemoteComponents = remoteComponentsSupported.get()
    val startMs = SystemClock.elapsedRealtime()
    val result =
      runCatching {
        val request =
          YoutubeDLRequest(cleanUrl).apply {
            if (useSlimPrint) {
              addOption("--skip-download")
              addOption("--print", SLIM_JSON_PRINT_TEMPLATE)
            } else {
              addOption("--dump-single-json")
              addOption("--skip-download")
            }
            addOption("--no-playlist")
            addOption("--ignore-config")
            addOption("--ignore-no-formats-error")
            addOption("--no-check-formats")
            addOption("--no-warnings")
            addOption("--no-check-certificates")
            addOption("--no-write-subs")
            addOption("--no-write-auto-subs")
            addOption("--no-write-thumbnail")
            addOption("--no-write-comments")
            addOption("--socket-timeout", "10")
            addOption("--retries", "1")
            if (useNoCacheDir) {
              addOption("--no-cache-dir")
            } else {
              addOption("--cache-dir", cacheDir.absolutePath)
            }
            if (qjsFile != null) {
              addOption("--js-runtimes", "quickjs:${qjsFile.absolutePath}")
            }
            if (useRemoteComponents) {
              addOption("--remote-components", "ejs:github")
            }
            if (!extractorArgs.isNullOrBlank()) {
              addOption("--extractor-args", extractorArgs)
            }
            if (!activeProxy.isNullOrBlank()) {
              addOption("--proxy", activeProxy)
            }
            if (cookiesFile != null && cookiesFile.isFile) {
              addOption("--cookies", cookiesFile.absolutePath)
            }
          }
        val ctx = appContext
        val tmpDir = if (ctx != null) ensureSafeColdPythonEnv(ctx) else cacheDir
        if (fetchState.cancelled.get()) {
          return "__YTDLP_CANCELLED__" to false
        }
        if (tmpDir.isDirectory) {
          request.addOption("--paths", "temp:${tmpDir.absolutePath}")
        }
        val response = YoutubeDL.getInstance().execute(request, processId)
        val rawOut = response.out.orEmpty()
        val elapsedMs = (SystemClock.elapsedRealtime() - startMs).coerceAtLeast(0L)
        if (fetchState.cancelled.get()) {
          cancelledProcessIds.remove(processId)
          Log.i(TAG, "yt-dlp slot=${fetchState.slotId} strategy=$strategy ($modeLabel) cancelled in ${elapsedMs}ms for $cleanUrl")
          return "__YTDLP_CANCELLED__" to false
        }
        val jsonLine = extractJsonObjectLine(rawOut)
        if (!jsonLine.isNullOrEmpty()) {
          Log.i(
            TAG,
            "yt-dlp strategy=$strategy finished in ${elapsedMs}ms (slot=${fetchState.slotId}, mode=$modeLabel, client=$clientLabel, bytes=${jsonLine.length}) for $cleanUrl",
          )
          jsonLine to false
        } else {
          val rawErr = response.err.orEmpty()
          val lowerErr = rawErr.lowercase(Locale.US)
          if (
            cancelledProcessIds.remove(processId) ||
              lowerErr.contains("canceled") ||
              lowerErr.contains("cancelled") ||
              lowerErr.contains("interrupted")
          ) {
            Log.i(TAG, "yt-dlp slot=${fetchState.slotId} strategy=$strategy ($modeLabel) cancelled in ${elapsedMs}ms for $cleanUrl")
            "__YTDLP_CANCELLED__" to false
          } else {
            val errDetail = extractYtDlpErrorSummary(rawErr)
            val shouldRetryWithDumpJson =
              useSlimPrint &&
                (rawOut.isBlank() || !rawOut.trim().startsWith("{")) &&
                (errDetail.isEmpty() || isPrintTemplateSyntaxError(rawErr))
            val fallbackReason =
              when {
                errDetail.isNotEmpty() -> errDetail
                rawOut.isBlank() -> "yt-dlp returned empty JSON output"
                else -> "yt-dlp returned non-JSON stdout"
              }
            Log.w(
              TAG,
              "yt-dlp slot=${fetchState.slotId} strategy=$strategy ($modeLabel) produced no JSON in ${elapsedMs}ms " +
                "(proxy=${activeProxy ?: "direct"}, retryDumpJson=$shouldRetryWithDumpJson, stdoutLen=${rawOut.length}) for $cleanUrl: $fallbackReason",
            )
            "__ERR__:$fallbackReason" to shouldRetryWithDumpJson
          }
        }
      }.getOrElse { err ->
        val elapsedMs = (SystemClock.elapsedRealtime() - startMs).coerceAtLeast(0L)
        if (fetchState.cancelled.get() || isCancellationThrowable(processId, err)) {
          cancelledProcessIds.remove(processId)
          Log.i(TAG, "yt-dlp slot=${fetchState.slotId} strategy=$strategy ($modeLabel) cancelled in ${elapsedMs}ms for $cleanUrl")
          "__YTDLP_CANCELLED__" to false
        } else {
          val shortErr = extractYtDlpErrorSummary(err.message)
          val shouldRetryWithDumpJson = useSlimPrint && isPrintTemplateSyntaxError(err.message.orEmpty())
          Log.w(
            TAG,
            "yt-dlp slot=${fetchState.slotId} strategy=$strategy ($modeLabel) failed in ${elapsedMs}ms " +
              "(proxy=${activeProxy ?: "direct"}, retryDumpJson=$shouldRetryWithDumpJson) for $cleanUrl: $shortErr",
          )
          "__ERR__:${shortErr.ifEmpty { "yt-dlp metadata extraction failed" }}" to shouldRetryWithDumpJson
        }
      }

    if (
      useRemoteComponents &&
      allowRemoteComponentsRetry &&
      result.first.startsWith("__ERR__:") &&
      isRemoteComponentsUnsupportedError(result.first) &&
      !fetchState.cancelled.get()
    ) {
      remoteComponentsSupported.set(false)
      val retryProcId = "${processId}_no_rc"
      synchronized(slotLock) {
        if (fetchState.cancelled.get()) {
          return "__YTDLP_CANCELLED__" to false
        }
        fetchState.processId = retryProcId
      }
      Log.w(TAG, "Disabling --remote-components (unsupported by current yt-dlp binary) and retrying $modeLabel")
      return executeMetadataInvocation(
        cleanUrl = cleanUrl,
        fetchState = fetchState,
        processId = retryProcId,
        strategy = strategy,
        clientLabel = clientLabel,
        cacheDir = cacheDir,
        useNoCacheDir = useNoCacheDir,
        qjsFile = qjsFile,
        cookiesFile = cookiesFile,
        extractorArgs = extractorArgs,
        activeProxy = activeProxy,
        useSlimPrint = useSlimPrint,
        modeLabel = "${modeLabel}_no_rc",
        allowRemoteComponentsRetry = false,
      )
    }
    return result
  }

  private fun executeDumpSingleJson(
    ctx: Context,
    slot: FetchSlot,
    cleanUrl: String,
    fetchState: ActiveFetchState,
    processId: String,
    strategy: Int,
    clientLabel: String,
    cacheDir: File,
    useNoCacheDir: Boolean,
    qjsFile: File?,
    cookiesFile: File?,
    extractorArgs: String?,
    isYouTubeTarget: Boolean,
    poToken: String = "",
    visitorData: String = "",
  ): String {
    val activeProxy =
      try {
        resolveProxyForUrl(cleanUrl = cleanUrl, forceDirect = false)
      } catch (e: IllegalStateException) {
        return "__ERR__:${e.message}"
      }

    // Fast path: persistent warm Python yt_dlp daemon for this slot (zero cold-import penalty).
    val warmStartMs = SystemClock.elapsedRealtime()
    val warmOutcome =
      slot.warmWorker.execute(
        ctx = ctx,
        reqId = processId,
        url = cleanUrl,
        strategy = strategy,
        isYouTubeTarget = isYouTubeTarget,
        poToken = poToken,
        visitorData = visitorData,
        cookieFile = cookiesFile,
        cacheDir = if (useNoCacheDir) null else cacheDir,
        qjsFile = qjsFile,
        useRemoteComponents = remoteComponentsSupported.get(),
        proxy = activeProxy,
        fetchState = fetchState,
      )
    if (warmOutcome.cancelled || fetchState.cancelled.get()) {
      return "__YTDLP_CANCELLED__"
    }
    val warmJson = warmOutcome.json
    if (!warmJson.isNullOrEmpty() && warmJson.startsWith("{") && warmJson.endsWith("}")) {
      val elapsedMs = (SystemClock.elapsedRealtime() - warmStartMs).coerceAtLeast(0L)
      Log.i(
        TAG,
        "yt-dlp strategy=$strategy finished in ${elapsedMs}ms (slot=${slot.slotId}, mode=warm_worker, client=$clientLabel, ${slot.warmWorker.lastEjsStats}, bytes=${warmJson.length}) for $cleanUrl",
      )
      return warmJson
    }
    val warmElapsedMs = (SystemClock.elapsedRealtime() - warmStartMs).coerceAtLeast(0L)
    if (isRemoteComponentsUnsupportedError(warmOutcome.error)) {
      remoteComponentsSupported.set(false)
    }
    if (!warmOutcome.daemonFailed) {
      val cleanErr = warmOutcome.error.ifBlank { "yt-dlp metadata extraction failed" }
      Log.w(
        TAG,
        "Warm worker slot=${slot.slotId} strategy=$strategy returned extractor error in ${warmElapsedMs}ms " +
          "(daemonFailed=false, skipping redundant cold execute): ${cleanErr.take(240)}",
      )
      return "__ERR__:$cleanErr"
    }
    val totalDeadlineMs = warmStartMs + 40_000L
    val remainingForColdMs = totalDeadlineMs - SystemClock.elapsedRealtime()
    if (remainingForColdMs < 8_000L) {
      Log.w(
        TAG,
        "Warm worker slot=${slot.slotId} strategy=$strategy failed after ${warmElapsedMs}ms " +
          "(remainingMs=${remainingForColdMs} < 8000; skipping cold YoutubeDL.execute): ${warmOutcome.error.take(240)}",
      )
      return "__ERR__:__YTDLP_LOCAL_TIMEOUT__"
    }
    Log.w(
      TAG,
      "Warm worker slot=${slot.slotId} strategy=$strategy fell back to cold YoutubeDL.execute in ${warmElapsedMs}ms " +
        "(daemonFailed=true, remainingMs=${remainingForColdMs}): ${warmOutcome.error.take(240)}",
    )

    // Cold fallback strictly when the persistent warm Python worker failed/crashed/timed out
    // AND sufficient caller deadline remains.
    val useSlimPrint = strategy == 0
    var (firstResult, shouldRetryWithDumpJson) =
      executeMetadataInvocation(
        cleanUrl = cleanUrl,
        fetchState = fetchState,
        processId = processId,
        strategy = strategy,
        clientLabel = clientLabel,
        cacheDir = cacheDir,
        useNoCacheDir = useNoCacheDir,
        qjsFile = qjsFile,
        cookiesFile = cookiesFile,
        extractorArgs = extractorArgs,
        activeProxy = activeProxy,
        useSlimPrint = useSlimPrint,
        modeLabel = if (useSlimPrint) "print_slim" else "dump_single_json",
      )

    if (
      isYouTubeTarget &&
      firstResult.startsWith("__ERR__:") &&
      is403OrFormatUnavailableError(firstResult) &&
      !fetchState.cancelled.get() &&
      ensureUpToDateOn403(ctx) &&
      !fetchState.cancelled.get()
    ) {
      val updatedProcId = "${processId}_upd"
      synchronized(slotLock) {
        if (fetchState.cancelled.get()) {
          return "__YTDLP_CANCELLED__"
        }
        fetchState.processId = updatedProcId
      }
      Log.i(TAG, "Retrying yt-dlp slot=${slot.slotId} strategy=$strategy after on-demand STABLE update for $cleanUrl")
      val updatedPair =
        executeMetadataInvocation(
          cleanUrl = cleanUrl,
          fetchState = fetchState,
          processId = updatedProcId,
          strategy = strategy,
          clientLabel = clientLabel,
          cacheDir = cacheDir,
          useNoCacheDir = useNoCacheDir,
          qjsFile = qjsFile,
          cookiesFile = cookiesFile,
          extractorArgs = extractorArgs,
          activeProxy = activeProxy,
          useSlimPrint = useSlimPrint,
          modeLabel = if (useSlimPrint) "print_slim_updated" else "dump_single_json_updated",
        )
      firstResult = updatedPair.first
      shouldRetryWithDumpJson = updatedPair.second
    }

    // Never silently retry directly without --proxy when the top Tor/Orbot switch is ON.
    if (!shouldRetryWithDumpJson || fetchState.cancelled.get()) {
      return firstResult
    }

    val fallbackProcId = "${processId}_j"
    synchronized(slotLock) {
      if (fetchState.cancelled.get()) {
        return "__YTDLP_CANCELLED__"
      }
      fetchState.processId = fallbackProcId
    }
    Log.i(TAG, "Retrying yt-dlp slot=${slot.slotId} strategy=$strategy with --dump-single-json fallback for $cleanUrl")
    val (retryResult, _) =
      executeMetadataInvocation(
        cleanUrl = cleanUrl,
        fetchState = fetchState,
        processId = fallbackProcId,
        strategy = strategy,
        clientLabel = clientLabel,
        cacheDir = cacheDir,
        useNoCacheDir = useNoCacheDir,
        qjsFile = qjsFile,
        cookiesFile = cookiesFile,
        extractorArgs = extractorArgs,
        activeProxy = activeProxy,
        useSlimPrint = false,
        modeLabel = "dump_single_json_fallback",
      )
    return retryResult
  }

  /**
   * Multi-client default-first single-track fallback downloader invoked by Rust ONLY if Rust's
   * fast direct 16-conn HTTP engine encounters HTTP 403/410 or HLS/SABR on a specific track.
   */
  fun downloadTrackFallback(
    taskId: String,
    webpageUrl: String,
    formatId: String,
    outputPartPath: String,
    isAudio: Boolean,
    headers: Map<String, String> = emptyMap(),
  ): Boolean =
    downloadTrackFallbackWithError(
      taskId = taskId,
      webpageUrl = webpageUrl,
      formatId = formatId,
      outputPartPath = outputPartPath,
      isAudio = isAudio,
      headers = headers,
    ) == null

  /**
   * Returns `null` on success, or a structured error string on failure (`UNSUPPORTED_URL:<msg>`,
   * `TOR_UNREACHABLE:<msg>`, `HTTP_403:<msg>`, or the actual `yt-dlp` error summary).
   */
  fun downloadTrackFallbackWithError(
    taskId: String,
    webpageUrl: String,
    formatId: String,
    outputPartPath: String,
    isAudio: Boolean,
    headers: Map<String, String> = emptyMap(),
  ): String? {
    val cleanTaskId = taskId.trim()
    val cleanUrl = webpageUrl.trim()
    val rawFormat = formatId.trim()
    val cleanOutput = outputPartPath.trim()
    if (
      cleanTaskId.isEmpty() ||
        !isSafeHttpUrl(cleanUrl) ||
        cleanOutput.isEmpty() ||
        cleanOutput.startsWith("-")
    ) {
      Log.w(TAG, "Rejected invalid yt-dlp fallback arguments for task=$cleanTaskId")
      return "Invalid yt-dlp fallback arguments"
    }
    val ctx = appContext ?: return "yt-dlp engine context unavailable"
    if (!ensureInitializedBlocking(ctx)) {
      return "yt-dlp engine failed to initialize"
    }

    val taskKey = cleanTaskId.removePrefix("dl_").ifEmpty { cleanTaskId }
    val outFile = File(cleanOutput)
    val qjsFile = resolveQuickJsBinary(ctx)
    val cacheDir = resolveSlotCacheDir(ctx, 0)
    val incomingVideoId = BrowserTabManager.extractYouTubeVideoId(cleanUrl)
    val effectiveUrl = stripYouTubePlaylistParamIfWatchUrl(cleanUrl, incomingVideoId)
    val isYouTubeTarget = incomingVideoId != null || isYouTubeUrl(effectiveUrl)
    val cleanFormat =
      if (!isYouTubeTarget && !isAudio && (rawFormat.isEmpty() || rawFormat.equals("bestvideo", ignoreCase = true))) {
        GENERIC_VIDEO_FALLBACK_SELECTOR
      } else {
        rawFormat
      }
    val formatAllowed =
      if (isYouTubeTarget) {
        validFormatIdRegex.matches(cleanFormat) && !cleanFormat.startsWith("-") && !cleanFormat.contains('+')
      } else {
        safeFormatSelectorRegex.matches(cleanFormat) && !cleanFormat.startsWith("-")
      }
    if (!formatAllowed) {
      Log.w(TAG, "Rejected invalid yt-dlp format selector='$cleanFormat' for task=$cleanTaskId")
      return "Invalid yt-dlp format selector '$cleanFormat'"
    }
    val baseHeaders =
      LinkedHashMap(sanitizeForwardHeaders(headers)).apply {
        if (!isYouTubeTarget && keys.none { it.equals("Origin", ignoreCase = true) }) {
          val ref = entries.firstOrNull { it.key.equals("Referer", ignoreCase = true) }?.value
          val derivedOrigin = ref?.let(::extractOriginFromUrl)
          if (!derivedOrigin.isNullOrBlank()) {
            put("Origin", derivedOrigin)
          }
        }
      }
    val sanitizedHeaders =
      if (!isYouTubeTarget && baseHeaders.keys.none { it.equals("Cookie", ignoreCase = true) }) {
        val cm = CookieManager.getInstance()
        val liveParts =
          listOfNotNull(
            runCatching { cm.getCookie(effectiveUrl) }.getOrNull(),
            baseHeaders["Referer"]?.let { ref -> runCatching { cm.getCookie(ref) }.getOrNull() },
            baseHeaders["Origin"]?.let { ori -> runCatching { cm.getCookie(ori) }.getOrNull() },
          )
            .map { it.trim() }
            .filter { it.isNotEmpty() && it.none { ch -> ch == '\r' || ch == '\n' || ch.isISOControl() } }
        val mergedLiveCookie =
          if (liveParts.isEmpty()) {
            null
          } else {
            val dedup = LinkedHashMap<String, String>()
            liveParts.forEach { raw ->
              raw.split(';').forEach { pair ->
                val idx = pair.indexOf('=')
                if (idx > 0) {
                  val k = pair.substring(0, idx).trim()
                  val v = pair.substring(idx + 1).trim()
                  if (k.isNotEmpty()) dedup[k] = v
                }
              }
            }
            dedup.entries.joinToString("; ") { "${it.key}=${it.value}" }.take(2048).takeIf { it.isNotEmpty() }
          }
        if (mergedLiveCookie != null) {
          LinkedHashMap(baseHeaders).apply { put("Cookie", mergedLiveCookie) }
        } else {
          baseHeaders
        }
      } else {
        baseHeaders
      }
    val retryHeaders =
      if (isYouTubeTarget) {
        sanitizedHeaders.filterKeys { !it.equals("User-Agent", ignoreCase = true) }
      } else {
        sanitizedHeaders
      }
    val initialProxy =
      try {
        resolveProxyForUrl(cleanUrl = effectiveUrl, forceDirect = false)
      } catch (e: IllegalStateException) {
        val msg =
          e.message?.takeIf { it.isNotBlank() }
            ?: "Tor/Orbot switch is ON, but Orbot is not running/reachable — start Orbot or turn OFF the Tor switch"
        Log.w(TAG, "Aborting yt-dlp track fallback (task=$cleanTaskId): $msg")
        return "TOR_UNREACHABLE:$msg"
      }
    val tempGenericCookieJar =
      if (!isYouTubeTarget) {
        exportCookiesForUrl(
          context = ctx,
          targetUrl = effectiveUrl,
          refererUrl = sanitizedHeaders["Referer"],
          originUrl = sanitizedHeaders["Origin"],
          headerCookie = sanitizedHeaders["Cookie"],
          taskKey = taskKey,
        )
      } else {
        null
      }
    val fullCookiesFile =
      if (isYouTubeTarget) exportYouTubeCookies(ctx) else tempGenericCookieJar

    val isDirectPlaylist = !isYouTubeTarget && isDirectPlaylistUrl(effectiveUrl)
    val attempt1Format =
      if (isAudio && isYouTubeTarget && cleanFormat.matches(Regex("^\\d+(-[A-Za-z0-9_]+)?$"))) {
        val baseItag = cleanFormat.substringBefore('-')
        "$baseItag[format_note*=original]/$baseItag[language_preference>=0]/$AUDIO_RETRY_FORMAT_SELECTOR"
      } else {
        cleanFormat
      }
    try {
      val attempt1ProcId = allocateDownloadProcessId(taskKey)
      Log.i(
        TAG,
        "Starting yt-dlp track fallback attempt=1 (task=$cleanTaskId, proc=$attempt1ProcId, " +
          "format=$attempt1Format, playlist=$isDirectPlaylist, proxy=${initialProxy ?: "direct"}, " +
          "cookies=${fullCookiesFile != null && fullCookiesFile.isFile}, " +
          "referer=${!sanitizedHeaders["Referer"].isNullOrBlank()}, " +
          "origin=${!sanitizedHeaders["Origin"].isNullOrBlank()})",
      )
      val attempt1 =
        executeDownloadTrackAttempt(
          cleanTaskId = cleanTaskId,
          taskKey = taskKey,
          processId = attempt1ProcId,
          attemptIndex = 1,
          cleanUrl = effectiveUrl,
          formatSelector = attempt1Format,
          outFile = outFile,
          cacheDir = cacheDir,
          qjsFile = qjsFile,
          cookiesFile = fullCookiesFile,
          extractorArgs = null,
          activeProxy = initialProxy,
          isAudio = isAudio,
          headers = sanitizedHeaders,
        )
      if (attempt1.succeeded) {
        return null
      }
      if (attempt1.cancelled) {
        return "yt-dlp fallback cancelled"
      }
      if (attempt1.errorText.contains("unsupported url", ignoreCase = true)) {
        val reason = attempt1.errorText.ifBlank { "Unsupported URL" }
        Log.w(
          TAG,
          "Aborting yt-dlp track fallback immediately for unsupported URL (task=$cleanTaskId): $reason",
        )
        return "UNSUPPORTED_URL:$reason"
      }
      if (isDirectPlaylist && isHttp403Error(attempt1.errorText)) {
        val reason = attempt1.errorText.ifBlank { "HTTP Error 403: Forbidden" }
        Log.w(
          TAG,
          "Aborting generic playlist fallback immediately after attempt=1 HTTP 403 " +
            "(task=$cleanTaskId, cookies=${fullCookiesFile != null && fullCookiesFile.isFile}, " +
            "referer=${!sanitizedHeaders["Referer"].isNullOrBlank()}): $reason",
        )
        return "HTTP_403:$reason"
      }

      // Never silently retry directly without --proxy when the top Tor/Orbot switch is ON.

      if (isYouTubeTarget) {
        ensureUpToDateOn403(ctx)
        if (isCacheInvalidationError(attempt1.errorText)) {
          clearSlotCacheDir(ctx, 0)
        }
      }

      val retryProxy =
        try {
          resolveProxyForUrl(cleanUrl = effectiveUrl, forceDirect = false)
        } catch (e: IllegalStateException) {
          val msg =
            e.message?.takeIf { it.isNotBlank() }
              ?: "Tor/Orbot switch is ON, but Orbot is not running/reachable — start Orbot or turn OFF the Tor switch"
          Log.w(TAG, "Aborting yt-dlp retry (task=$cleanTaskId): $msg")
          return "TOR_UNREACHABLE:$msg"
        }
      val retrySelector =
        if (isAudio) {
          AUDIO_RETRY_FORMAT_SELECTOR
        } else if (isYouTubeTarget) {
          buildRetryVideoSelector(cleanFormat)
        } else {
          GENERIC_VIDEO_FALLBACK_SELECTOR
        }
      // Always keep host-matched cookies for non-YouTube HLS fallbacks instead of dropping to cookies=false.
      val retryCookies = if (isYouTubeTarget) exportYouTubeCookies(ctx) else tempGenericCookieJar
      val attempt2ProcId = allocateDownloadProcessId(taskKey)
      Log.i(
        TAG,
        "Retrying yt-dlp track fallback with default clients and selector='$retrySelector' " +
          "(task=$cleanTaskId, proc=$attempt2ProcId, origFormat=$cleanFormat, proxy=${retryProxy ?: "direct"}, cookies=${retryCookies != null})",
      )
      val attempt2 =
        executeDownloadTrackAttempt(
          cleanTaskId = cleanTaskId,
          taskKey = taskKey,
          processId = attempt2ProcId,
          attemptIndex = 2,
          cleanUrl = effectiveUrl,
          formatSelector = retrySelector,
          outFile = outFile,
          cacheDir = resolveSlotCacheDir(ctx, 0),
          qjsFile = qjsFile,
          cookiesFile = retryCookies,
          extractorArgs = null,
          activeProxy = retryProxy,
          isAudio = isAudio,
          headers = retryHeaders,
        )
      if (attempt2.succeeded) {
        return null
      }
      if (attempt2.cancelled) {
        return "yt-dlp fallback cancelled"
      }
      if (attempt2.errorText.contains("unsupported url", ignoreCase = true)) {
        return "UNSUPPORTED_URL:${attempt2.errorText.ifBlank { "Unsupported URL" }}"
      }

      // Never wipe shared YouTube ytdlp_cache on generic non-YouTube HLS 403 retries.
      if (isYouTubeTarget) {
        clearSlotCacheDir(ctx, 0)
      }
      val attempt3ProcId = allocateDownloadProcessId(taskKey)
      val attempt3Selector =
        if (isAudio) {
          AUDIO_ULTIMATE_FORMAT_SELECTOR
        } else if (isYouTubeTarget) {
          VIDEO_ULTIMATE_FORMAT_SELECTOR
        } else {
          GENERIC_VIDEO_FALLBACK_SELECTOR
        }
      val attempt3Cookies = if (isYouTubeTarget) null else tempGenericCookieJar
      Log.i(
        TAG,
        "Retrying yt-dlp track fallback (${if (isYouTubeTarget) "cookieless after slot cache reset" else "preserving headers/cookies"}) with selector='$attempt3Selector' " +
          "(task=$cleanTaskId, proc=$attempt3ProcId, origFormat=$cleanFormat, proxy=${retryProxy ?: "direct"}, cookies=${attempt3Cookies != null})",
      )
      val attempt3 =
        executeDownloadTrackAttempt(
          cleanTaskId = cleanTaskId,
          taskKey = taskKey,
          processId = attempt3ProcId,
          attemptIndex = 3,
          cleanUrl = effectiveUrl,
          formatSelector = attempt3Selector,
          outFile = outFile,
          cacheDir = resolveSlotCacheDir(ctx, 0),
          qjsFile = qjsFile,
          cookiesFile = attempt3Cookies,
          extractorArgs = null,
          activeProxy = retryProxy,
          isAudio = isAudio,
          headers = retryHeaders,
        )
      if (attempt3.succeeded) {
        return null
      }
      if (attempt3.cancelled) {
        return "yt-dlp fallback cancelled"
      }
      val finalErr = attempt3.errorText.ifBlank { attempt2.errorText }.ifBlank { attempt1.errorText }
      return when {
        finalErr.contains("unsupported url", ignoreCase = true) ->
          "UNSUPPORTED_URL:$finalErr"
        isHttp403Error(finalErr) ->
          "HTTP_403:$finalErr"
        finalErr.isNotBlank() -> finalErr
        else -> "yt-dlp failed to download stream"
      }
    } finally {
      if (tempGenericCookieJar != null) {
        runCatching { tempGenericCookieJar.delete() }
      }
    }
  }

  private fun findDownloadedTempFile(tmpBase: File): File? {
    val parent = tmpBase.parentFile ?: return null
    if (tmpBase.isFile && tmpBase.length() > 0L) {
      return tmpBase
    }
    val prefix = "${tmpBase.name}."
    return parent
      .listFiles()
      ?.asSequence()
      ?.filter { candidate ->
        candidate.isFile &&
          candidate.name.startsWith(prefix) &&
          !candidate.name.endsWith(".ytdl", ignoreCase = true) &&
          candidate.length() > 0L
      }
      ?.maxByOrNull { it.length() }
  }

  private fun listTempSiblingNames(tmpBase: File): String {
    val parent = tmpBase.parentFile ?: return ""
    val prefix = "${tmpBase.name}."
    return parent
      .listFiles()
      ?.asSequence()
      ?.filter { it.name == tmpBase.name || it.name.startsWith(prefix) }
      ?.joinToString(",") { "${it.name}:${it.length()}" }
      .orEmpty()
  }

  private fun cleanupTempFiles(tmpBase: File) {
    runCatching {
      val parent = tmpBase.parentFile ?: return@runCatching
      val prefix = "${tmpBase.name}."
      parent.listFiles()?.forEach { candidate ->
        if (candidate.name == tmpBase.name || candidate.name.startsWith(prefix)) {
          candidate.delete()
        }
      }
    }
  }

  private fun replaceFileAtomically(src: File, dst: File): Boolean {
    if (!src.isFile || src.length() <= 0L) return false
    dst.parentFile?.mkdirs()
    if (dst.exists()) {
      dst.delete()
    }
    if (src.renameTo(dst) && dst.isFile && dst.length() > 0L) {
      return true
    }
    return runCatching {
      src.inputStream().use { input ->
        dst.outputStream().use { output ->
          input.copyTo(output, bufferSize = 64 * 1024)
        }
      }
      src.delete()
      dst.isFile && dst.length() > 0L
    }.getOrDefault(false)
  }

  private fun executeDownloadTrackAttempt(
    cleanTaskId: String,
    taskKey: String,
    processId: String,
    attemptIndex: Int,
    cleanUrl: String,
    formatSelector: String,
    outFile: File,
    cacheDir: File,
    qjsFile: File?,
    cookiesFile: File?,
    extractorArgs: String?,
    activeProxy: String?,
    isAudio: Boolean,
    headers: Map<String, String>,
    allowRemoteComponentsRetry: Boolean = true,
  ): TrackAttemptResult {
    val useRemoteComponents = remoteComponentsSupported.get()
    val ctx = appContext
    val safeTmpDir = ctx?.let(::ensureSafeColdPythonEnv)
    val parentDir = outFile.parentFile ?: safeTmpDir ?: cacheDir
    val tmpBase = File(parentDir, "${outFile.name}.ytdlp_$attemptIndex")
    val outputTemplate = "${tmpBase.absolutePath}.%(ext)s"
    val result =
      try {
        runCatching {
          parentDir.mkdirs()
          cleanupTempFiles(tmpBase)

          val request =
            YoutubeDLRequest(cleanUrl).apply {
              addOption("-f", formatSelector)
              addOption("-o", outputTemplate)
              addOption("--force-overwrites")
              addOption("--no-continue")
              addOption("--no-part")
              addOption("--no-playlist")
              addOption("--ignore-config")
              addOption("--no-mtime")
              addOption("--no-warnings")
              addOption("--no-check-certificates")
              addOption("--no-write-subs")
              addOption("--no-write-auto-subs")
              addOption("--no-write-thumbnail")
              addOption("--no-write-comments")
              addOption("--socket-timeout", "15")
              addOption("--retries", "3")
              addOption("--fragment-retries", "5")
              addOption("--cache-dir", cacheDir.absolutePath)
              if (safeTmpDir != null && safeTmpDir.isDirectory) {
                addOption("--paths", "temp:${safeTmpDir.absolutePath}")
              }
              addOption("--newline")
              addOption("--concurrent-fragments", "4")
              headers["Referer"]?.takeIf { it.isNotBlank() }?.let { ref ->
                addOption("--referer", ref)
              }
              headers["User-Agent"]?.takeIf { it.isNotBlank() }?.let { ua ->
                addOption("--user-agent", ua)
              }
              headers.forEach { (name, value) ->
                if (
                  !name.equals("Referer", ignoreCase = true) &&
                    !name.equals("User-Agent", ignoreCase = true)
                ) {
                  addOption("--add-header", "$name:$value")
                }
              }
              if (qjsFile != null && qjsFile.isFile) {
                addOption("--js-runtimes", "quickjs:${qjsFile.absolutePath}")
              }
              if (useRemoteComponents) {
                addOption("--remote-components", "ejs:github")
              }
              if (!extractorArgs.isNullOrBlank()) {
                addOption("--extractor-args", extractorArgs)
              }
              if (!activeProxy.isNullOrBlank()) {
                addOption("--proxy", activeProxy)
              }
              if (cookiesFile != null && cookiesFile.isFile) {
                addOption("--cookies", cookiesFile.absolutePath)
              }
            }

          var lastEmitMs = 0L
          var lastDownloadedBytes = 0L
          var knownTotalBytes = 0L

          val runtimePaths = ctx?.let(::resolvePythonRuntimePaths)
          var exitCode = -1
          var rawStderr = ""
          if (runtimePaths != null) {
            val appCacheDir = ctx.cacheDir.apply { if (!exists()) mkdirs() }
            val pycacheDir = File(appCacheDir, "pycache").apply { if (!exists()) mkdirs() }
            val cmd = mutableListOf(
              runtimePaths.pythonBin.absolutePath,
              "-u",
              runtimePaths.ytdlpZip.absolutePath,
              "-f", formatSelector,
              "-o", outputTemplate,
              "--force-overwrites",
              "--no-continue",
              "--no-part",
              "--no-playlist",
              "--ignore-config",
              "--no-mtime",
              "--no-warnings",
              "--no-check-certificates",
              "--no-write-subs",
              "--no-write-auto-subs",
              "--no-write-thumbnail",
              "--no-write-comments",
              "--socket-timeout", "15",
              "--retries", "3",
              "--fragment-retries", "5",
              "--cache-dir", cacheDir.absolutePath,
              "--newline",
              "--concurrent-fragments", "4",
            )
            if (safeTmpDir != null && safeTmpDir.isDirectory) {
              cmd.add("--paths")
              cmd.add("temp:${safeTmpDir.absolutePath}")
            }
            headers["Referer"]?.takeIf { it.isNotBlank() }?.let { ref ->
              cmd.add("--referer")
              cmd.add(ref)
            }
            headers["User-Agent"]?.takeIf { it.isNotBlank() }?.let { ua ->
              cmd.add("--user-agent")
              cmd.add(ua)
            }
            headers.forEach { (name, value) ->
              if (
                !name.equals("Referer", ignoreCase = true) &&
                  !name.equals("User-Agent", ignoreCase = true)
              ) {
                cmd.add("--add-header")
                cmd.add("$name:$value")
              }
            }
            if (qjsFile != null && qjsFile.isFile) {
              cmd.add("--js-runtimes")
              cmd.add("quickjs:${qjsFile.absolutePath}")
            }
            if (useRemoteComponents) {
              cmd.add("--remote-components")
              cmd.add("ejs:github")
            }
            if (!extractorArgs.isNullOrBlank()) {
              cmd.add("--extractor-args")
              cmd.add(extractorArgs)
            }
            if (!activeProxy.isNullOrBlank()) {
              cmd.add("--proxy")
              cmd.add(activeProxy)
            }
            if (cookiesFile != null && cookiesFile.isFile) {
              cmd.add("--cookies")
              cmd.add(cookiesFile.absolutePath)
            }
            cmd.add("--")
            cmd.add(cleanUrl)

            val pb = ProcessBuilder(cmd).apply {
              directory(cacheDir.apply { if (!exists()) mkdirs() })
              redirectErrorStream(false)
              environment().apply {
                put("PYTHONHOME", runtimePaths.pythonHome)
                put("HOME", cacheDir.absolutePath)
                put("PWD", cacheDir.absolutePath)
                put("XDG_CACHE_HOME", cacheDir.absolutePath)
                put("XDG_CONFIG_HOME", cacheDir.absolutePath)
                put("LD_LIBRARY_PATH", runtimePaths.ldLibraryPath)
                put("SSL_CERT_FILE", runtimePaths.sslCertFile)
                put("TMPDIR", cacheDir.absolutePath)
                put("TMP", cacheDir.absolutePath)
                put("TEMP", cacheDir.absolutePath)
                put("PATH", buildMinimalSafePath(ctx.applicationInfo.nativeLibraryDir))
                put("PYTHONDONTWRITEBYTECODE", "1")
                put("PYTHONPYCACHEPREFIX", pycacheDir.absolutePath)
                put("COLUMNS", "120")
                put("LINES", "40")
                put("TERM", "dumb")
                put("NO_COLOR", "1")
              }
            }
            val proc = pb.start()
            activeNativeDownloadProcs[processId] = proc
            if (cancelledProcessIds.contains(processId)) {
              runCatching { proc.destroyForcibly() }
            }
            val stderrBuf = StringBuilder()
            val stderrThread = Thread {
              runCatching {
                BufferedReader(InputStreamReader(proc.errorStream, Charsets.UTF_8)).use { errReader ->
                  while (true) {
                    val line = errReader.readLine() ?: break
                    synchronized(stderrBuf) {
                      if (stderrBuf.length < 16_384) {
                        stderrBuf.append(line).append('\n')
                      }
                    }
                  }
                }
              }
            }.apply {
              isDaemon = true
              name = "ytdlp-err-$processId"
              start()
            }
            val pctRegex = Regex("\\[download\\]\\s+([0-9]+(?:\\.[0-9]+)?)%")
            try {
              BufferedReader(InputStreamReader(proc.inputStream, Charsets.UTF_8)).use { outReader ->
                while (true) {
                  val line = outReader.readLine() ?: break
                  val parsedLineTotal = parseTotalBytesFromProgressLine(line)
                  if (parsedLineTotal > knownTotalBytes) {
                    knownTotalBytes = parsedLineTotal
                  }
                  val progress =
                    pctRegex.find(line)?.groupValues?.getOrNull(1)?.toFloatOrNull() ?: -1f
                  val now = SystemClock.elapsedRealtime()
                  if (now - lastEmitMs >= PROGRESS_EMIT_INTERVAL_MS) {
                    lastEmitMs = now
                    val diskBytes = findDownloadedTempFile(tmpBase)?.length() ?: 0L
                    val pctBytes =
                      if (progress > 0f && progress <= 100f && knownTotalBytes > 0L) {
                        ((knownTotalBytes.toDouble() * (progress.toDouble() / 100.0)).toLong())
                          .coerceIn(0L, knownTotalBytes)
                      } else {
                        0L
                      }
                    val currentBytes = maxOf(lastDownloadedBytes, diskBytes, pctBytes)
                    lastDownloadedBytes = currentBytes
                    val totalEstimate =
                      when {
                        knownTotalBytes > 0L -> maxOf(knownTotalBytes, currentBytes)
                        progress > 0.5f && progress <= 100f && currentBytes > 0L ->
                          ((currentBytes.toDouble() / (progress.toDouble() / 100.0)).toLong())
                            .coerceAtLeast(currentBytes)
                        else -> 0L
                      }
                    NativeRustBridge.safeUpdateExternalTaskProgress(
                      taskId = cleanTaskId,
                      downloadedBytes = currentBytes,
                      totalBytes = totalEstimate,
                    )
                  }
                }
              }
              exitCode = proc.waitFor()
              runCatching { stderrThread.join(1_500L) }
              rawStderr = synchronized(stderrBuf) { stderrBuf.toString() }
            } finally {
              activeNativeDownloadProcs.remove(processId, proc)
            }
          } else {
            val response =
              YoutubeDL.getInstance().execute(request, processId) { progress, _, line ->
                val parsedLineTotal = parseTotalBytesFromProgressLine(line)
                if (parsedLineTotal > knownTotalBytes) {
                  knownTotalBytes = parsedLineTotal
                }

                val now = SystemClock.elapsedRealtime()
                if (now - lastEmitMs >= PROGRESS_EMIT_INTERVAL_MS) {
                  lastEmitMs = now
                  val diskBytes = findDownloadedTempFile(tmpBase)?.length() ?: 0L
                  val pctBytes =
                    if (progress > 0f && progress <= 100f && knownTotalBytes > 0L) {
                      ((knownTotalBytes.toDouble() * (progress.toDouble() / 100.0)).toLong())
                        .coerceIn(0L, knownTotalBytes)
                    } else {
                      0L
                    }
                  val currentBytes = maxOf(lastDownloadedBytes, diskBytes, pctBytes)
                  lastDownloadedBytes = currentBytes

                  val totalEstimate =
                    when {
                      knownTotalBytes > 0L -> maxOf(knownTotalBytes, currentBytes)
                      progress > 0.5f && progress <= 100f && currentBytes > 0L ->
                        ((currentBytes.toDouble() / (progress.toDouble() / 100.0)).toLong())
                          .coerceAtLeast(currentBytes)
                      else -> 0L
                    }
                  NativeRustBridge.safeUpdateExternalTaskProgress(
                    taskId = cleanTaskId,
                    downloadedBytes = currentBytes,
                    totalBytes = totalEstimate,
                  )
                }
              }
            exitCode = response.exitCode
            rawStderr = response.err.orEmpty()
          }

          if (exitCode == 0) {
            val producedFile = findDownloadedTempFile(tmpBase)
            val replaced = producedFile != null && replaceFileAtomically(producedFile, outFile)
            if (replaced && outFile.isFile && outFile.length() > 0L) {
              val finalSize = outFile.length()
              NativeRustBridge.safeUpdateExternalTaskProgress(
                taskId = cleanTaskId,
                downloadedBytes = finalSize,
                totalBytes = finalSize,
              )
              Log.i(
                TAG,
                "yt-dlp track fallback succeeded (task=$cleanTaskId, attempt=$attemptIndex, format=$formatSelector, audio=$isAudio, bytes=$finalSize, src=${producedFile.name})",
              )
              TrackAttemptResult(succeeded = true)
            } else {
              val siblings = listTempSiblingNames(tmpBase).ifEmpty { "none" }
              val errDetail =
                extractYtDlpErrorSummary(rawStderr).ifEmpty {
                  if (producedFile == null) {
                    "exitCode=0 but no non-empty output file matched ${tmpBase.name}* (siblings=$siblings)"
                  } else {
                    "exitCode=0 but failed to replace ${outFile.absolutePath} from ${producedFile.name}"
                  }
                }
              Log.w(
                TAG,
                "yt-dlp track fallback output missing after code=0 (task=$cleanTaskId, attempt=$attemptIndex, format=$formatSelector, proxy=${activeProxy ?: "direct"}): $errDetail",
              )
              TrackAttemptResult(succeeded = false, errorText = errDetail)
            }
          } else {
            val rawErr = rawStderr
            val lowerErr = rawErr.lowercase(Locale.US)
            val wasCancelled =
              cancelledProcessIds.remove(processId) ||
                lowerErr.contains("canceled") ||
                lowerErr.contains("cancelled") ||
                lowerErr.contains("interrupted")
            if (wasCancelled) {
              Log.i(
                TAG,
                "yt-dlp track fallback cancelled (task=$cleanTaskId, attempt=$attemptIndex, format=$formatSelector)",
              )
              TrackAttemptResult(succeeded = false, cancelled = true)
            } else {
              val errDetail = extractYtDlpErrorSummary(rawErr)
              Log.w(
                TAG,
                "yt-dlp track fallback exited code=$exitCode (task=$cleanTaskId, attempt=$attemptIndex, format=$formatSelector, proxy=${activeProxy ?: "direct"}): $errDetail",
              )
              TrackAttemptResult(succeeded = false, errorText = errDetail)
            }
          }
        }.getOrElse { err ->
          if (isCancellationThrowable(processId, err)) {
            cancelledProcessIds.remove(processId)
            Log.i(
              TAG,
              "yt-dlp track fallback cancelled (task=$cleanTaskId, attempt=$attemptIndex, format=$formatSelector)",
            )
            TrackAttemptResult(succeeded = false, cancelled = true)
          } else {
            val errMsg = extractYtDlpErrorSummary(err.message)
            Log.w(
              TAG,
              "yt-dlp track fallback failed (task=$cleanTaskId, attempt=$attemptIndex, format=$formatSelector, proxy=${activeProxy ?: "direct"}): $errMsg",
            )
            TrackAttemptResult(succeeded = false, errorText = errMsg)
          }
        }
      } finally {
        cleanupTempFiles(tmpBase)
        activeDownloadProcs.remove(taskKey, processId)
        cancelledProcessIds.remove(processId)
      }

    if (
      useRemoteComponents &&
      allowRemoteComponentsRetry &&
      !result.succeeded &&
      !result.cancelled &&
      isRemoteComponentsUnsupportedError(result.errorText)
    ) {
      remoteComponentsSupported.set(false)
      val retryProcId = allocateDownloadProcessId(taskKey)
      Log.w(
        TAG,
        "Disabling --remote-components (unsupported by current yt-dlp binary) and retrying track fallback (task=$cleanTaskId, attempt=$attemptIndex, proc=$retryProcId)",
      )
      return executeDownloadTrackAttempt(
        cleanTaskId = cleanTaskId,
        taskKey = taskKey,
        processId = retryProcId,
        attemptIndex = attemptIndex,
        cleanUrl = cleanUrl,
        formatSelector = formatSelector,
        outFile = outFile,
        cacheDir = cacheDir,
        qjsFile = qjsFile,
        cookiesFile = cookiesFile,
        extractorArgs = extractorArgs,
        activeProxy = activeProxy,
        isAudio = isAudio,
        headers = headers,
        allowRemoteComponentsRetry = false,
      )
    }
    return result
  }

  private fun isAuthOrBotError(errorText: String): Boolean {
    val lower = errorText.lowercase(Locale.US)
    return lower.contains("sign in to confirm") ||
      lower.contains("confirm you") ||
      lower.contains("cookies") ||
      lower.contains("age-restricted") ||
      lower.contains("confirm your age") ||
      lower.contains("login_required") ||
      lower.contains("not a bot")
  }

  private fun isCacheInvalidationError(errorText: String): Boolean {
    val lower = errorText.lowercase(Locale.US)
    return lower.contains("no player url available") ||
      lower.contains("signature extraction failed") ||
      lower.contains("nsig extraction failed") ||
      lower.contains("page needs to be reloaded")
  }

  private fun isDirectPlaylistUrl(rawUrl: String): Boolean {
    val lower = rawUrl.lowercase(Locale.US)
    val path = lower.substringBefore('#').substringBefore('?')
    return path.endsWith(".m3u8") ||
      path.endsWith(".mpd") ||
      lower.contains(".m3u8?") ||
      lower.contains(".mpd?")
  }

  private fun isHttp403Error(errorText: String): Boolean {
    val lower = errorText.lowercase(Locale.US)
    return lower.contains("403") || lower.contains("forbidden")
  }

  private fun buildRetryVideoSelector(origFormat: String): String {
    val normalized = origFormat.trim().lowercase(Locale.US)
    return when {
      normalized in VIDEO_4K_ITAGS ->
        "bestvideo[height<=2160][ext=mp4]/bestvideo[height<=2160]/bestvideo/best"
      normalized in VIDEO_2K_ITAGS ->
        "bestvideo[height<=1440][ext=mp4]/bestvideo[height<=1440]/bestvideo/best"
      else ->
        "bestvideo[height<=1080][ext=mp4]/bestvideo[height<=1080]/bestvideo/best"
    }
  }

  private fun resolveProxyForUrl(cleanUrl: String, forceDirect: Boolean): String? {
    val configuredProxy = orbotProxyUrl.get()
    val isOnion = isOnionUrl(cleanUrl)
    if (configuredProxy.isNullOrBlank()) {
      if (isOnion) {
        throw IllegalStateException(
          "Tor/Orbot switch is OFF — turn ON the top Tor/Orbot switch to access .onion links",
        )
      }
      return null
    }
    if (forceDirect) {
      throw IllegalStateException(
        "Tor/Orbot switch is ON — refusing direct clearnet bypass",
      )
    }
    return if (NativeRustBridge.safeIsOrbotReachable()) {
      configuredProxy
    } else {
      throw IllegalStateException(
        "Tor/Orbot switch is ON, but Orbot is not running/reachable — start Orbot or turn OFF the Tor switch",
      )
    }
  }

  private fun isOnionUrl(raw: String): Boolean {
    val host =
      runCatching { Uri.parse(raw.trim()).host?.trimEnd('.')?.lowercase(Locale.US) }
        .getOrNull()
        .orEmpty()
    return host == "onion" || host.endsWith(".onion")
  }

  private fun extractYtDlpErrorSummary(rawErr: String?): String {
    if (rawErr.isNullOrBlank()) return ""
    val lines =
      rawErr
        .lineSequence()
        .map { it.trim() }
        .filter { it.isNotEmpty() }
        .toList()
    if (lines.isEmpty()) return ""
    val errorLines =
      lines
        .filter { it.contains("ERROR:", ignoreCase = true) }
        .map { it.substringBefore("; please report this issue").trim() }
        .filter { it.isNotEmpty() }
        .take(3)
    val chosen =
      if (errorLines.isNotEmpty()) {
        errorLines
      } else {
        val nonDeprecated =
          lines.filterNot { it.contains("Deprecated Feature", ignoreCase = true) }
        val pool = if (nonDeprecated.isNotEmpty()) nonDeprecated else lines
        pool.takeLast(3).map { it.substringBefore("; please report this issue").trim() }
      }
    return chosen.joinToString(" | ").take(MAX_ERROR_SUMMARY_CHARS)
  }

  private fun parseTotalBytesFromProgressLine(line: String?): Long {
    if (line.isNullOrBlank()) return 0L
    val match = totalSizeRegex.find(line) ?: return 0L
    val value = match.groupValues.getOrNull(1)?.toDoubleOrNull() ?: return 0L
    val unit = match.groupValues.getOrNull(2)?.lowercase(Locale.US) ?: return 0L
    val multiplier =
      when (unit) {
        "b" -> 1.0
        "kb" -> 1_000.0
        "kib" -> 1_024.0
        "mb" -> 1_000_000.0
        "mib" -> 1_048_576.0
        "gb" -> 1_000_000_000.0
        "gib" -> 1_073_741_824.0
        "tb" -> 1_000_000_000_000.0
        "tib" -> 1_099_511_627_776.0
        else -> return 0L
      }
    return (value * multiplier).toLong().coerceAtLeast(0L)
  }

  private fun isYouTubeUrl(raw: String): Boolean {
    if (BrowserTabManager.extractYouTubeVideoId(raw) != null) return true
    val host =
      runCatching { Uri.parse(raw.trim()).host?.trimEnd('.')?.lowercase(Locale.US) }
        .getOrNull()
        .orEmpty()
    return host == "youtube.com" ||
      host.endsWith(".youtube.com") ||
      host == "youtu.be" ||
      host.endsWith(".youtu.be") ||
      host == "youtube-nocookie.com" ||
      host.endsWith(".youtube-nocookie.com")
  }

  private fun sanitizeForwardHeaders(rawHeaders: Map<String, String>): Map<String, String> {
    if (rawHeaders.isEmpty()) return emptyMap()
    val out = LinkedHashMap<String, String>(4)
    rawHeaders.forEach { (rawKey, rawVal) ->
      val keyLower = rawKey.trim().lowercase(Locale.US)
      if (keyLower !in ALLOWED_FORWARD_HEADERS) return@forEach
      val cleanVal = rawVal.trim()
      if (
        cleanVal.isEmpty() ||
          cleanVal.length > 2048 ||
          cleanVal.any { it == '\r' || it == '\n' || it.isISOControl() }
      ) {
        return@forEach
      }
      val canonicalName =
        when (keyLower) {
          "referer" -> "Referer"
          "user-agent" -> "User-Agent"
          "origin" -> "Origin"
          "cookie" -> "Cookie"
          "accept" -> "Accept"
          "accept-language" -> "Accept-Language"
          else -> return@forEach
        }
      out[canonicalName] = cleanVal
    }
    return out
  }

  private fun extractOriginFromUrl(rawUrl: String): String? =
    runCatching {
      val uri = Uri.parse(rawUrl.trim())
      val scheme = uri.scheme?.lowercase(Locale.US) ?: return@runCatching null
      if (scheme != "https" && scheme != "http") return@runCatching null
      val host = uri.host?.trim()?.takeIf { it.isNotEmpty() } ?: return@runCatching null
      val port = uri.port
      val defaultPort = if (scheme == "https") 443 else 80
      if (port > 0 && port != defaultPort) "$scheme://$host:$port" else "$scheme://$host"
    }.getOrNull()

  /**
   * Returns a strict minimal `PATH` containing ONLY the app-private native library directory and
   * `/system/bin`, preventing embedded CPython/QuickJS from probing `/data/local/tmp`,
   * `/data/nativetest*`, or other paths that trigger SELinux `shell_test_data_file` AVC denials.
   */
  private fun buildMinimalSafePath(nativeLibDir: String?): String {
    val cleanLib = nativeLibDir?.trim().orEmpty()
    return if (cleanLib.isNotEmpty()) "$cleanLib:/system/bin" else "/system/bin"
  }

  /**
   * Ensures cold `youtubedl-android` CPython subprocesses inherit app-private writable
   * `HOME`/`TMPDIR`/`TMP`/`TEMP`/`XDG_CACHE_HOME`/`XDG_CONFIG_HOME`/`PWD` paths and a strict
   * minimal `PATH`, avoiding SELinux `shell_test_data_file` denials on `libpython.so`/`libqjs.so`.
   */
  private fun ensureSafeColdPythonEnv(ctx: Context): File {
    val appCache = ctx.cacheDir.apply { if (!exists()) mkdirs() }
    val safeTmp = File(appCache, "ytdlp_tmp").apply {
      if (!exists()) mkdirs()
      runCatching {
        setReadable(true, true)
        setWritable(true, true)
        setExecutable(true, true)
      }
    }
    val pycacheDir = File(appCache, "pycache").apply { if (!exists()) mkdirs() }
    val cachePath = appCache.absolutePath
    val targets =
      mapOf(
        "HOME" to cachePath,
        "PWD" to cachePath,
        "XDG_CACHE_HOME" to cachePath,
        "XDG_CONFIG_HOME" to cachePath,
        "TMPDIR" to cachePath,
        "TMP" to cachePath,
        "TEMP" to cachePath,
        "PYTHONDONTWRITEBYTECODE" to "1",
        "PYTHONPYCACHEPREFIX" to pycacheDir.absolutePath,
        "COLUMNS" to "120",
        "LINES" to "40",
        "TERM" to "dumb",
        "NO_COLOR" to "1",
      )
    targets.forEach { (key, desiredPath) ->
      runCatching {
        Os.setenv(key, desiredPath, true)
      }
    }
    runCatching {
      val minimalPath = buildMinimalSafePath(ctx.applicationInfo.nativeLibraryDir)
      if (Os.getenv("PATH") != minimalPath) {
        Os.setenv("PATH", minimalPath, true)
      }
    }
    return safeTmp
  }

  private fun isSafeHttpUrl(raw: String): Boolean {
    val trimmed = raw.trim()
    if (trimmed.isEmpty() || trimmed.startsWith("-")) return false
    if (trimmed.any { it.isISOControl() || it.isWhitespace() }) return false
    val lower = trimmed.lowercase(Locale.US)
    return lower.startsWith("https://") || lower.startsWith("http://")
  }
}
