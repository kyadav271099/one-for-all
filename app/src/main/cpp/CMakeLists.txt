cmake_minimum_required(VERSION 3.22.1)

project(oneforall_cpp VERSION 1.0.0 LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

# Force 64-bit file offsets (pwrite64 / pread64 / fallocate64 / ftruncate64 / fstat64)
# for >4 GB downloads and media muxing across both arm64-v8a and 32-bit armeabi-v7a.
add_compile_definitions(_FILE_OFFSET_BITS=64 _LARGEFILE64_SOURCE)

add_library(oneforall_cpp SHARED
    storage_allocator.cpp
    hash_engine.cpp
    tool_supervisor.cpp
    media_muxer.cpp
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

find_library(LOG_LIB log REQUIRED)
find_library(ANDROID_LIB android REQUIRED)
find_library(MEDIANDK_LIB mediandk REQUIRED)

target_link_libraries(oneforall_cpp PRIVATE
    ${LOG_LIB}
    ${ANDROID_LIB}
    ${MEDIANDK_LIB}
)
