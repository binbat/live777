cmake_minimum_required(VERSION 3.15)
# C is needed for the cedar-v2 log stub (cedarc_log_stub.c); all other sources
# are C++.
project(native-pipeline VERSION 1.0.0 LANGUAGES C CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

# --- Explicit backend / capture / encoder options ---
# These are set by liveion/build.rs via cmake_config.define().
# They MUST NOT be inferred from TARGET or system architecture.

option(ENABLE_BACKEND_PI "Enable Raspberry Pi backend" OFF)
option(ENABLE_BACKEND_RDK_X5 "Enable RDK X5 backend" OFF)
option(ENABLE_BACKEND_SUNXI "Enable Allwinner sunxi VIN backend (AWIspApi ISP hooks)" OFF)

option(ENABLE_CAPTURE_LIBCAMERA "Enable libcamera capture backend" OFF)
option(ENABLE_CAPTURE_V4L2 "Enable V4L2 capture backend" OFF)
option(ENABLE_CAPTURE_MOCK "Enable mock (synthetic) capture backend" OFF)
option(ENABLE_CAPTURE_V861 "Enable Allwinner V861 (sun252iw1) libisp capture backend" OFF)

option(ENABLE_ENCODER_V4L2_M2M "Enable V4L2 M2M encoder backend" OFF)
option(ENABLE_ENCODER_RDK_X5 "Enable RDK X5 encoder backend" OFF)
option(ENABLE_ENCODER_RKMPP "Enable Rockchip MPP encoder backend" OFF)
option(ENABLE_ENCODER_CEDAR "Enable Allwinner cedar VE encoder backend" OFF)
option(BUILD_NATIVE_PIPELINE_TESTS "Build native-pipeline unit tests" OFF)
# --- Collect sources based on enabled options ---

set(SOURCES "")

if(ENABLE_CAPTURE_LIBCAMERA)
    message(STATUS "native-pipeline: libcamera capture enabled")
    list(APPEND SOURCES camera.cpp)
endif()

# V4L2 capture: RDK and generic paths are mutually exclusive — they define
# the same V4L2CaptureImpl class and C ABI symbols.
if(ENABLE_CAPTURE_V4L2)
  if(ENABLE_BACKEND_RDK_X5)
    list(APPEND SOURCES v4l2_capture_rdk.cpp)
    message(STATUS "native-pipeline: RDK X5 V4L2 capture enabled")
  else()
    list(APPEND SOURCES v4l2_capture.cpp)
    message(STATUS "native-pipeline: generic V4L2 capture enabled")
  endif()
endif()

if(ENABLE_CAPTURE_MOCK)
    message(STATUS "native-pipeline: mock (synthetic) capture enabled")
    list(APPEND SOURCES mock_capture.cpp)
endif()

# V861 capture is a self-contained backend on the Tina libisp (static musl
# archives in the sunxi sysroot); it does NOT use the generic v4l2_capture
# path or the A733 dlopen'd AWIspApi hooks.
if(ENABLE_CAPTURE_V861)
    message(STATUS "native-pipeline: Allwinner V861 libisp capture enabled")
    list(APPEND SOURCES v861_capture.cpp)
endif()

if(ENABLE_ENCODER_V4L2_M2M)
    message(STATUS "native-pipeline: V4L2 M2M encoder enabled")
    list(APPEND SOURCES encoder.cpp)
endif()

if(ENABLE_ENCODER_RDK_X5)
    message(STATUS "native-pipeline: RDK X5 encoder enabled")
    list(APPEND SOURCES encoder_rdk.cpp)
endif()

if(ENABLE_ENCODER_RKMPP)
    message(STATUS "native-pipeline: Rockchip MPP encoder enabled")
    list(APPEND SOURCES encoder_rkmpp.cpp)
endif()

if(ENABLE_ENCODER_CEDAR)
    # cedar comes in two API generations, selected by sniffing the sysroot's
    # vencoder.h for the v2 entry point:
    #   v1 (A733/sun60iw2, aarch64): synchronous VideoEncCreate /
    #     VideoEncodeOneFrame, SDK ships shared libraries.
    #   v2 (V861/sun252iw1, riscv32): asynchronous queue API (VencCreate /
    #     VencQueueInputBuf / VencDequeueOutputBuf + InputBufferDone
    #     callback), SDK ships static archives only.
    set(CEDAR_API_V2 OFF)
    if(DEFINED SUNXI_SYSROOT AND EXISTS "${SUNXI_SYSROOT}/include/vencoder.h")
        file(READ "${SUNXI_SYSROOT}/include/vencoder.h" _cedar_vencoder_h)
        if(_cedar_vencoder_h MATCHES "VencCreate\\(")
            set(CEDAR_API_V2 ON)
        endif()
    endif()
    if(CEDAR_API_V2)
        message(STATUS "native-pipeline: Allwinner cedar VE encoder enabled (V861/sun252iw1 v2 queue API)")
        # cedarc_log_stub.c provides log_printf, referenced by the prebuilt
        # static cedar archives (Allwinner liblog) but provided by nothing in
        # a fully static musl link.
        list(APPEND SOURCES encoder_cedar_v2.cpp cedarc_log_stub.c)
    else()
        message(STATUS "native-pipeline: Allwinner cedar VE encoder enabled (A733/sun60iw2 v1 API)")
        list(APPEND SOURCES encoder_cedar.cpp)
    endif()
endif()

# Allwinner VIN ISP hooks (AWIspApi lifecycle around STREAMON/STREAMOFF).
# Compiled into the shared V4L2CaptureImpl for the sunxi backend only.
if(ENABLE_BACKEND_SUNXI)
    message(STATUS "native-pipeline: Allwinner sunxi ISP controller enabled")
    list(APPEND SOURCES sunxi_isp.cpp)
endif()

if(ENABLE_BACKEND_PI)
    message(STATUS "native-pipeline: Raspberry Pi backend enabled")
endif()

if(ENABLE_BACKEND_RDK_X5)
    message(STATUS "native-pipeline: RDK X5 backend enabled")
    add_definitions(-DPLATFORM_RDK)
endif()

if(ENABLE_BACKEND_SUNXI)
    message(STATUS "native-pipeline: Allwinner sunxi VIN backend enabled")
    add_definitions(-DPLATFORM_SUNXI)
endif()

# SourcePipeline (platform-neutral, always built)
list(APPEND SOURCES src/pipeline/source_pipeline.cpp src/pipeline/backend_factory.cpp)

# --- Static library ---
add_library(native-pipeline STATIC ${SOURCES})

# Feature compile definitions for conditional compilation in backend_factory.cpp
if(ENABLE_CAPTURE_LIBCAMERA)
    target_compile_definitions(native-pipeline PRIVATE ENABLE_CAPTURE_LIBCAMERA=1)
endif()
if(ENABLE_CAPTURE_V4L2)
    target_compile_definitions(native-pipeline PRIVATE ENABLE_CAPTURE_V4L2=1)
endif()
if(ENABLE_CAPTURE_MOCK)
    target_compile_definitions(native-pipeline PRIVATE ENABLE_CAPTURE_MOCK=1)
endif()
if(ENABLE_CAPTURE_V861)
    target_compile_definitions(native-pipeline PRIVATE ENABLE_CAPTURE_V861=1)
endif()
if(ENABLE_BACKEND_RDK_X5)
    target_compile_definitions(native-pipeline PRIVATE ENABLE_BACKEND_RDK_X5=1)
endif()
if(ENABLE_ENCODER_V4L2_M2M)
    target_compile_definitions(native-pipeline PRIVATE ENABLE_ENCODER_V4L2_M2M=1)
endif()
if(ENABLE_ENCODER_RDK_X5)
    target_compile_definitions(native-pipeline PRIVATE ENABLE_ENCODER_RDK_X5=1)
endif()
if(ENABLE_ENCODER_RKMPP)
    target_compile_definitions(native-pipeline PRIVATE ENABLE_ENCODER_RKMPP=1)
endif()
if(ENABLE_ENCODER_CEDAR)
    target_compile_definitions(native-pipeline PRIVATE ENABLE_ENCODER_CEDAR=1)
endif()
if(ENABLE_BACKEND_SUNXI)
    target_compile_definitions(native-pipeline PRIVATE ENABLE_BACKEND_SUNXI=1)
endif()

target_include_directories(native-pipeline PRIVATE ${CMAKE_CURRENT_SOURCE_DIR})

# Rockchip MPP — use find_library/find_path (works without pkg-config cross-compilation)
if(ENABLE_ENCODER_RKMPP)
    if(DEFINED RKMPP_SYSROOT)
        set(ROCKCHIP_MPP_SEARCH_PATHS
            ${RKMPP_SYSROOT}/usr/lib/aarch64-linux-gnu
            ${RKMPP_SYSROOT}/usr/lib
        )
        set(ROCKCHIP_MPP_INCLUDE_SEARCH_PATHS
            ${RKMPP_SYSROOT}/usr/include
        )
    else()
        set(ROCKCHIP_MPP_SEARCH_PATHS
            /usr/lib/aarch64-linux-gnu
            /usr/lib
        )
        set(ROCKCHIP_MPP_INCLUDE_SEARCH_PATHS
            /usr/include
        )
    endif()
    find_library(ROCKCHIP_MPP_LIB
        NAMES rockchip_mpp
        PATHS ${ROCKCHIP_MPP_SEARCH_PATHS}
        NO_DEFAULT_PATH
    )
    find_path(ROCKCHIP_MPP_INCLUDE_DIR
        NAMES rockchip/rk_mpi.h
        PATHS ${ROCKCHIP_MPP_INCLUDE_SEARCH_PATHS}
        NO_DEFAULT_PATH
    )
    if(NOT ROCKCHIP_MPP_LIB OR NOT ROCKCHIP_MPP_INCLUDE_DIR)
        message(FATAL_ERROR "Rockchip MPP not found. Set RKMPP_SYSROOT to the sysroot.")
    endif()
    target_include_directories(native-pipeline PRIVATE ${ROCKCHIP_MPP_INCLUDE_DIR})
endif()

# Platform-specific include dirs
if(ENABLE_CAPTURE_LIBCAMERA)
    find_package(PkgConfig REQUIRED)
    pkg_check_modules(LIBCAMERA REQUIRED libcamera)
    target_include_directories(native-pipeline PRIVATE ${LIBCAMERA_INCLUDE_DIRS})
endif()

if(ENABLE_BACKEND_RDK_X5)
    if(DEFINED RDK_SYSROOT)
        target_include_directories(native-pipeline PRIVATE ${RDK_SYSROOT}/usr/hobot/include)
    else()
        target_include_directories(native-pipeline PRIVATE /usr/hobot/include)
    endif()
endif()

# Allwinner sunxi (A733): cedar VE + AWIspApi SDK headers/libs.
# The SDK ships as a flat sysroot: {SUNXI_SYSROOT}/include + {SUNXI_SYSROOT}/lib.
# When the cedar SDK headers are present, encoder_cedar.cpp compiles its real
# libvencoder implementation (SUNXI_HAS_CEDAR_SDK). Without them it falls back
# to a self-contained stub, so the skeleton builds on any Linux host.
if(ENABLE_BACKEND_SUNXI OR ENABLE_ENCODER_CEDAR)
    if(DEFINED SUNXI_SYSROOT)
        target_include_directories(native-pipeline PRIVATE ${SUNXI_SYSROOT}/include)
    endif()
endif()

if(ENABLE_ENCODER_CEDAR AND DEFINED SUNXI_SYSROOT)
    # Prefer a plain EXISTS check over find_path(): the latter caches its result
    # in CMakeCache.txt, and under `cross` the cache can be reused from a host
    # configure pass where the in-container /opt/sunxi-sysroot was not visible,
    # leaving a stale -NOTFOUND and silently compiling the cedar stub.
    set(CEDAR_VENCODER_HEADER "${SUNXI_SYSROOT}/include/vencoder.h")
    if(EXISTS "${CEDAR_VENCODER_HEADER}")
        message(STATUS "native-pipeline: cedar VE SDK found at ${SUNXI_SYSROOT}")
        target_compile_definitions(native-pipeline PRIVATE SUNXI_HAS_CEDAR_SDK=1)
        set(CEDAR_VENCODER_INCLUDE_DIR "${SUNXI_SYSROOT}/include")
    else()
        message(WARNING "SUNXI_SYSROOT set but ${CEDAR_VENCODER_HEADER} not found; "
                        "cedar encoder will be a stub. Check the sysroot include/ dir.")
    endif()
endif()

# Native on-device build without SUNXI_SYSROOT: the cedar SDK is installed
# system-wide (headers in /usr/include, libraries in /usr/lib/<triplet>), so
# the compiler finds them without extra flags. The stub warning below stays
# STATUS (not WARNING) deliberately: a plain host `cargo check` on a non-sunxi
# machine legitimately exercises this path.
if(ENABLE_ENCODER_CEDAR AND NOT DEFINED SUNXI_SYSROOT)
    if(EXISTS "/usr/include/vencoder.h")
        message(STATUS "native-pipeline: cedar VE SDK found in system paths (native build)")
        target_compile_definitions(native-pipeline PRIVATE SUNXI_HAS_CEDAR_SDK=1)
        set(CEDAR_SYSTEM_SDK ON)
    else()
        message(STATUS "native-pipeline: cedar SDK headers not found "
                       "(no SUNXI_SYSROOT, no /usr/include/vencoder.h); building stub")
    endif()
endif()

# --- Link libraries ---
target_link_libraries(native-pipeline PRIVATE pthread)

# sunxi_isp.cpp resolves CreateAWIspApi/DestroyAWIspApi via dlopen/dlsym.
if(ENABLE_BACKEND_SUNXI)
    target_link_libraries(native-pipeline PRIVATE ${CMAKE_DL_LIBS})
endif()

if(ENABLE_CAPTURE_LIBCAMERA)
    target_link_libraries(native-pipeline PRIVATE ${LIBCAMERA_LIBRARIES})
endif()

if(ENABLE_BACKEND_RDK_X5)
    if(DEFINED RDK_SYSROOT)
        target_link_directories(native-pipeline PRIVATE ${RDK_SYSROOT}/usr/hobot/lib)
    else()
        target_link_directories(native-pipeline PRIVATE /usr/hobot/lib)
    endif()
    target_link_libraries(native-pipeline PRIVATE multimedia hbmem vpf)
endif()

if(ENABLE_ENCODER_RKMPP)
    target_link_libraries(native-pipeline PRIVATE ${ROCKCHIP_MPP_LIB})
endif()

# Allwinner cedar VE encoder: link the SDK libraries when the real
# implementation is compiled. The final Rust binary link is driven by
# livehal/build.rs (rustc-link-lib/search); this keeps CMake-side link metadata
# consistent for tests/tools that link libnative-pipeline.a directly.
if(ENABLE_ENCODER_CEDAR AND CEDAR_VENCODER_INCLUDE_DIR)
    if(CEDAR_API_V2)
        # The V861 SDK ships prebuilt STATIC archives (no .so) with circular
        # cross-references (libvenc_h264 <-> libvenc_common), which defeat GNU
        # ld's one-pass scan across separate .a files.  Merge the whole set
        # into a single archive: within one archive ld re-scans the index to a
        # fixpoint, so intra-SDK circularity resolves without --start-group
        # (which cargo cannot emit from a dependency build script anyway).
        # The merged archive lands in the cmake build dir; build.rs adds that
        # dir to rustc's search path and links it by name.
        set(CEDAR_V2_LIBS
            vencoder venc_base venc_common venc_h264 venc_h265
            VE MemAdapter cdc_base gdc expat scaledown)
        set(CEDAR_MERGED_ARCHIVE "${CMAKE_BINARY_DIR}/libcedar_v861_merged.a")
        set(CEDAR_MERGE_SCRIPT "${CMAKE_BINARY_DIR}/merge_cedar_v861.cmake")
        set(_merge "file(REMOVE_RECURSE \"${CMAKE_BINARY_DIR}/cedar_v861_objs\")\n")
        foreach(cedar_lib ${CEDAR_V2_LIBS})
            string(APPEND _merge "
set(_sub \"${CMAKE_BINARY_DIR}/cedar_v861_objs/${cedar_lib}\")
file(MAKE_DIRECTORY \"\${_sub}\")
execute_process(COMMAND \"${CMAKE_AR}\" x \"${SUNXI_SYSROOT}/lib/lib${cedar_lib}.a\"
    WORKING_DIRECTORY \"\${_sub}\" RESULT_VARIABLE _rc)
if(NOT _rc EQUAL 0)
    message(FATAL_ERROR \"ar x failed for lib${cedar_lib}.a\")
endif()
file(GLOB _sub_objs \"\${_sub}/*.o\")
list(APPEND _objs \${_sub_objs})
")
        endforeach()
        string(APPEND _merge "
file(REMOVE \"${CEDAR_MERGED_ARCHIVE}\")
execute_process(COMMAND \"${CMAKE_AR}\" qc \"${CEDAR_MERGED_ARCHIVE}\" \${_objs}
    RESULT_VARIABLE _rc)
if(NOT _rc EQUAL 0)
    message(FATAL_ERROR \"ar qc failed for the merged cedar archive\")
endif()
execute_process(COMMAND \"${CMAKE_RANLIB}\" \"${CEDAR_MERGED_ARCHIVE}\"
    RESULT_VARIABLE _rc)
if(NOT _rc EQUAL 0)
    message(FATAL_ERROR \"ranlib failed for the merged cedar archive\")
endif()
")
        file(WRITE "${CEDAR_MERGE_SCRIPT}" "${_merge}")
        set(_cedar_v2_lib_paths "")
        foreach(cedar_lib ${CEDAR_V2_LIBS})
            list(APPEND _cedar_v2_lib_paths "${SUNXI_SYSROOT}/lib/lib${cedar_lib}.a")
        endforeach()
        add_custom_command(
            OUTPUT "${CEDAR_MERGED_ARCHIVE}"
            COMMAND "${CMAKE_COMMAND}" -P "${CEDAR_MERGE_SCRIPT}"
            DEPENDS ${_cedar_v2_lib_paths}
            COMMENT "Merging V861 cedar static SDK into libcedar_v861_merged.a"
            VERBATIM)
        add_custom_target(cedar-v861-merged ALL DEPENDS "${CEDAR_MERGED_ARCHIVE}")
        add_dependencies(native-pipeline cedar-v861-merged)
        target_link_libraries(native-pipeline PRIVATE "${CEDAR_MERGED_ARCHIVE}")
        message(STATUS "native-pipeline: cedar v2 static SDK merge: ${CEDAR_MERGED_ARCHIVE}")
        if(NOT EXISTS "${SUNXI_SYSROOT}/lib/libvencoder.a.prebuilt")
            message(WARNING
                "SUNXI_SYSROOT/lib/libvencoder.a appears to be the unpatched "
                "prebuilt archive (128 KiB musl thread stack risks SIGSEGV under load). "
                "Run native-pipeline/v861/build-vencoder-sysroot.sh to patch and rebuild it.")
        endif()
    else()
        # SUNXI_SYSROOT is a flat sysroot ({root}/lib/lib<name>.so). CMake does not
        # support nested ${} expansion, so reference the absolute .so paths and
        # avoid find_library cache bookkeeping entirely.
        foreach(cedar_lib vencoder venc_codec cdc_base venc_base VE MemAdapter)
            set(_cedar_lib_path "${SUNXI_SYSROOT}/lib/lib${cedar_lib}.so")
            if(EXISTS ${_cedar_lib_path})
                target_link_libraries(native-pipeline PRIVATE ${_cedar_lib_path})
            endif()
        endforeach()
    endif()
endif()

# System-installed SDK (native on-device build): link by name, the loader
# path already covers the multiarch lib dir.
if(ENABLE_ENCODER_CEDAR AND CEDAR_SYSTEM_SDK)
    target_link_libraries(native-pipeline PRIVATE
        vencoder venc_codec cdc_base venc_base VE MemAdapter)
endif()

# Allwinner V861 libisp capture: headers and static musl archives come from
# the flat sunxi sysroot, populated by v861/build-libisp-sysroot.sh:
#   {SUNXI_SYSROOT}/include/AWIspApi.h + include/libisp/**
#   {SUNXI_SYSROOT}/lib/libisp_v861.a (SDK sources) + lib/libisp_<algo>.a
# The archives carry the same circular cross-references as the cedar SDK, so
# merge them into a single libisp_v861_merged.a (see the cedar merge above
# for why one archive beats --start-group here).
if(ENABLE_CAPTURE_V861)
    if(NOT DEFINED SUNXI_SYSROOT OR NOT EXISTS "${SUNXI_SYSROOT}/lib/libisp_v861.a")
        message(FATAL_ERROR
            "ENABLE_CAPTURE_V861 needs the V861 libisp sysroot. "
            "Run native-pipeline/v861/build-libisp-sysroot.sh <tina-sdk> <xuantie-tc> "
            "<sysroot> and point SUNXI_SYSROOT at <sysroot>.")
    endif()
    target_include_directories(native-pipeline PRIVATE
        ${SUNXI_SYSROOT}/include
        ${SUNXI_SYSROOT}/include/libisp/include
        ${SUNXI_SYSROOT}/include/libisp/include/V4l2Camera)
    set(ISP_V861_LIBS
        isp_v861 isp_ae isp_af isp_afs isp_awb isp_base
        isp_gtm isp_iso isp_md isp_pltm isp_rolloff)
    set(ISP_MERGED_ARCHIVE "${CMAKE_BINARY_DIR}/libisp_v861_merged.a")
    set(ISP_MERGE_SCRIPT "${CMAKE_BINARY_DIR}/merge_isp_v861.cmake")
    set(_merge "file(REMOVE_RECURSE \"${CMAKE_BINARY_DIR}/isp_v861_objs\")\n")
    foreach(isp_lib ${ISP_V861_LIBS})
        string(APPEND _merge "
set(_sub \"${CMAKE_BINARY_DIR}/isp_v861_objs/${isp_lib}\")
file(MAKE_DIRECTORY \"\${_sub}\")
execute_process(COMMAND \"${CMAKE_AR}\" x \"${SUNXI_SYSROOT}/lib/lib${isp_lib}.a\"
    WORKING_DIRECTORY \"\${_sub}\" RESULT_VARIABLE _rc)
if(NOT _rc EQUAL 0)
    message(FATAL_ERROR \"ar x failed for lib${isp_lib}.a\")
endif()
file(GLOB _sub_objs \"\${_sub}/*.o\")
list(APPEND _objs \${_sub_objs})
")
    endforeach()
    string(APPEND _merge "
file(REMOVE \"${ISP_MERGED_ARCHIVE}\")
execute_process(COMMAND \"${CMAKE_AR}\" qc \"${ISP_MERGED_ARCHIVE}\" \${_objs}
    RESULT_VARIABLE _rc)
if(NOT _rc EQUAL 0)
    message(FATAL_ERROR \"ar qc failed for the merged isp archive\")
endif()
execute_process(COMMAND \"${CMAKE_RANLIB}\" \"${ISP_MERGED_ARCHIVE}\"
    RESULT_VARIABLE _rc)
if(NOT _rc EQUAL 0)
    message(FATAL_ERROR \"ranlib failed for the merged isp archive\")
endif()
")
    file(WRITE "${ISP_MERGE_SCRIPT}" "${_merge}")
    set(_isp_v861_lib_paths "")
    foreach(isp_lib ${ISP_V861_LIBS})
        list(APPEND _isp_v861_lib_paths "${SUNXI_SYSROOT}/lib/lib${isp_lib}.a")
    endforeach()
    add_custom_command(
        OUTPUT "${ISP_MERGED_ARCHIVE}"
        COMMAND "${CMAKE_COMMAND}" -P "${ISP_MERGE_SCRIPT}"
        DEPENDS ${_isp_v861_lib_paths}
        COMMENT "Merging V861 libisp static SDK into libisp_v861_merged.a"
        VERBATIM)
    add_custom_target(isp-v861-merged ALL DEPENDS "${ISP_MERGED_ARCHIVE}")
    add_dependencies(native-pipeline isp-v861-merged)
    target_link_libraries(native-pipeline PRIVATE "${ISP_MERGED_ARCHIVE}")
    message(STATUS "native-pipeline: V861 libisp static merge: ${ISP_MERGED_ARCHIVE}")
endif()


# --- Compile options ---
target_compile_options(native-pipeline PRIVATE -Wall -Wextra)

if(ENABLE_CAPTURE_LIBCAMERA)
    target_compile_options(native-pipeline PRIVATE ${LIBCAMERA_CFLAGS_OTHER})
endif()

# --- Install ---
install(TARGETS native-pipeline
    ARCHIVE DESTINATION lib
    LIBRARY DESTINATION lib
)

if(BUILD_NATIVE_PIPELINE_TESTS)
    enable_testing()
    add_executable(v4l2-m2m-format-test tests/v4l2_m2m_format_test.cpp)
    target_include_directories(v4l2-m2m-format-test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR})
    add_test(NAME v4l2-m2m-format-test COMMAND v4l2-m2m-format-test)
    add_executable(v4l2-m2m-dmabuf-test tests/v4l2_m2m_dmabuf_test.cpp)
    target_include_directories(v4l2-m2m-dmabuf-test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR})
    add_test(NAME v4l2-m2m-dmabuf-test COMMAND v4l2-m2m-dmabuf-test)
    add_executable(v4l2-integrity-test tests/v4l2_integrity_test.cpp)
    target_include_directories(v4l2-integrity-test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR})
    add_test(NAME v4l2-integrity-test COMMAND v4l2-integrity-test)
    add_executable(encoder-stall-test tests/encoder_stall_test.cpp)
    target_include_directories(encoder-stall-test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR})
    add_test(NAME encoder-stall-test COMMAND encoder-stall-test)
endif()
