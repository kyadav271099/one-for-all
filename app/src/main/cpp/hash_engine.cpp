#include "hash_engine.hpp"

#include <algorithm>
#include <atomic>
#include <cerrno>
#include <cstring>
#include <fcntl.h>
#include <memory>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#if defined(__aarch64__)
#include <arm_acle.h>
#include <arm_neon.h>
#include <sys/auxv.h>
#ifndef HWCAP_CRC32
#define HWCAP_CRC32 (1UL << 7)
#endif
#ifndef HWCAP_SHA2
#define HWCAP_SHA2 (1UL << 6)
#endif
#endif

namespace oneforall {

namespace {

constexpr size_t kStreamBufferBytes = 128 * 1024;           // 128 KB pread64 fallback buffer
constexpr size_t kMmapWindowBytes = 64ULL * 1024ULL * 1024ULL;  // 64 MB bounded sliding mmap window
constexpr uint32_t kCrc32cPoly = 0x82F63B78u;               // Castagnoli reflected polynomial

#if defined(__aarch64__)
inline bool CpuHasArmv8Crc32() noexcept {
#if defined(__ARM_FEATURE_CRC32)
  return true;
#else
  static const bool supported = (::getauxval(AT_HWCAP) & HWCAP_CRC32) != 0;
  return supported;
#endif
}

inline bool CpuHasArmv8Sha256() noexcept {
#if defined(__ARM_FEATURE_CRYPTO)
  return true;
#else
  static const bool supported = (::getauxval(AT_HWCAP) & HWCAP_SHA2) != 0;
  return supported;
#endif
}

#if !defined(__ARM_FEATURE_CRC32)
__attribute__((target("crc")))
uint32_t Crc32BufferArmv8Hw(const uint8_t* data, size_t length, uint32_t crc) noexcept {
  size_t i = 0;
  while (i + 8 <= length) {
    uint64_t chunk = 0;
    std::memcpy(&chunk, data + i, sizeof(chunk));
    crc = __crc32d(crc, chunk);
    i += 8;
  }
  while (i < length) {
    crc = __crc32b(crc, data[i]);
    ++i;
  }
  return crc;
}

__attribute__((target("crc")))
uint32_t Crc32cBufferArmv8Hw(const uint8_t* data, size_t length, uint32_t crc) noexcept {
  size_t i = 0;
  while (i + 8 <= length) {
    uint64_t chunk = 0;
    std::memcpy(&chunk, data + i, sizeof(chunk));
    crc = __crc32cd(crc, chunk);
    i += 8;
  }
  while (i < length) {
    crc = __crc32cb(crc, data[i]);
    ++i;
  }
  return crc;
}
#endif
#endif

std::string BytesToLowerHex(const uint8_t* bytes, size_t len) {
  static constexpr char kHex[] = "0123456789abcdef";
  std::string out;
  out.resize(len * 2);
  for (size_t i = 0; i < len; ++i) {
    out[i * 2] = kHex[(bytes[i] >> 4) & 0x0Fu];
    out[i * 2 + 1] = kHex[bytes[i] & 0x0Fu];
  }
  return out;
}

inline uint32_t Rotl32(uint32_t v, uint32_t shift) noexcept {
  return (v << shift) | (v >> (32u - shift));
}

inline uint32_t Rotr32(uint32_t v, uint32_t shift) noexcept {
  return (v >> shift) | (v << (32u - shift));
}

inline uint32_t ReadBe32(const uint8_t* p) noexcept {
  return (static_cast<uint32_t>(p[0]) << 24) | (static_cast<uint32_t>(p[1]) << 16) |
         (static_cast<uint32_t>(p[2]) << 8) | static_cast<uint32_t>(p[3]);
}

inline uint32_t ReadLe32(const uint8_t* p) noexcept {
  return static_cast<uint32_t>(p[0]) | (static_cast<uint32_t>(p[1]) << 8) |
         (static_cast<uint32_t>(p[2]) << 16) | (static_cast<uint32_t>(p[3]) << 24);
}

inline void WriteBe32(uint8_t* p, uint32_t v) noexcept {
  p[0] = static_cast<uint8_t>((v >> 24) & 0xFFu);
  p[1] = static_cast<uint8_t>((v >> 16) & 0xFFu);
  p[2] = static_cast<uint8_t>((v >> 8) & 0xFFu);
  p[3] = static_cast<uint8_t>(v & 0xFFu);
}

inline void WriteLe32(uint8_t* p, uint32_t v) noexcept {
  p[0] = static_cast<uint8_t>(v & 0xFFu);
  p[1] = static_cast<uint8_t>((v >> 8) & 0xFFu);
  p[2] = static_cast<uint8_t>((v >> 16) & 0xFFu);
  p[3] = static_cast<uint8_t>((v >> 24) & 0xFFu);
}

inline uint64_t Rotr64(uint64_t v, uint32_t shift) noexcept {
  return (v >> shift) | (v << (64u - shift));
}

inline uint64_t ReadBe64(const uint8_t* p) noexcept {
  return (static_cast<uint64_t>(ReadBe32(p)) << 32) | static_cast<uint64_t>(ReadBe32(p + 4));
}

inline void WriteBe64(uint8_t* p, uint64_t v) noexcept {
  WriteBe32(p, static_cast<uint32_t>(v >> 32));
  WriteBe32(p + 4, static_cast<uint32_t>(v & 0xFFFFFFFFu));
}

inline void WriteLe64(uint8_t* p, uint64_t v) noexcept {
  WriteLe32(p, static_cast<uint32_t>(v & 0xFFFFFFFFu));
  WriteLe32(p + 4, static_cast<uint32_t>(v >> 32));
}

// ============================================================================
// Streaming CRC32 (IEEE 802.3) with ARMv8 hardware acceleration when available
// ============================================================================
constexpr std::array<uint32_t, 256> BuildCrc32Table() noexcept {
  std::array<uint32_t, 256> table{};
  for (uint32_t i = 0; i < 256; ++i) {
    uint32_t c = i;
    for (int bit = 0; bit < 8; ++bit) {
      c = (c & 1u) ? (0xEDB88320u ^ (c >> 1)) : (c >> 1);
    }
    table[i] = c;
  }
  return table;
}

constexpr auto kCrc32Table = BuildCrc32Table();

class Crc32Hasher {
 public:
  void Update(const uint8_t* data, size_t len) noexcept {
    uint32_t crc = state_;
    size_t i = 0;
#if defined(__aarch64__) && defined(__ARM_FEATURE_CRC32)
    while (i + 8 <= len) {
      uint64_t chunk = 0;
      std::memcpy(&chunk, data + i, sizeof(chunk));
      crc = __crc32d(crc, chunk);
      i += 8;
    }
    while (i < len) {
      crc = __crc32b(crc, data[i]);
      ++i;
    }
#elif defined(__aarch64__)
    if (CpuHasArmv8Crc32()) {
      crc = Crc32BufferArmv8Hw(data, len, crc);
    } else {
      for (; i < len; ++i) {
        crc = kCrc32Table[(crc ^ data[i]) & 0xFFu] ^ (crc >> 8);
      }
    }
#else
    for (; i < len; ++i) {
      crc = kCrc32Table[(crc ^ data[i]) & 0xFFu] ^ (crc >> 8);
    }
#endif
    state_ = crc;
  }

  std::string FinalizeHex() const {
    const uint32_t digest = ~state_;
    std::array<uint8_t, 4> bytes{};
    WriteBe32(bytes.data(), digest);
    return BytesToLowerHex(bytes.data(), bytes.size());
  }

 private:
  uint32_t state_ = 0xFFFFFFFFu;
};

// ============================================================================
// Hardware-Accelerated & Slicing-by-8 Castagnoli CRC32C + Algebraic Combine
// ============================================================================
struct Crc32cSlicingTables {
  std::array<std::array<uint32_t, 256>, 8> t{};
};

constexpr Crc32cSlicingTables BuildCrc32cSlicingTables() noexcept {
  Crc32cSlicingTables tables{};
  for (uint32_t i = 0; i < 256; ++i) {
    uint32_t c = i;
    for (int bit = 0; bit < 8; ++bit) {
      c = (c & 1u) ? (kCrc32cPoly ^ (c >> 1)) : (c >> 1);
    }
    tables.t[0][i] = c;
  }
  for (size_t slice = 1; slice < 8; ++slice) {
    for (uint32_t i = 0; i < 256; ++i) {
      const uint32_t prev = tables.t[slice - 1][i];
      tables.t[slice][i] = (prev >> 8) ^ tables.t[0][prev & 0xFFu];
    }
  }
  return tables;
}

constexpr Crc32cSlicingTables kCrc32cTables = BuildCrc32cSlicingTables();

inline uint32_t Gf2MatrixTimes(const uint32_t mat[32], uint32_t vec) noexcept {
  uint32_t sum = 0;
  size_t idx = 0;
  while (vec != 0) {
    if (vec & 1u) {
      sum ^= mat[idx];
    }
    vec >>= 1;
    ++idx;
  }
  return sum;
}

inline void Gf2MatrixSquare(uint32_t square[32], const uint32_t mat[32]) noexcept {
  for (size_t n = 0; n < 32; ++n) {
    square[n] = Gf2MatrixTimes(mat, mat[n]);
  }
}

class Crc32cHasher {
 public:
  void Update(const uint8_t* data, size_t len) noexcept {
    crc_ = HashEngine::Crc32cBuffer(data, len, crc_);
  }

  std::string FinalizeHex() const {
    std::array<uint8_t, 4> bytes{};
    WriteBe32(bytes.data(), crc_);
    return BytesToLowerHex(bytes.data(), bytes.size());
  }

 private:
  uint32_t crc_ = 0;
};

// ============================================================================
// Streaming BLAKE3 (Official Specification — 1024-byte Chunks, 32-byte Digest)
// ============================================================================
class Blake3Hasher {
 public:
  static constexpr size_t kOutLen = 32;
  static constexpr size_t kBlockLen = 64;
  static constexpr size_t kChunkLen = 1024;

  static constexpr uint32_t kFlagChunkStart = 1u << 0;
  static constexpr uint32_t kFlagChunkEnd = 1u << 1;
  static constexpr uint32_t kFlagParent = 1u << 2;
  static constexpr uint32_t kFlagRoot = 1u << 3;

  static constexpr std::array<uint32_t, 8> kIv = {
      0x6A09E667u, 0xBB67AE85u, 0x3C6EF372u, 0xA54FF53Au,
      0x510E527Fu, 0x9B05688Cu, 0x1F83D9ABu, 0x5BE0CD19u,
  };

  Blake3Hasher() noexcept {
    chunk_.cv = kIv;
    chunk_.chunk_counter = 0;
    chunk_.block_len = 0;
    chunk_.blocks_compressed = 0;
    chunk_.flags = 0;
  }

  void Update(const uint8_t* input, size_t input_len) noexcept {
    while (input_len > 0) {
      if (ChunkBytesConsumed() == kChunkLen) {
        const Output out = ChunkOutput();
        const auto chunk_cv = OutputChainingValue(out);
        const uint64_t total_chunks = chunk_.chunk_counter + 1;
        AddChunkChainingValue(chunk_cv, total_chunks);
        chunk_ = ChunkState{};
        chunk_.cv = kIv;
        chunk_.chunk_counter = total_chunks;
      }

      const size_t want = kChunkLen - ChunkBytesConsumed();
      const size_t take = std::min(want, input_len);
      UpdateChunk(input, take);
      input += take;
      input_len -= take;
    }
  }

  std::string FinalizeHex() const {
    Output output = ChunkOutput();
    size_t parent_nodes_remaining = cv_stack_len_;
    while (parent_nodes_remaining > 0) {
      --parent_nodes_remaining;
      output = ParentOutput(cv_stack_[parent_nodes_remaining], OutputChainingValue(output));
    }

    const auto root_words = Compress(output.input_cv, output.block_words, 0,
                                     output.block_len, output.flags | kFlagRoot);
    std::array<uint8_t, kOutLen> digest{};
    for (size_t i = 0; i < 8; ++i) {
      WriteLe32(digest.data() + i * 4, root_words[i]);
    }
    return BytesToLowerHex(digest.data(), digest.size());
  }

 private:
  struct ChunkState {
    std::array<uint32_t, 8> cv{};
    uint64_t chunk_counter = 0;
    std::array<uint8_t, kBlockLen> block{};
    uint8_t block_len = 0;
    uint8_t blocks_compressed = 0;
    uint32_t flags = 0;
  };

  struct Output {
    std::array<uint32_t, 8> input_cv{};
    std::array<uint32_t, 16> block_words{};
    uint64_t counter = 0;
    uint32_t block_len = 0;
    uint32_t flags = 0;
  };

  static inline void G(std::array<uint32_t, 16>& s, size_t a, size_t b, size_t c, size_t d,
                       uint32_t mx, uint32_t my) noexcept {
    s[a] = s[a] + s[b] + mx;
    s[d] = Rotr32(s[d] ^ s[a], 16);
    s[c] = s[c] + s[d];
    s[b] = Rotr32(s[b] ^ s[c], 12);
    s[a] = s[a] + s[b] + my;
    s[d] = Rotr32(s[d] ^ s[a], 8);
    s[c] = s[c] + s[d];
    s[b] = Rotr32(s[b] ^ s[c], 7);
  }

  static inline void Round(std::array<uint32_t, 16>& state,
                           const std::array<uint32_t, 16>& m) noexcept {
    G(state, 0, 4, 8, 12, m[0], m[1]);
    G(state, 1, 5, 9, 13, m[2], m[3]);
    G(state, 2, 6, 10, 14, m[4], m[5]);
    G(state, 3, 7, 11, 15, m[6], m[7]);

    G(state, 0, 5, 10, 15, m[8], m[9]);
    G(state, 1, 6, 11, 12, m[10], m[11]);
    G(state, 2, 7, 8, 13, m[12], m[13]);
    G(state, 3, 4, 9, 14, m[14], m[15]);
  }

  static inline void Permute(std::array<uint32_t, 16>& m) noexcept {
    static constexpr std::array<uint8_t, 16> kPerm = {
        2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8,
    };
    std::array<uint32_t, 16> permuted{};
    for (size_t i = 0; i < 16; ++i) {
      permuted[i] = m[kPerm[i]];
    }
    m = permuted;
  }

  static std::array<uint32_t, 16> Compress(const std::array<uint32_t, 8>& cv,
                                           const std::array<uint32_t, 16>& block_words,
                                           uint64_t counter, uint32_t block_len,
                                           uint32_t flags) noexcept {
    std::array<uint32_t, 16> state = {
        cv[0],
        cv[1],
        cv[2],
        cv[3],
        cv[4],
        cv[5],
        cv[6],
        cv[7],
        kIv[0],
        kIv[1],
        kIv[2],
        kIv[3],
        static_cast<uint32_t>(counter & 0xFFFFFFFFu),
        static_cast<uint32_t>(counter >> 32),
        block_len,
        flags,
    };
    std::array<uint32_t, 16> m = block_words;

    Round(state, m);
    Permute(m);
    Round(state, m);
    Permute(m);
    Round(state, m);
    Permute(m);
    Round(state, m);
    Permute(m);
    Round(state, m);
    Permute(m);
    Round(state, m);
    Permute(m);
    Round(state, m);

    for (size_t i = 0; i < 8; ++i) {
      state[i] ^= state[i + 8];
      state[i + 8] ^= cv[i];
    }
    return state;
  }

  static std::array<uint32_t, 8> First8Words(const std::array<uint32_t, 16>& state) noexcept {
    std::array<uint32_t, 8> out{};
    for (size_t i = 0; i < 8; ++i) {
      out[i] = state[i];
    }
    return out;
  }

  static std::array<uint32_t, 8> OutputChainingValue(const Output& out) noexcept {
    return First8Words(
        Compress(out.input_cv, out.block_words, out.counter, out.block_len, out.flags));
  }

  static Output ParentOutput(const std::array<uint32_t, 8>& left_cv,
                             const std::array<uint32_t, 8>& right_cv) noexcept {
    Output out{};
    out.input_cv = kIv;
    for (size_t i = 0; i < 8; ++i) {
      out.block_words[i] = left_cv[i];
      out.block_words[i + 8] = right_cv[i];
    }
    out.counter = 0;
    out.block_len = kBlockLen;
    out.flags = kFlagParent;
    return out;
  }

  static std::array<uint32_t, 8> ParentCv(const std::array<uint32_t, 8>& left_cv,
                                          const std::array<uint32_t, 8>& right_cv) noexcept {
    return OutputChainingValue(ParentOutput(left_cv, right_cv));
  }

  size_t ChunkBytesConsumed() const noexcept {
    return static_cast<size_t>(chunk_.blocks_compressed) * kBlockLen +
           static_cast<size_t>(chunk_.block_len);
  }

  uint32_t ChunkStartFlag() const noexcept {
    return chunk_.blocks_compressed == 0 ? kFlagChunkStart : 0;
  }

  void UpdateChunk(const uint8_t* input, size_t len) noexcept {
    while (len > 0) {
      if (chunk_.block_len == kBlockLen) {
        std::array<uint32_t, 16> words{};
        for (size_t i = 0; i < 16; ++i) {
          words[i] = ReadLe32(chunk_.block.data() + i * 4);
        }
        chunk_.cv = First8Words(Compress(chunk_.cv, words, chunk_.chunk_counter, kBlockLen,
                                         chunk_.flags | ChunkStartFlag()));
        chunk_.blocks_compressed += 1;
        chunk_.block.fill(0);
        chunk_.block_len = 0;
      }

      const size_t want = kBlockLen - static_cast<size_t>(chunk_.block_len);
      const size_t take = std::min(want, len);
      std::memcpy(chunk_.block.data() + chunk_.block_len, input, take);
      chunk_.block_len = static_cast<uint8_t>(chunk_.block_len + take);
      input += take;
      len -= take;
    }
  }

  Output ChunkOutput() const noexcept {
    std::array<uint32_t, 16> words{};
    std::array<uint8_t, kBlockLen> padded = chunk_.block;
    if (chunk_.block_len < kBlockLen) {
      std::memset(padded.data() + chunk_.block_len, 0, kBlockLen - chunk_.block_len);
    }
    for (size_t i = 0; i < 16; ++i) {
      words[i] = ReadLe32(padded.data() + i * 4);
    }
    Output out{};
    out.input_cv = chunk_.cv;
    out.block_words = words;
    out.counter = chunk_.chunk_counter;
    out.block_len = chunk_.block_len;
    out.flags = chunk_.flags | ChunkStartFlag() | kFlagChunkEnd;
    return out;
  }

  void AddChunkChainingValue(std::array<uint32_t, 8> new_cv, uint64_t total_chunks) noexcept {
    while ((total_chunks & 1ULL) == 0 && cv_stack_len_ > 0) {
      --cv_stack_len_;
      new_cv = ParentCv(cv_stack_[cv_stack_len_], new_cv);
      total_chunks >>= 1;
    }
    if (cv_stack_len_ < cv_stack_.size()) {
      cv_stack_[cv_stack_len_++] = new_cv;
    }
  }

  ChunkState chunk_{};
  std::array<std::array<uint32_t, 8>, 54> cv_stack_{};
  size_t cv_stack_len_ = 0;
};

// ============================================================================
// Streaming MD5 (RFC 1321)
// ============================================================================
class Md5Hasher {
 public:
  void Update(const uint8_t* data, size_t len) noexcept {
    total_bytes_ += len;
    size_t offset = 0;
    if (buf_len_ > 0) {
      const size_t take = std::min(64 - buf_len_, len);
      std::memcpy(buf_.data() + buf_len_, data, take);
      buf_len_ += take;
      offset += take;
      if (buf_len_ == 64) {
        Transform(buf_.data());
        buf_len_ = 0;
      }
    }
    while (offset + 64 <= len) {
      Transform(data + offset);
      offset += 64;
    }
    if (offset < len) {
      buf_len_ = len - offset;
      std::memcpy(buf_.data(), data + offset, buf_len_);
    }
  }

  std::string FinalizeHex() {
    const uint64_t total_bits = total_bytes_ * 8ULL;
    const uint8_t pad_start = 0x80u;
    Update(&pad_start, 1);
    const std::array<uint8_t, 64> zeros{};
    if (buf_len_ > 56) {
      Update(zeros.data(), 64 - buf_len_);
    }
    if (buf_len_ < 56) {
      Update(zeros.data(), 56 - buf_len_);
    }
    std::array<uint8_t, 8> len_bytes{};
    WriteLe64(len_bytes.data(), total_bits);
    Update(len_bytes.data(), 8);

    std::array<uint8_t, 16> digest{};
    for (size_t i = 0; i < 4; ++i) {
      WriteLe32(digest.data() + i * 4, h_[i]);
    }
    return BytesToLowerHex(digest.data(), digest.size());
  }

 private:
  void Transform(const uint8_t block[64]) noexcept {
    static constexpr std::array<uint32_t, 64> kS = {
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5,  9, 14, 20, 5,  9, 14, 20, 5,  9, 14, 20, 5,  9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    };
    static constexpr std::array<uint32_t, 64> kK = {
        0xd76aa478u, 0xe8c7b756u, 0x242070dbu, 0xc1bdceeeu, 0xf57c0fafu, 0x4787c62au,
        0xa8304613u, 0xfd469501u, 0x698098d8u, 0x8b44f7afu, 0xffff5bb1u, 0x895cd7beu,
        0x6b901122u, 0xfd987193u, 0xa679438eu, 0x49b40821u, 0xf61e2562u, 0xc040b340u,
        0x265e5a51u, 0xe9b6c7aau, 0xd62f105du, 0x02441453u, 0xd8a1e681u, 0xe7d3fbc8u,
        0x21e1cde6u, 0xc33707d6u, 0xf4d50d87u, 0x455a14edu, 0xa9e3e905u, 0xfcefa3f8u,
        0x676f02d9u, 0x8d2a4c8au, 0xfffa3942u, 0x8771f681u, 0x6d9d6122u, 0xfde5380cu,
        0xa4beea44u, 0x4bdecfa9u, 0xf6bb4b60u, 0xbebfbc70u, 0x289b7ec6u, 0xeaa127fau,
        0xd4ef3085u, 0x04881d05u, 0xd9d4d039u, 0xe6db99e5u, 0x1fa27cf8u, 0xc4ac5665u,
        0xf4292244u, 0x432aff97u, 0xab9423a7u, 0xfc93a039u, 0x655b59c3u, 0x8f0ccc92u,
        0xffeff47du, 0x85845dd1u, 0x6fa87e4fu, 0xfe2ce6e0u, 0xa3014314u, 0x4e0811a1u,
        0xf7537e82u, 0xbd3af235u, 0x2ad7d2bbu, 0xeb86d391u,
    };

    std::array<uint32_t, 16> m{};
    for (size_t i = 0; i < 16; ++i) {
      m[i] = ReadLe32(block + i * 4);
    }

    uint32_t a = h_[0];
    uint32_t b = h_[1];
    uint32_t c = h_[2];
    uint32_t d = h_[3];

    for (uint32_t i = 0; i < 64; ++i) {
      uint32_t f = 0;
      uint32_t g = 0;
      if (i < 16) {
        f = (b & c) | ((~b) & d);
        g = i;
      } else if (i < 32) {
        f = (d & b) | ((~d) & c);
        g = (5u * i + 1u) & 15u;
      } else if (i < 48) {
        f = b ^ c ^ d;
        g = (3u * i + 5u) & 15u;
      } else {
        f = c ^ (b | (~d));
        g = (7u * i) & 15u;
      }
      const uint32_t tmp = d;
      d = c;
      c = b;
      b = b + Rotl32(a + f + kK[i] + m[g], kS[i]);
      a = tmp;
    }

    h_[0] += a;
    h_[1] += b;
    h_[2] += c;
    h_[3] += d;
  }

  std::array<uint32_t, 4> h_{0x67452301u, 0xefcdab89u, 0x98badcfeu, 0x10325476u};
  std::array<uint8_t, 64> buf_{};
  size_t buf_len_ = 0;
  uint64_t total_bytes_ = 0;
};

// ============================================================================
// Streaming SHA-1 (FIPS 180-4)
// ============================================================================
class Sha1Hasher {
 public:
  void Update(const uint8_t* data, size_t len) noexcept {
    total_bytes_ += len;
    size_t offset = 0;
    if (buf_len_ > 0) {
      const size_t take = std::min(64 - buf_len_, len);
      std::memcpy(buf_.data() + buf_len_, data, take);
      buf_len_ += take;
      offset += take;
      if (buf_len_ == 64) {
        Transform(buf_.data());
        buf_len_ = 0;
      }
    }
    while (offset + 64 <= len) {
      Transform(data + offset);
      offset += 64;
    }
    if (offset < len) {
      buf_len_ = len - offset;
      std::memcpy(buf_.data(), data + offset, buf_len_);
    }
  }

  std::string FinalizeHex() {
    const uint64_t total_bits = total_bytes_ * 8ULL;
    const uint8_t pad_start = 0x80u;
    Update(&pad_start, 1);
    const std::array<uint8_t, 64> zeros{};
    if (buf_len_ > 56) {
      Update(zeros.data(), 64 - buf_len_);
    }
    if (buf_len_ < 56) {
      Update(zeros.data(), 56 - buf_len_);
    }
    std::array<uint8_t, 8> len_bytes{};
    WriteBe64(len_bytes.data(), total_bits);
    Update(len_bytes.data(), 8);

    std::array<uint8_t, 20> digest{};
    for (size_t i = 0; i < 5; ++i) {
      WriteBe32(digest.data() + i * 4, h_[i]);
    }
    return BytesToLowerHex(digest.data(), digest.size());
  }

 private:
  void Transform(const uint8_t block[64]) noexcept {
    std::array<uint32_t, 80> w{};
    for (size_t i = 0; i < 16; ++i) {
      w[i] = ReadBe32(block + i * 4);
    }
    for (size_t i = 16; i < 80; ++i) {
      w[i] = Rotl32(w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16], 1);
    }

    uint32_t a = h_[0];
    uint32_t b = h_[1];
    uint32_t c = h_[2];
    uint32_t d = h_[3];
    uint32_t e = h_[4];

    for (size_t i = 0; i < 80; ++i) {
      uint32_t f = 0;
      uint32_t k = 0;
      if (i < 20) {
        f = (b & c) | ((~b) & d);
        k = 0x5A827999u;
      } else if (i < 40) {
        f = b ^ c ^ d;
        k = 0x6ED9EBA1u;
      } else if (i < 60) {
        f = (b & c) | (b & d) | (c & d);
        k = 0x8F1BBCDCu;
      } else {
        f = b ^ c ^ d;
        k = 0xCA62C1D6u;
      }
      const uint32_t tmp = Rotl32(a, 5) + f + e + k + w[i];
      e = d;
      d = c;
      c = Rotl32(b, 30);
      b = a;
      a = tmp;
    }

    h_[0] += a;
    h_[1] += b;
    h_[2] += c;
    h_[3] += d;
    h_[4] += e;
  }

  std::array<uint32_t, 5> h_{0x67452301u, 0xEFCDAB89u, 0x98BADCFEu, 0x10325476u, 0xC3D2E1F0u};
  std::array<uint8_t, 64> buf_{};
  size_t buf_len_ = 0;
  uint64_t total_bytes_ = 0;
};

// ============================================================================
// Streaming SHA-256 (FIPS 180-4) with ARMv8 Crypto Hardware Acceleration
// ============================================================================
class Sha256Hasher {
 public:
  void Update(const uint8_t* data, size_t len) noexcept {
    total_bytes_ += len;
    size_t offset = 0;
    if (buf_len_ > 0) {
      const size_t take = std::min(64 - buf_len_, len);
      std::memcpy(buf_.data() + buf_len_, data, take);
      buf_len_ += take;
      offset += take;
      if (buf_len_ == 64) {
        Transform(buf_.data());
        buf_len_ = 0;
      }
    }
    while (offset + 64 <= len) {
      Transform(data + offset);
      offset += 64;
    }
    if (offset < len) {
      buf_len_ = len - offset;
      std::memcpy(buf_.data(), data + offset, buf_len_);
    }
  }

  std::string FinalizeHex() {
    const uint64_t total_bits = total_bytes_ * 8ULL;
    const uint8_t pad_start = 0x80u;
    Update(&pad_start, 1);
    const std::array<uint8_t, 64> zeros{};
    if (buf_len_ > 56) {
      Update(zeros.data(), 64 - buf_len_);
    }
    if (buf_len_ < 56) {
      Update(zeros.data(), 56 - buf_len_);
    }
    std::array<uint8_t, 8> len_bytes{};
    WriteBe64(len_bytes.data(), total_bits);
    Update(len_bytes.data(), 8);

    std::array<uint8_t, 32> digest{};
    for (size_t i = 0; i < 8; ++i) {
      WriteBe32(digest.data() + i * 4, h_[i]);
    }
    return BytesToLowerHex(digest.data(), digest.size());
  }

 private:
  static constexpr std::array<uint32_t, 64> kK = {
      0x428a2f98u, 0x71374491u, 0xb5c0fbcfu, 0xe9b5dba5u, 0x3956c25bu, 0x59f111f1u,
      0x923f82a4u, 0xab1c5ed5u, 0xd807aa98u, 0x12835b01u, 0x243185beu, 0x550c7dc3u,
      0x72be5d74u, 0x80deb1feu, 0x9bdc06a7u, 0xc19bf174u, 0xe49b69c1u, 0xefbe4786u,
      0x0fc19dc6u, 0x240ca1ccu, 0x2de92c6fu, 0x4a7484aau, 0x5cb0a9dcu, 0x76f988dau,
      0x983e5152u, 0xa831c66du, 0xb00327c8u, 0xbf597fc7u, 0xc6e00bf3u, 0xd5a79147u,
      0x06ca6351u, 0x14292967u, 0x27b70a85u, 0x2e1b2138u, 0x4d2c6dfcu, 0x53380d13u,
      0x650a7354u, 0x766a0abbu, 0x81c2c92eu, 0x92722c85u, 0xa2bfe8a1u, 0xa81a664bu,
      0xc24b8b70u, 0xc76c51a3u, 0xd192e819u, 0xd6990624u, 0xf40e3585u, 0x106aa070u,
      0x19a4c116u, 0x1e376c08u, 0x2748774cu, 0x34b0bcb5u, 0x391c0cb3u, 0x4ed8aa4au,
      0x5b9cca4fu, 0x682e6ff3u, 0x748f82eeu, 0x78a5636fu, 0x84c87814u, 0x8cc70208u,
      0x90befffau, 0xa4506cebu, 0xbef9a3f7u, 0xc67178f2u,
  };

#if defined(__aarch64__)
#if !defined(__ARM_FEATURE_CRYPTO)
  __attribute__((target("crypto")))
#endif
  void TransformArmv8Crypto(const uint8_t block[64]) noexcept {
    uint32x4_t state0 = vld1q_u32(&h_[0]);
    uint32x4_t state1 = vld1q_u32(&h_[4]);
    const uint32x4_t abcd_orig = state0;
    const uint32x4_t efgh_orig = state1;

    uint32x4_t msg0 = vreinterpretq_u32_u8(vrev32q_u8(vld1q_u8(block + 0)));
    uint32x4_t msg1 = vreinterpretq_u32_u8(vrev32q_u8(vld1q_u8(block + 16)));
    uint32x4_t msg2 = vreinterpretq_u32_u8(vrev32q_u8(vld1q_u8(block + 32)));
    uint32x4_t msg3 = vreinterpretq_u32_u8(vrev32q_u8(vld1q_u8(block + 48)));

#define OFA_SHA256_ROUNDS4(m, k_idx)                                 \
    do {                                                             \
      const uint32x4_t wk_ = vaddq_u32((m), vld1q_u32(&kK[(k_idx)])); \
      const uint32x4_t prev0_ = state0;                              \
      state0 = vsha256hq_u32(state0, state1, wk_);                   \
      state1 = vsha256h2q_u32(state1, prev0_, wk_);                  \
    } while (false)

    // Rounds 0..15
    OFA_SHA256_ROUNDS4(msg0, 0);
    msg0 = vsha256su1q_u32(vsha256su0q_u32(msg0, msg1), msg2, msg3);
    OFA_SHA256_ROUNDS4(msg1, 4);
    msg1 = vsha256su1q_u32(vsha256su0q_u32(msg1, msg2), msg3, msg0);
    OFA_SHA256_ROUNDS4(msg2, 8);
    msg2 = vsha256su1q_u32(vsha256su0q_u32(msg2, msg3), msg0, msg1);
    OFA_SHA256_ROUNDS4(msg3, 12);
    msg3 = vsha256su1q_u32(vsha256su0q_u32(msg3, msg0), msg1, msg2);

    // Rounds 16..31
    OFA_SHA256_ROUNDS4(msg0, 16);
    msg0 = vsha256su1q_u32(vsha256su0q_u32(msg0, msg1), msg2, msg3);
    OFA_SHA256_ROUNDS4(msg1, 20);
    msg1 = vsha256su1q_u32(vsha256su0q_u32(msg1, msg2), msg3, msg0);
    OFA_SHA256_ROUNDS4(msg2, 24);
    msg2 = vsha256su1q_u32(vsha256su0q_u32(msg2, msg3), msg0, msg1);
    OFA_SHA256_ROUNDS4(msg3, 28);
    msg3 = vsha256su1q_u32(vsha256su0q_u32(msg3, msg0), msg1, msg2);

    // Rounds 32..47
    OFA_SHA256_ROUNDS4(msg0, 32);
    msg0 = vsha256su1q_u32(vsha256su0q_u32(msg0, msg1), msg2, msg3);
    OFA_SHA256_ROUNDS4(msg1, 36);
    msg1 = vsha256su1q_u32(vsha256su0q_u32(msg1, msg2), msg3, msg0);
    OFA_SHA256_ROUNDS4(msg2, 40);
    msg2 = vsha256su1q_u32(vsha256su0q_u32(msg2, msg3), msg0, msg1);
    OFA_SHA256_ROUNDS4(msg3, 44);
    msg3 = vsha256su1q_u32(vsha256su0q_u32(msg3, msg0), msg1, msg2);

    // Rounds 48..63
    OFA_SHA256_ROUNDS4(msg0, 48);
    OFA_SHA256_ROUNDS4(msg1, 52);
    OFA_SHA256_ROUNDS4(msg2, 56);
    OFA_SHA256_ROUNDS4(msg3, 60);

#undef OFA_SHA256_ROUNDS4

    state0 = vaddq_u32(state0, abcd_orig);
    state1 = vaddq_u32(state1, efgh_orig);
    vst1q_u32(&h_[0], state0);
    vst1q_u32(&h_[4], state1);
  }
#endif

  void TransformSoftware(const uint8_t block[64]) noexcept {
    std::array<uint32_t, 64> w{};
    for (size_t i = 0; i < 16; ++i) {
      w[i] = ReadBe32(block + i * 4);
    }
    for (size_t i = 16; i < 64; ++i) {
      const uint32_t s0 = Rotr32(w[i - 15], 7) ^ Rotr32(w[i - 15], 18) ^ (w[i - 15] >> 3);
      const uint32_t s1 = Rotr32(w[i - 2], 17) ^ Rotr32(w[i - 2], 19) ^ (w[i - 2] >> 10);
      w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }

    uint32_t a = h_[0];
    uint32_t b = h_[1];
    uint32_t c = h_[2];
    uint32_t d = h_[3];
    uint32_t e = h_[4];
    uint32_t f = h_[5];
    uint32_t g = h_[6];
    uint32_t h = h_[7];

    for (size_t i = 0; i < 64; ++i) {
      const uint32_t s1 = Rotr32(e, 6) ^ Rotr32(e, 11) ^ Rotr32(e, 25);
      const uint32_t ch = (e & f) ^ ((~e) & g);
      const uint32_t temp1 = h + s1 + ch + kK[i] + w[i];
      const uint32_t s0 = Rotr32(a, 2) ^ Rotr32(a, 13) ^ Rotr32(a, 22);
      const uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
      const uint32_t temp2 = s0 + maj;

      h = g;
      g = f;
      f = e;
      e = d + temp1;
      d = c;
      c = b;
      b = a;
      a = temp1 + temp2;
    }

    h_[0] += a;
    h_[1] += b;
    h_[2] += c;
    h_[3] += d;
    h_[4] += e;
    h_[5] += f;
    h_[6] += g;
    h_[7] += h;
  }

  void Transform(const uint8_t block[64]) noexcept {
#if defined(__aarch64__) && defined(__ARM_FEATURE_CRYPTO)
    TransformArmv8Crypto(block);
#elif defined(__aarch64__)
    if (CpuHasArmv8Sha256()) {
      TransformArmv8Crypto(block);
    } else {
      TransformSoftware(block);
    }
#else
    TransformSoftware(block);
#endif
  }

  std::array<uint32_t, 8> h_{
      0x6a09e667u, 0xbb67ae85u, 0x3c6ef372u, 0xa54ff53au,
      0x510e527fu, 0x9b05688cu, 0x1f83d9abu, 0x5be0cd19u,
  };
  std::array<uint8_t, 64> buf_{};
  size_t buf_len_ = 0;
  uint64_t total_bytes_ = 0;
};

// ============================================================================
// Streaming SHA-512 (FIPS 180-4)
// ============================================================================
class Sha512Hasher {
 public:
  void Update(const uint8_t* data, size_t len) noexcept {
    const uint64_t prev_lo = total_bytes_lo_;
    total_bytes_lo_ += static_cast<uint64_t>(len);
    if (total_bytes_lo_ < prev_lo) {
      total_bytes_hi_ += 1;
    }

    size_t offset = 0;
    if (buf_len_ > 0) {
      const size_t take = std::min(128 - buf_len_, len);
      std::memcpy(buf_.data() + buf_len_, data, take);
      buf_len_ += take;
      offset += take;
      if (buf_len_ == 128) {
        Transform(buf_.data());
        buf_len_ = 0;
      }
    }
    while (offset + 128 <= len) {
      Transform(data + offset);
      offset += 128;
    }
    if (offset < len) {
      buf_len_ = len - offset;
      std::memcpy(buf_.data(), data + offset, buf_len_);
    }
  }

  std::string FinalizeHex() {
    const uint64_t bits_hi = (total_bytes_hi_ << 3) | (total_bytes_lo_ >> 61);
    const uint64_t bits_lo = total_bytes_lo_ << 3;

    const uint8_t pad_start = 0x80u;
    Update(&pad_start, 1);
    const std::array<uint8_t, 128> zeros{};
    if (buf_len_ > 112) {
      Update(zeros.data(), 128 - buf_len_);
    }
    if (buf_len_ < 112) {
      Update(zeros.data(), 112 - buf_len_);
    }
    std::array<uint8_t, 16> len_bytes{};
    WriteBe64(len_bytes.data(), bits_hi);
    WriteBe64(len_bytes.data() + 8, bits_lo);
    Update(len_bytes.data(), 16);

    std::array<uint8_t, 64> digest{};
    for (size_t i = 0; i < 8; ++i) {
      WriteBe64(digest.data() + i * 8, h_[i]);
    }
    return BytesToLowerHex(digest.data(), digest.size());
  }

 private:
  void Transform(const uint8_t block[128]) noexcept {
    static constexpr std::array<uint64_t, 80> kK = {
        0x428a2f98d728ae22ULL, 0x7137449123ef65cdULL, 0xb5c0fbcfec4d3b2fULL,
        0xe9b5dba58189dbbcULL, 0x3956c25bf348b538ULL, 0x59f111f1b605d019ULL,
        0x923f82a4af194f9bULL, 0xab1c5ed5da6d8118ULL, 0xd807aa98a3030242ULL,
        0x12835b0145706fbeULL, 0x243185be4ee4b28cULL, 0x550c7dc3d5ffb4e2ULL,
        0x72be5d74f27b896fULL, 0x80deb1fe3b1696b1ULL, 0x9bdc06a725c71235ULL,
        0xc19bf174cf692694ULL, 0xe49b69c19ef14ad2ULL, 0xefbe4786384f25e3ULL,
        0x0fc19dc68b8cd5b5ULL, 0x240ca1cc77ac9c65ULL, 0x2de92c6f592b0275ULL,
        0x4a7484aa6ea6e483ULL, 0x5cb0a9dcbd41fbd4ULL, 0x76f988da831153b5ULL,
        0x983e5152ee66dfabULL, 0xa831c66d2db43210ULL, 0xb00327c898fb213fULL,
        0xbf597fc7beef0ee4ULL, 0xc6e00bf33da88fc2ULL, 0xd5a79147930aa725ULL,
        0x06ca6351e003826fULL, 0x142929670a0e6e70ULL, 0x27b70a8546d22ffcULL,
        0x2e1b21385c26c926ULL, 0x4d2c6dfc5ac42aedULL, 0x53380d139d95b3dfULL,
        0x650a73548baf63deULL, 0x766a0abb3c77b2a8ULL, 0x81c2c92e47edaee6ULL,
        0x92722c851482353bULL, 0xa2bfe8a14cf10364ULL, 0xa81a664bbc423001ULL,
        0xc24b8b70d0f89791ULL, 0xc76c51a30654be30ULL, 0xd192e819d6ef5218ULL,
        0xd69906245565a910ULL, 0xf40e35855771202aULL, 0x106aa07032bbd1b8ULL,
        0x19a4c116b8d2d0c8ULL, 0x1e376c085141ab53ULL, 0x2748774cdf8eeb99ULL,
        0x34b0bcb5e19b48a8ULL, 0x391c0cb3c5c95a63ULL, 0x4ed8aa4ae3418acbULL,
        0x5b9cca4f7763e373ULL, 0x682e6ff3d6b2b8a3ULL, 0x748f82ee5defb2fcULL,
        0x78a5636f43172f60ULL, 0x84c87814a1f0ab72ULL, 0x8cc702081a6439ecULL,
        0x90befffa23631e28ULL, 0xa4506cebde82bde9ULL, 0xbef9a3f7b2c67915ULL,
        0xc67178f2e372532bULL, 0xca273eceea26619cULL, 0xd186b8c721c0c207ULL,
        0xeada7dd6cde0eb1eULL, 0xf57d4f7fee6ed178ULL, 0x06f067aa72176fbaULL,
        0x0a637dc5a2c898a6ULL, 0x113f9804bef90daeULL, 0x1b710b35131c471bULL,
        0x28db77f523047d84ULL, 0x32caab7b40c72493ULL, 0x3c9ebe0a15c9bebcULL,
        0x431d67c49c100d4cULL, 0x4cc5d4becb3e42b6ULL, 0x597f299cfc657e2aULL,
        0x5fcb6fab3ad6faecULL, 0x6c44198c4a475817ULL,
    };

    std::array<uint64_t, 80> w{};
    for (size_t i = 0; i < 16; ++i) {
      w[i] = ReadBe64(block + i * 8);
    }
    for (size_t i = 16; i < 80; ++i) {
      const uint64_t s0 = Rotr64(w[i - 15], 1) ^ Rotr64(w[i - 15], 8) ^ (w[i - 15] >> 7);
      const uint64_t s1 = Rotr64(w[i - 2], 19) ^ Rotr64(w[i - 2], 61) ^ (w[i - 2] >> 6);
      w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }

    uint64_t a = h_[0];
    uint64_t b = h_[1];
    uint64_t c = h_[2];
    uint64_t d = h_[3];
    uint64_t e = h_[4];
    uint64_t f = h_[5];
    uint64_t g = h_[6];
    uint64_t h = h_[7];

    for (size_t i = 0; i < 80; ++i) {
      const uint64_t s1 = Rotr64(e, 14) ^ Rotr64(e, 18) ^ Rotr64(e, 41);
      const uint64_t ch = (e & f) ^ ((~e) & g);
      const uint64_t temp1 = h + s1 + ch + kK[i] + w[i];
      const uint64_t s0 = Rotr64(a, 28) ^ Rotr64(a, 34) ^ Rotr64(a, 39);
      const uint64_t maj = (a & b) ^ (a & c) ^ (b & c);
      const uint64_t temp2 = s0 + maj;

      h = g;
      g = f;
      f = e;
      e = d + temp1;
      d = c;
      c = b;
      b = a;
      a = temp1 + temp2;
    }

    h_[0] += a;
    h_[1] += b;
    h_[2] += c;
    h_[3] += d;
    h_[4] += e;
    h_[5] += f;
    h_[6] += g;
    h_[7] += h;
  }

  std::array<uint64_t, 8> h_{
      0x6a09e667f3bcc908ULL, 0xbb67ae8584caa73bULL, 0x3c6ef372fe94f82bULL,
      0xa54ff53a5f1d36f1ULL, 0x510e527fade682d1ULL, 0x9b05688c2b3e6c1fULL,
      0x1f83d9abfb41bd6bULL, 0x5be0cd19137e2179ULL,
  };
  std::array<uint8_t, 128> buf_{};
  size_t buf_len_ = 0;
  uint64_t total_bytes_lo_ = 0;
  uint64_t total_bytes_hi_ = 0;
};

template <typename ReadChunkFn>
HashResult RunStreamingHash(int64_t offset, int64_t length, HashAlgorithm algorithm,
                            ReadChunkFn&& read_chunk) noexcept {
  HashResult res{};
  try {
    auto buffer = std::make_unique<uint8_t[]>(kStreamBufferBytes);
    const bool read_to_eof = (length < 0);
    int64_t remaining = length;
    int64_t cursor = offset;

    auto feed_all = [&](auto& hasher) -> int32_t {
      while (read_to_eof || remaining > 0) {
        const size_t to_read =
            read_to_eof ? kStreamBufferBytes
                        : static_cast<size_t>(
                              std::min<int64_t>(remaining, static_cast<int64_t>(kStreamBufferBytes)));
        const int64_t n = read_chunk(cursor, buffer.get(), to_read);
        if (n < 0) {
          return static_cast<int32_t>(n);
        }
        if (n == 0) {
          break;
        }
        hasher.Update(buffer.get(), static_cast<size_t>(n));
        cursor += n;
        if (!read_to_eof) {
          remaining -= n;
        }
      }
      return 0;
    };

    switch (algorithm) {
      case HashAlgorithm::kCrc32: {
        Crc32Hasher hasher;
        res.err_code = feed_all(hasher);
        if (res.err_code == 0) res.hex_digest = hasher.FinalizeHex();
        break;
      }
      case HashAlgorithm::kMd5: {
        Md5Hasher hasher;
        res.err_code = feed_all(hasher);
        if (res.err_code == 0) res.hex_digest = hasher.FinalizeHex();
        break;
      }
      case HashAlgorithm::kSha1: {
        Sha1Hasher hasher;
        res.err_code = feed_all(hasher);
        if (res.err_code == 0) res.hex_digest = hasher.FinalizeHex();
        break;
      }
      case HashAlgorithm::kSha256: {
        Sha256Hasher hasher;
        res.err_code = feed_all(hasher);
        if (res.err_code == 0) res.hex_digest = hasher.FinalizeHex();
        break;
      }
      case HashAlgorithm::kCrc32c: {
        Crc32cHasher hasher;
        res.err_code = feed_all(hasher);
        if (res.err_code == 0) res.hex_digest = hasher.FinalizeHex();
        break;
      }
      case HashAlgorithm::kBlake3: {
        Blake3Hasher hasher;
        res.err_code = feed_all(hasher);
        if (res.err_code == 0) res.hex_digest = hasher.FinalizeHex();
        break;
      }
      case HashAlgorithm::kSha512: {
        Sha512Hasher hasher;
        res.err_code = feed_all(hasher);
        if (res.err_code == 0) res.hex_digest = hasher.FinalizeHex();
        break;
      }
    }
  } catch (...) {
    res.err_code = -ENOMEM;
  }
  return res;
}

template <typename HasherT>
int32_t FeedFileViaSlidingMmap(int fd, int64_t offset, int64_t total_len, size_t page_size,
                               HasherT& hasher) noexcept {
  if (total_len <= 0) {
    return 0;
  }

  const int64_t page = static_cast<int64_t>(page_size);
  int64_t cursor = offset;
  int64_t remaining = total_len;
  std::unique_ptr<uint8_t[]> fallback_buf;

  while (remaining > 0) {
    const int64_t map_offset = (cursor / page) * page;
    const size_t delta = static_cast<size_t>(cursor - map_offset);
    const size_t max_window_data = (kMmapWindowBytes > delta) ? (kMmapWindowBytes - delta) : page_size;
    const size_t chunk_len = static_cast<size_t>(
        std::min<int64_t>(remaining, static_cast<int64_t>(max_window_data)));
    const size_t map_len = delta + chunk_len;

    void* mapped =
        ::mmap64(nullptr, map_len, PROT_READ, MAP_PRIVATE, fd, static_cast<off64_t>(map_offset));
    if (mapped != MAP_FAILED) {
      ::madvise(mapped, map_len, MADV_SEQUENTIAL);
      ::madvise(mapped, map_len, MADV_WILLNEED);
      const auto* ptr = static_cast<const uint8_t*>(mapped) + delta;
      hasher.Update(ptr, chunk_len);
      ::madvise(mapped, map_len, MADV_DONTNEED);
      ::munmap(mapped, map_len);
      cursor += static_cast<int64_t>(chunk_len);
      remaining -= static_cast<int64_t>(chunk_len);
      continue;
    }

    // Fallback to pread64 when mount (e.g. FUSE/SAF) rejects mmap64
    if (!fallback_buf) {
      fallback_buf = std::make_unique<uint8_t[]>(kStreamBufferBytes);
    }
    size_t left = chunk_len;
    while (left > 0) {
      const size_t want = std::min(left, kStreamBufferBytes);
      ssize_t n = 0;
      do {
        n = ::pread64(fd, fallback_buf.get(), want, static_cast<off64_t>(cursor));
      } while (n < 0 && errno == EINTR);
      if (n < 0) {
        return -errno;
      }
      if (n == 0) {
        return 0;
      }
      hasher.Update(fallback_buf.get(), static_cast<size_t>(n));
      cursor += n;
      remaining -= n;
      left -= static_cast<size_t>(n);
    }
  }
  return 0;
}

}  // namespace

uint32_t HashEngine::Crc32cBuffer(const uint8_t* data, size_t length,
                                  uint32_t initial_crc) noexcept {
  if (data == nullptr || length == 0) {
    return initial_crc;
  }

  uint32_t crc = ~initial_crc;
  size_t i = 0;

#if defined(__aarch64__) && defined(__ARM_FEATURE_CRC32)
  while (i + 8 <= length) {
    uint64_t chunk = 0;
    std::memcpy(&chunk, data + i, sizeof(chunk));
    crc = __crc32cd(crc, chunk);
    i += 8;
  }
  while (i < length) {
    crc = __crc32cb(crc, data[i]);
    ++i;
  }
#elif defined(__aarch64__)
  if (CpuHasArmv8Crc32()) {
    crc = Crc32cBufferArmv8Hw(data, length, crc);
  } else {
    while (i + 8 <= length) {
      const uint32_t lo = ReadLe32(data + i) ^ crc;
      const uint32_t hi = ReadLe32(data + i + 4);
      crc = kCrc32cTables.t[7][lo & 0xFFu] ^
            kCrc32cTables.t[6][(lo >> 8) & 0xFFu] ^
            kCrc32cTables.t[5][(lo >> 16) & 0xFFu] ^
            kCrc32cTables.t[4][(lo >> 24) & 0xFFu] ^
            kCrc32cTables.t[3][hi & 0xFFu] ^
            kCrc32cTables.t[2][(hi >> 8) & 0xFFu] ^
            kCrc32cTables.t[1][(hi >> 16) & 0xFFu] ^
            kCrc32cTables.t[0][(hi >> 24) & 0xFFu];
      i += 8;
    }
    while (i < length) {
      crc = kCrc32cTables.t[0][(crc ^ data[i]) & 0xFFu] ^ (crc >> 8);
      ++i;
    }
  }
#else
  while (i + 8 <= length) {
    const uint32_t lo = ReadLe32(data + i) ^ crc;
    const uint32_t hi = ReadLe32(data + i + 4);
    crc = kCrc32cTables.t[7][lo & 0xFFu] ^
          kCrc32cTables.t[6][(lo >> 8) & 0xFFu] ^
          kCrc32cTables.t[5][(lo >> 16) & 0xFFu] ^
          kCrc32cTables.t[4][(lo >> 24) & 0xFFu] ^
          kCrc32cTables.t[3][hi & 0xFFu] ^
          kCrc32cTables.t[2][(hi >> 8) & 0xFFu] ^
          kCrc32cTables.t[1][(hi >> 16) & 0xFFu] ^
          kCrc32cTables.t[0][(hi >> 24) & 0xFFu];
    i += 8;
  }
  while (i < length) {
    crc = kCrc32cTables.t[0][(crc ^ data[i]) & 0xFFu] ^ (crc >> 8);
    ++i;
  }
#endif

  return ~crc;
}

uint32_t HashEngine::Crc32cCombine(uint32_t crc1, uint32_t crc2, uint64_t len2) noexcept {
  if (len2 == 0) {
    return crc1;
  }

  uint32_t even[32];
  uint32_t odd[32];

  // Operator for one zero bit under Castagnoli polynomial 0x82F63B78
  odd[0] = kCrc32cPoly;
  uint32_t row = 1u;
  for (size_t n = 1; n < 32; ++n) {
    odd[n] = row;
    row <<= 1;
  }

  // Operator for two zero bits, then four zero bits
  Gf2MatrixSquare(even, odd);
  Gf2MatrixSquare(odd, even);

  // Apply len2 zero bytes to crc1 via O(log len2) repeated squaring
  do {
    Gf2MatrixSquare(even, odd);
    if ((len2 & 1ULL) != 0) {
      crc1 = Gf2MatrixTimes(even, crc1);
    }
    len2 >>= 1;
    if (len2 == 0) {
      break;
    }

    Gf2MatrixSquare(odd, even);
    if ((len2 & 1ULL) != 0) {
      crc1 = Gf2MatrixTimes(odd, crc1);
    }
    len2 >>= 1;
  } while (len2 != 0);

  return crc1 ^ crc2;
}

bool HashEngine::TryParseAlgorithm(int32_t raw_value, HashAlgorithm& out_alg) noexcept {
  switch (raw_value) {
    case 0:
      out_alg = HashAlgorithm::kCrc32;
      return true;
    case 1:
      out_alg = HashAlgorithm::kMd5;
      return true;
    case 2:
      out_alg = HashAlgorithm::kSha1;
      return true;
    case 3:
      out_alg = HashAlgorithm::kSha256;
      return true;
    case 4:
      out_alg = HashAlgorithm::kCrc32c;
      return true;
    case 5:
      out_alg = HashAlgorithm::kBlake3;
      return true;
    case 6:
      out_alg = HashAlgorithm::kSha512;
      return true;
    default:
      return false;
  }
}

HashResult HashEngine::HashHandleRange(StorageAllocator& allocator, int64_t handle_id,
                                       int64_t offset, int64_t length,
                                       HashAlgorithm algorithm) noexcept {
  if (offset < 0) {
    return HashResult{-EINVAL, {}};
  }
  return RunStreamingHash(offset, length, algorithm,
                          [&](int64_t pos, uint8_t* dst, size_t count) noexcept -> int64_t {
                            return allocator.PreadOffset(handle_id, pos, dst, count);
                          });
}

HashResult HashEngine::HashFileRange(const std::string& path, int64_t offset, int64_t length,
                                     HashAlgorithm algorithm) noexcept {
  if (path.empty() || offset < 0) {
    return HashResult{-EINVAL, {}};
  }

  int raw_fd = -1;
  do {
    raw_fd = ::open(path.c_str(), O_RDONLY | O_CLOEXEC);
  } while (raw_fd < 0 && errno == EINTR);

  if (raw_fd < 0) {
    return HashResult{-errno, {}};
  }

  UniqueFd fd(raw_fd);
#if defined(POSIX_FADV_SEQUENTIAL)
  (void)::posix_fadvise64(fd.get(), static_cast<off64_t>(offset),
                          length > 0 ? static_cast<off64_t>(length) : 0, POSIX_FADV_SEQUENTIAL);
#endif
  return RunStreamingHash(offset, length, algorithm,
                          [&](int64_t pos, uint8_t* dst, size_t count) noexcept -> int64_t {
                            while (true) {
                              const ssize_t n =
                                  ::pread64(fd.get(), dst, count, static_cast<off64_t>(pos));
                              if (n < 0) {
                                if (errno == EINTR) continue;
                                return -errno;
                              }
                              return static_cast<int64_t>(n);
                            }
                          });
}

HashResult HashEngine::MmapStreamHashFile(const std::string& path, int64_t offset, int64_t length,
                                          HashAlgorithm algorithm) noexcept {
  HashResult res{};
  try {
    if (path.empty() || offset < 0) {
      return HashResult{-EINVAL, {}};
    }

    int raw_fd = -1;
    do {
      raw_fd = ::open(path.c_str(), O_RDONLY | O_CLOEXEC);
    } while (raw_fd < 0 && errno == EINTR);

    if (raw_fd < 0) {
      return HashResult{-errno, {}};
    }
    UniqueFd fd(raw_fd);
#if defined(POSIX_FADV_SEQUENTIAL)
    (void)::posix_fadvise64(fd.get(), static_cast<off64_t>(offset),
                            length > 0 ? static_cast<off64_t>(length) : 0, POSIX_FADV_SEQUENTIAL);
#endif

    struct stat64 st{};
    if (::fstat64(fd.get(), &st) != 0) {
      return HashResult{-errno, {}};
    }

    const int64_t file_size = static_cast<int64_t>(st.st_size);
    const int64_t clamped_offset = std::min(offset, file_size);
    const int64_t avail = file_size - clamped_offset;
    const int64_t to_hash = (length < 0) ? avail : std::min(length, avail);

    const long sys_page = ::sysconf(_SC_PAGE_SIZE);
    const size_t page_size = (sys_page >= 4096) ? static_cast<size_t>(sys_page) : 16384u;

    switch (algorithm) {
      case HashAlgorithm::kCrc32: {
        Crc32Hasher hasher;
        res.err_code = FeedFileViaSlidingMmap(fd.get(), clamped_offset, to_hash, page_size, hasher);
        if (res.err_code == 0) res.hex_digest = hasher.FinalizeHex();
        break;
      }
      case HashAlgorithm::kMd5: {
        Md5Hasher hasher;
        res.err_code = FeedFileViaSlidingMmap(fd.get(), clamped_offset, to_hash, page_size, hasher);
        if (res.err_code == 0) res.hex_digest = hasher.FinalizeHex();
        break;
      }
      case HashAlgorithm::kSha1: {
        Sha1Hasher hasher;
        res.err_code = FeedFileViaSlidingMmap(fd.get(), clamped_offset, to_hash, page_size, hasher);
        if (res.err_code == 0) res.hex_digest = hasher.FinalizeHex();
        break;
      }
      case HashAlgorithm::kSha256: {
        Sha256Hasher hasher;
        res.err_code = FeedFileViaSlidingMmap(fd.get(), clamped_offset, to_hash, page_size, hasher);
        if (res.err_code == 0) res.hex_digest = hasher.FinalizeHex();
        break;
      }
      case HashAlgorithm::kCrc32c: {
        Crc32cHasher hasher;
        res.err_code = FeedFileViaSlidingMmap(fd.get(), clamped_offset, to_hash, page_size, hasher);
        if (res.err_code == 0) res.hex_digest = hasher.FinalizeHex();
        break;
      }
      case HashAlgorithm::kBlake3: {
        Blake3Hasher hasher;
        res.err_code = FeedFileViaSlidingMmap(fd.get(), clamped_offset, to_hash, page_size, hasher);
        if (res.err_code == 0) res.hex_digest = hasher.FinalizeHex();
        break;
      }
      case HashAlgorithm::kSha512: {
        Sha512Hasher hasher;
        res.err_code = FeedFileViaSlidingMmap(fd.get(), clamped_offset, to_hash, page_size, hasher);
        if (res.err_code == 0) res.hex_digest = hasher.FinalizeHex();
        break;
      }
    }
  } catch (...) {
    res.err_code = -ENOMEM;
  }
  return res;
}

HashResult HashEngine::HashMemory(const uint8_t* data, size_t length,
                                  HashAlgorithm algorithm) noexcept {
  if (length > 0 && data == nullptr) {
    return HashResult{-EINVAL, {}};
  }
  return RunStreamingHash(
      0, static_cast<int64_t>(length), algorithm,
      [&](int64_t pos, uint8_t* dst, size_t count) noexcept -> int64_t {
        if (pos >= static_cast<int64_t>(length)) return 0;
        const size_t avail = length - static_cast<size_t>(pos);
        const size_t n = std::min(avail, count);
        if (n > 0) {
          std::memcpy(dst, data + pos, n);
        }
        return static_cast<int64_t>(n);
      });
}

bool HashEngine::ConstantTimeHexEquals(std::string_view a, std::string_view b) noexcept {
  if (a.size() != b.size() || a.empty()) {
    return false;
  }
  uint8_t diff = 0;
  for (size_t i = 0; i < a.size(); ++i) {
    auto to_lower = [](char c) noexcept -> uint8_t {
      return (c >= 'A' && c <= 'Z') ? static_cast<uint8_t>(c + ('a' - 'A'))
                                    : static_cast<uint8_t>(c);
    };
    diff |= static_cast<uint8_t>(to_lower(a[i]) ^ to_lower(b[i]));
  }
  return diff == 0;
}

}  // namespace oneforall
