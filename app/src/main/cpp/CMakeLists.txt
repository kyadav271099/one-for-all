cmake_minimum_required(VERSION 3.22.1)

project(oneforall_cpp VERSION 1.0.0 LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

# Force 64-bit file offsets (pwrite64 / pread64 / fallocate64 / ftruncate64 / fstat64)
# for >4 GB downloads across both arm64-v8a and 32-bit armeabi-v7a.
add_compile_definitions(_FILE_OFFSET_BITS=64 _LARGEFILE64_SOURCE)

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
    -O3
    -fvisibility=hidden
    -fvisibility-inlines-hidden
    -flto
    -fexceptions
    -fno-rtti
    -ffunction-sections
    -fdata-sections
    -Wall
    -Wextra
)

target_link_options(oneforall_cpp PRIVATE
    -flto
    -Wl,--gc-sections
    -Wl,-z,max-page-size=16384
    -Wl,-z,common-page-size=16384
)

find_library(LOG_LIB log REQUIRED)
find_library(ANDROID_LIB android REQUIRED)

target_link_libraries(oneforall_cpp PRIVATE
    ${LOG_LIB}
    ${ANDROID_LIB}
)
