cmake_minimum_required(VERSION 3.22.1)

project(oneforall_native VERSION 1.0.0 LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

# Force 64-bit file offsets (pwrite64 / pread64 / fallocate64 / ftruncate64 / fstat64)
# for >4 GB downloads and media muxing across both arm64-v8a and 32-bit armeabi-v7a.
add_compile_definitions(_FILE_OFFSET_BITS=64 _LARGEFILE64_SOURCE)

find_library(LOG_LIB log REQUIRED)
find_library(ANDROID_LIB android REQUIRED)
find_library(ZLIB_LIB z REQUIRED)

# ------------------------------------------------------------------------------
# liboneforall_cpp.so — POSIX storage allocator, streaming hash engine,
# native subprocess supervisor, and thin JNI bridge (NO custom ISOBMFF muxer).
# ------------------------------------------------------------------------------
add_library(oneforall_cpp SHARED
    storage_allocator.cpp
    hash_engine.cpp
    tool_supervisor.cpp
    jni_cpp_bridge.cpp
)

target_include_directories(oneforall_cpp PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}
)

target_compile_options(oneforall_cpp PRIVATE
    -std=c++20
    -O3
    -fvisibility=hidden
    -fvisibility-inlines-hidden
    -ffunction-sections
    -fdata-sections
    -flto=thin
    -fexceptions
    -fno-rtti
    -Wall
    -Wextra
)

target_link_options(oneforall_cpp PRIVATE
    -flto=thin
    -Wl,--gc-sections
    -Wl,-z,max-page-size=16384
    -Wl,-z,common-page-size=16384
    -Wl,--exclude-libs,ALL
)

target_link_libraries(oneforall_cpp PRIVATE
    ${LOG_LIB}
    ${ANDROID_LIB}
)

# ------------------------------------------------------------------------------
# liboneforall_ffmpeg.so — FFmpeg 8.1.4 (LGPL v2.1+, 16 KB aligned, unversioned
# Android SONAMEs) imported from third_party/ffmpeg/${ANDROID_ABI}.
# Built via scripts/build_ffmpeg_android.sh (and cached in CI).
# ------------------------------------------------------------------------------
set(FFMPEG_ROOT "${CMAKE_CURRENT_SOURCE_DIR}/third_party/ffmpeg/${ANDROID_ABI}")
set(FFMPEG_INCLUDE_DIR "${FFMPEG_ROOT}/include")
set(FFMPEG_LIB_DIR "${FFMPEG_ROOT}/lib")

if(EXISTS "${FFMPEG_INCLUDE_DIR}/libavformat/avformat.h"
   AND EXISTS "${FFMPEG_LIB_DIR}/libavformat.so"
   AND EXISTS "${FFMPEG_LIB_DIR}/libavcodec.so"
   AND EXISTS "${FFMPEG_LIB_DIR}/libavutil.so"
   AND EXISTS "${FFMPEG_LIB_DIR}/libswresample.so")

    add_library(avformat SHARED IMPORTED)
    set_target_properties(avformat PROPERTIES
        IMPORTED_LOCATION "${FFMPEG_LIB_DIR}/libavformat.so"
        INTERFACE_INCLUDE_DIRECTORIES "${FFMPEG_INCLUDE_DIR}"
    )

    add_library(avcodec SHARED IMPORTED)
    set_target_properties(avcodec PROPERTIES
        IMPORTED_LOCATION "${FFMPEG_LIB_DIR}/libavcodec.so"
        INTERFACE_INCLUDE_DIRECTORIES "${FFMPEG_INCLUDE_DIR}"
    )

    add_library(avutil SHARED IMPORTED)
    set_target_properties(avutil PROPERTIES
        IMPORTED_LOCATION "${FFMPEG_LIB_DIR}/libavutil.so"
        INTERFACE_INCLUDE_DIRECTORIES "${FFMPEG_INCLUDE_DIR}"
    )

    add_library(swresample SHARED IMPORTED)
    set_target_properties(swresample PROPERTIES
        IMPORTED_LOCATION "${FFMPEG_LIB_DIR}/libswresample.so"
        INTERFACE_INCLUDE_DIRECTORIES "${FFMPEG_INCLUDE_DIR}"
    )

    add_library(oneforall_ffmpeg SHARED
        ffmpeg_engine.cpp
    )

    target_include_directories(oneforall_ffmpeg PRIVATE
        ${CMAKE_CURRENT_SOURCE_DIR}
        ${FFMPEG_INCLUDE_DIR}
    )

    target_compile_options(oneforall_ffmpeg PRIVATE
        -std=c++20
        -O3
        -flto
        -fvisibility=hidden
        -fvisibility-inlines-hidden
        -ffunction-sections
        -fdata-sections
        -fexceptions
        -fno-rtti
        -Wall
        -Wextra
    )

    target_link_options(oneforall_ffmpeg PRIVATE
        -flto
        -Wl,--gc-sections
        -Wl,-z,max-page-size=16384
        -Wl,-z,common-page-size=16384
        -Wl,--exclude-libs,ALL
    )

    target_link_libraries(oneforall_ffmpeg PRIVATE
        avformat
        avcodec
        avutil
        swresample
        ${LOG_LIB}
        ${ZLIB_LIB}
    )
else()
    message(WARNING
        "FFmpeg 8.1.4 prebuilts missing for ABI '${ANDROID_ABI}' under ${FFMPEG_ROOT}. "
        "Skipping liboneforall_ffmpeg target. Run 'bash scripts/build_ffmpeg_android.sh' to build FFmpeg 8.1.4."
    )
endif()
