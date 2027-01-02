#!/usr/bin/env bash
set -euo pipefail

# ==============================================================================
# Cross-compiles FFmpeg 8.1.4 ("Hoare", git tag n8.1.4) for Android ABIs
# (arm64-v8a, armeabi-v7a) as strictly LGPL v2.1+ shared libraries with:
#   - Unversioned Android-clean SONAMEs: libavformat.so, libavcodec.so,
#     libavutil.so, libswresample.so
#   - 16 KB ELF LOAD segment page alignment (-Wl,-z,max-page-size=16384
#     -Wl,-z,common-page-size=16384)
#   - Zero network stack (Rust handles HTTP/3 QUIC & Tor/Orbot socks5h routing)
#
# Output:
#   app/src/main/cpp/third_party/ffmpeg/<abi>/{include,lib}
# ==============================================================================

FFMPEG_VERSION="8.1.4"
FFMPEG_TAG="n8.1.4"
FFMPEG_TARBALL_URL="https://ffmpeg.org/releases/ffmpeg-${FFMPEG_VERSION}.tar.xz"
FFMPEG_GIT_URL="https://git.ffmpeg.org/ffmpeg.git"
API_LEVEL="${ANDROID_API_LEVEL:-26}"
TARGET_ABIS="${ABIS:-arm64-v8a armeabi-v7a}"
REQUIRED_LIBS=(libavformat.so libavcodec.so libavutil.so libswresample.so)

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
OUT_ROOT="${REPO_ROOT}/app/src/main/cpp/third_party/ffmpeg"
WORK_ROOT="${FFMPEG_BUILD_WORK_DIR:-${REPO_ROOT}/.ffmpeg-build}"
SRC_DIR="${WORK_ROOT}/ffmpeg-${FFMPEG_VERSION}"

log() {
  printf '[build_ffmpeg_android] %s\n' "$*"
}

die() {
  printf '[build_ffmpeg_android] ERROR: %s\n' "$*" >&2
  exit 1
}

resolve_ndk() {
  local candidates=()
  [ -n "${ANDROID_NDK_HOME:-}" ] && candidates+=("${ANDROID_NDK_HOME}")
  [ -n "${ANDROID_NDK_ROOT:-}" ] && candidates+=("${ANDROID_NDK_ROOT}")
  [ -n "${ANDROID_HOME:-}" ] && candidates+=("${ANDROID_HOME}/ndk/28.0.13004108")
  [ -n "${ANDROID_SDK_ROOT:-}" ] && candidates+=("${ANDROID_SDK_ROOT}/ndk/28.0.13004108")

  for c in "${candidates[@]}"; do
    if [ -d "${c}/toolchains/llvm/prebuilt" ]; then
      printf '%s' "${c}"
      return 0
    fi
  done
  return 1
}

resolve_host_tag() {
  local prebuilt_dir="$1"
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}:${arch}" in
    Linux:x86_64) candidates=("linux-x86_64") ;;
    Darwin:arm64) candidates=("darwin-arm64" "darwin-x86_64") ;;
    Darwin:x86_64) candidates=("darwin-x86_64") ;;
    *) die "Unsupported host platform: ${os}/${arch}" ;;
  esac
  for tag in "${candidates[@]}"; do
    if [ -d "${prebuilt_dir}/${tag}/bin" ]; then
      printf '%s' "${tag}"
      return 0
    fi
  done
  die "No NDK LLVM host prebuilt found under ${prebuilt_dir}"
}

abi_outputs_valid() {
  local abi="$1"
  local abi_dir="${OUT_ROOT}/${abi}"
  [ -f "${abi_dir}/include/libavformat/avformat.h" ] || return 1
  [ -f "${abi_dir}/include/libavcodec/avcodec.h" ] || return 1
  [ -f "${abi_dir}/include/libavutil/avutil.h" ] || return 1
  [ -f "${abi_dir}/include/libswresample/swresample.h" ] || return 1
  for lib in "${REQUIRED_LIBS[@]}"; do
    [ -f "${abi_dir}/lib/${lib}" ] || return 1
  done
  return 0
}

all_outputs_valid() {
  local abi
  for abi in ${TARGET_ABIS}; do
    abi_outputs_valid "${abi}" || return 1
  done
  return 0
}

verify_so_elf() {
  local abi="$1"
  local so_path="$2"
  local expected_name="$3"
  local objdump="$4"

  [ -f "${so_path}" ] || die "Missing expected shared library: ${so_path}"

  local phdrs
  phdrs="$("${objdump}" -p "${so_path}")"

  local soname
  soname="$(printf '%s\n' "${phdrs}" | awk '/SONAME/ { print $2; exit }')"
  if [ "${soname}" != "${expected_name}" ]; then
    die "Unexpected SONAME for ${so_path}: got '${soname}', expected '${expected_name}'"
  fi

  local load_lines
  load_lines="$(printf '%s\n' "${phdrs}" | grep -E '^[[:space:]]*LOAD[[:space:]]' || true)"
  [ -n "${load_lines}" ] || die "No PT_LOAD segments found in ${so_path}"

  case "${abi}" in
    arm64-v8a|x86_64)
      while IFS= read -r line; do
        if ! printf '%s' "${line}" | grep -qE 'align 2\*\*(14|15|16)'; then
          die "16 KB alignment check failed for ${so_path}: ${line}"
        fi
      done <<< "${load_lines}"
      log "Verified ${expected_name} (${abi}, ${so_path}): SONAME=${soname}, all LOAD segments >= 16 KB aligned"
      ;;
    *)
      local first_align
      first_align="$(printf '%s\n' "${load_lines}" | awk 'NR==1 { print $NF }')"
      log "Verified ${expected_name} (${abi}, ${so_path}): SONAME=${soname}, 32-bit LOAD align=${first_align} (16 KB check applies to 64-bit ABIs)"
      ;;
  esac
}

fetch_ffmpeg_source() {
  mkdir -p "${WORK_ROOT}"
  if [ -f "${SRC_DIR}/configure" ] && [ -f "${SRC_DIR}/RELEASE" ]; then
    local existing_rel
    existing_rel="$(tr -d '[:space:]' < "${SRC_DIR}/RELEASE")"
    if [ "${existing_rel}" = "${FFMPEG_VERSION}" ]; then
      log "Reusing verified FFmpeg ${FFMPEG_VERSION} source tree at ${SRC_DIR}"
      return 0
    fi
    log "Existing FFmpeg tree version '${existing_rel}' != '${FFMPEG_VERSION}', refetching..."
    rm -rf "${SRC_DIR}"
  fi

  local tarball="${WORK_ROOT}/ffmpeg-${FFMPEG_VERSION}.tar.xz"
  rm -rf "${SRC_DIR}" "${tarball}"

  if command -v curl >/dev/null 2>&1; then
    log "Downloading ${FFMPEG_TARBALL_URL}..."
    if curl -fsSL --retry 3 --retry-delay 3 -o "${tarball}" "${FFMPEG_TARBALL_URL}"; then
      if [ -n "${FFMPEG_SHA256:-}" ]; then
        local actual_sha
        actual_sha="$(sha256sum "${tarball}" | awk '{print $1}')"
        [ "${actual_sha}" = "${FFMPEG_SHA256}" ] || die "SHA-256 mismatch: expected ${FFMPEG_SHA256}, got ${actual_sha}"
        log "Verified SHA-256 checksum."
      fi
      tar -tJf "${tarball}" >/dev/null || die "Downloaded tarball failed integrity check: ${tarball}"
      tar -xJf "${tarball}" -C "${WORK_ROOT}"
      rm -f "${tarball}"
    else
      log "Release tarball unavailable; falling back to shallow git clone of tag ${FFMPEG_TAG}..."
      git clone --depth 1 --branch "${FFMPEG_TAG}" "${FFMPEG_GIT_URL}" "${SRC_DIR}"
    fi
  else
    log "curl not found; cloning tag ${FFMPEG_TAG} via git..."
    git clone --depth 1 --branch "${FFMPEG_TAG}" "${FFMPEG_GIT_URL}" "${SRC_DIR}"
  fi

  [ -f "${SRC_DIR}/configure" ] || die "FFmpeg configure script missing in ${SRC_DIR}"
  if [ -f "${SRC_DIR}/RELEASE" ]; then
    local rel
    rel="$(tr -d '[:space:]' < "${SRC_DIR}/RELEASE")"
    log "Prepared FFmpeg source RELEASE=${rel}"
  fi
}

build_abi() {
  local abi="$1"
  local toolchain_bin="$2"
  local objdump="$3"
  local llvm_strip="$4"
  local llvm_ar="$5"
  local llvm_nm="$6"
  local llvm_ranlib="$7"

  local arch cpu cc cxx cross_prefix extra_cflags extra_cpu_flags
  case "${abi}" in
    arm64-v8a)
      arch="aarch64"
      cpu="armv8-a"
      cc="${toolchain_bin}/aarch64-linux-android${API_LEVEL}-clang"
      cxx="${toolchain_bin}/aarch64-linux-android${API_LEVEL}-clang++"
      cross_prefix="${toolchain_bin}/aarch64-linux-android-"
      extra_cflags="-O3 -fPIC -DANDROID -D__ANDROID_API__=${API_LEVEL}"
      extra_cpu_flags=(--arch="${arch}" --cpu="${cpu}" --enable-neon)
      ;;
    armeabi-v7a)
      arch="arm"
      cpu="armv7-a"
      cc="${toolchain_bin}/armv7a-linux-androideabi${API_LEVEL}-clang"
      cxx="${toolchain_bin}/armv7a-linux-androideabi${API_LEVEL}-clang++"
      cross_prefix="${toolchain_bin}/arm-linux-androideabi-"
      extra_cflags="-O3 -fPIC -march=armv7-a -mfpu=neon -mthumb -DANDROID -D__ANDROID_API__=${API_LEVEL}"
      extra_cpu_flags=(--arch="${arch}" --cpu="${cpu}" --enable-neon --enable-thumb)
      ;;
    *)
      die "Unsupported ABI: ${abi}"
      ;;
  esac

  [ -x "${cc}" ] || die "Clang compiler not found: ${cc}"

  local sysroot
  sysroot="$(dirname "${toolchain_bin}")/sysroot"
  [ -d "${sysroot}" ] || die "NDK sysroot not found: ${sysroot}"

  local build_dir="${WORK_ROOT}/build-${abi}"
  local install_dir="${OUT_ROOT}/${abi}"
  rm -rf "${build_dir}" "${install_dir}"
  mkdir -p "${build_dir}" "${install_dir}"

  local extra_ldflags="-Wl,-z,max-page-size=16384 -Wl,-z,common-page-size=16384 -Wl,--gc-sections -fuse-ld=lld"
  local jobs
  jobs="$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)"

  log "Configuring FFmpeg ${FFMPEG_VERSION} (LGPL v2.1+) for ${abi} (API ${API_LEVEL})..."
  (
    cd "${build_dir}"
    "${SRC_DIR}/configure" \
      --prefix="${install_dir}" \
      --enable-cross-compile \
      --target-os=android \
      "${extra_cpu_flags[@]}" \
      --cross-prefix="${cross_prefix}" \
      --cc="${cc}" \
      --cxx="${cxx}" \
      --ar="${llvm_ar}" \
      --nm="${llvm_nm}" \
      --ranlib="${llvm_ranlib}" \
      --strip="${llvm_strip}" \
      --sysroot="${sysroot}" \
      --extra-cflags="${extra_cflags}" \
      --extra-ldflags="${extra_ldflags}" \
      --disable-gpl \
      --disable-nonfree \
      --disable-programs \
      --disable-doc \
      --disable-debug \
      --disable-avdevice \
      --disable-avfilter \
      --disable-swscale \
      --disable-network \
      --disable-everything \
      --enable-pic \
      --enable-small \
      --enable-shared \
      --disable-static \
      --enable-swresample \
      --enable-zlib \
      --enable-protocol=file,pipe,concat \
      --enable-demuxer=mov,mp4,m4a,matroska,webm,mpegts,flv,ogg,mp3,aac,flac,wav,avi,concat \
      --enable-muxer=mp4,mov,matroska,webm,ipod,mp3,adts,ogg,opus,flac,wav,mpegts \
      --enable-parser=h264,hevc,vp8,vp9,av1,aac,aac_latm,opus,vorbis,mpegaudio,flac,ac3 \
      --enable-bsf=aac_adtstoasc,h264_mp4toannexb,hevc_mp4toannexb,vp9_superframe,vp9_superframe_split,av1_metadata,extract_extradata,dump_extra,chomp,null \
      --enable-decoder=aac,aac_latm,opus,vorbis,mp3,mp3float,flac,pcm_s16le,pcm_f32le,ac3,eac3 \
      --enable-encoder=aac,flac,pcm_s16le

    log "Building FFmpeg ${FFMPEG_VERSION} for ${abi} with ${jobs} jobs (unversioned Android SONAMEs)..."
    make -j"${jobs}" \
      SLIBNAME='$(SLIBPREF)$(FULLNAME)$(SLIBSUF)' \
      SLIBNAME_WITH_VERSION='$(SLIBNAME)' \
      SLIBNAME_WITH_MAJOR='$(SLIBNAME)' \
      LIB_INSTALL_EXTRA_CMD='$$(RANLIB) "$(LIBDIR)/$(LIBNAME)"' \
      SLIB_INSTALL_NAME='$(SLIBNAME)' \
      SLIB_INSTALL_LINKS=''

    log "Installing FFmpeg ${FFMPEG_VERSION} headers and .so libs to ${install_dir}..."
    make install \
      SLIBNAME='$(SLIBPREF)$(FULLNAME)$(SLIBSUF)' \
      SLIBNAME_WITH_VERSION='$(SLIBNAME)' \
      SLIBNAME_WITH_MAJOR='$(SLIBNAME)' \
      LIB_INSTALL_EXTRA_CMD='$$(RANLIB) "$(LIBDIR)/$(LIBNAME)"' \
      SLIB_INSTALL_NAME='$(SLIBNAME)' \
      SLIB_INSTALL_LINKS=''
  )

  # Remove pkgconfig/share clutter and any stray versioned symlinks so only clean Android .so files remain.
  rm -rf "${install_dir}/lib/pkgconfig" "${install_dir}/share"
  find "${install_dir}/lib" -maxdepth 1 \( -type l -o -name '*.so.*' \) -delete

  local lib
  for lib in "${REQUIRED_LIBS[@]}"; do
    "${llvm_strip}" --strip-unneeded "${install_dir}/lib/${lib}"
    verify_so_elf "${abi}" "${install_dir}/lib/${lib}" "${lib}" "${objdump}"
  done

  log "Installed FFmpeg ${FFMPEG_VERSION} for ${abi}:"
  ls -lh "${install_dir}/lib"
}

main() {
  local ndk_path
  ndk_path="$(resolve_ndk)" || die "Android NDK r28+ not found. Set ANDROID_NDK_HOME or ANDROID_NDK_ROOT."

  local prebuilt_dir="${ndk_path}/toolchains/llvm/prebuilt"
  local host_tag
  host_tag="$(resolve_host_tag "${prebuilt_dir}")"
  local toolchain_bin="${prebuilt_dir}/${host_tag}/bin"

  local llvm_ar="${toolchain_bin}/llvm-ar"
  local llvm_nm="${toolchain_bin}/llvm-nm"
  local llvm_ranlib="${toolchain_bin}/llvm-ranlib"
  local llvm_strip="${toolchain_bin}/llvm-strip"
  local llvm_objdump="${toolchain_bin}/llvm-objdump"
  local ld_lld="${toolchain_bin}/ld.lld"

  for tool in "${llvm_ar}" "${llvm_nm}" "${llvm_ranlib}" "${llvm_strip}" "${llvm_objdump}" "${ld_lld}"; do
    [ -x "${tool}" ] || die "Required NDK LLVM tool missing: ${tool}"
  done
  command -v make >/dev/null 2>&1 || die "'make' is required to build FFmpeg."
  command -v perl >/dev/null 2>&1 || die "'perl' is required to build FFmpeg."

  if [ "${FORCE_REBUILD:-0}" != "1" ] && all_outputs_valid; then
    log "Cached FFmpeg ${FFMPEG_VERSION} artifacts found in ${OUT_ROOT}; verifying SONAME & 16 KB alignment..."
    local abi lib
    for abi in ${TARGET_ABIS}; do
      for lib in "${REQUIRED_LIBS[@]}"; do
        verify_so_elf "${abi}" "${OUT_ROOT}/${abi}/lib/${lib}" "${lib}" "${llvm_objdump}"
      done
    done
    log "All cached FFmpeg ${FFMPEG_VERSION} libraries passed verification."
    exit 0
  fi

  fetch_ffmpeg_source

  local abi
  for abi in ${TARGET_ABIS}; do
    build_abi "${abi}" "${toolchain_bin}" "${llvm_objdump}" "${llvm_strip}" "${llvm_ar}" "${llvm_nm}" "${llvm_ranlib}"
  done

  rm -rf "${WORK_ROOT}"
  log "FFmpeg ${FFMPEG_VERSION} (LGPL v2.1+, 16 KB aligned) build complete for: ${TARGET_ABIS}"
}

main "$@"
