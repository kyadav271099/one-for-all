#pragma once

#include "storage_allocator.hpp"

#include <array>
#include <cstddef>
#include <cstdint>
#include <string>
#include <string_view>

namespace oneforall {

enum class HashAlgorithm : int32_t {
  kCrc32 = 0,
  kMd5 = 1,
  kSha1 = 2,
  kSha256 = 3,
  kCrc32c = 4,
  kBlake3 = 5,
  kSha512 = 6,
};

struct HashResult {
  int32_t err_code = 0;  // 0 on success, negative errno on error
  std::string hex_digest;
};

class HashEngine {
 public:
  // Streaming hash over a byte range [offset, offset + length) of an open StorageAllocator handle
  // using lock-free pread64. Pass length < 0 to hash from offset through EOF.
  // Supports CRC32, MD5, SHA-1, SHA-256, CRC32C, BLAKE3, and SHA-512.
  static HashResult HashHandleRange(StorageAllocator& allocator, int64_t handle_id,
                                    int64_t offset, int64_t length,
                                    HashAlgorithm algorithm) noexcept;

  // Streaming hash over a file on disk at [offset, offset + length). Pass length < 0 for full file.
  static HashResult HashFileRange(const std::string& path, int64_t offset, int64_t length,
                                  HashAlgorithm algorithm) noexcept;

  // Zero-copy bounded 64 MB sliding-window mmap64 reader aligned dynamically to sysconf(_SC_PAGE_SIZE)
  // (safe on 16 KB Android 17 devices and >4 GB files on 32-bit armeabi-v7a) with
  // MADV_SEQUENTIAL | MADV_WILLNEED prefetch and immediate MADV_DONTNEED page release (<64 MB RSS).
  // Automatically falls back to pread64 if the underlying mount disallows mmap.
  static HashResult MmapStreamHashFile(const std::string& path, int64_t offset, int64_t length,
                                       HashAlgorithm algorithm) noexcept;

  // Direct in-memory streaming hash helper.
  static HashResult HashMemory(const uint8_t* data, size_t length,
                               HashAlgorithm algorithm) noexcept;

  // Hardware-accelerated (ARMv8 CRC32C when available) / slicing-by-8 software Castagnoli CRC32C
  // over an in-memory buffer. Pass initial_crc = 0 for a new segment, or previous CRC32C to extend.
  static uint32_t Crc32cBuffer(const uint8_t* data, size_t length,
                               uint32_t initial_crc = 0) noexcept;

  // Algebraic GF(2) matrix-exponentiation combination of two consecutive CRC32C digests
  // in O(log(len2)) time so parallel segments verify against cloud/RFC 9530 CRC32C headers
  // with zero disk re-read.
  static uint32_t Crc32cCombine(uint32_t crc1, uint32_t crc2, uint64_t len2) noexcept;

  // Constant-time case-insensitive hex digest comparison.
  static bool ConstantTimeHexEquals(std::string_view a, std::string_view b) noexcept;

  // Validates algorithm integer enum from C-ABI / JNI.
  static bool TryParseAlgorithm(int32_t raw_value, HashAlgorithm& out_alg) noexcept;
};

}  // namespace oneforall
