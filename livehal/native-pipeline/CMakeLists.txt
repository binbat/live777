cmake_minimum_required(VERSION 3.15)
# C is needed for the cedar_mpp log stub (cedarc_log_stub.c); all other sources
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
option(ENABLE_CAPTURE_ISP_MPP "Enable Allwinner isp-mpp (libisp) capture backend" OFF)
option(ENABLE_CAPTURE_AXERA "Enable Axera MSP MIPI VIN/IVPS capture backend" OFF)

option(ENABLE_ENCODER_V4L2_M2M "Enable V4L2 M2M encoder backend" OFF)
option(ENABLE_ENCODER_RDK_X5 "Enable RDK X5 encoder backend" OFF)
option(ENABLE_ENCODER_RKMPP "Enable Rockchip MPP encoder backend" OFF)
option(ENABLE_ENCODER_CEDAR "Enable Allwinner cedar VE encoder backend" OFF)
option(ENABLE_ENCODER_AXERA "Enable Axera MSP VENC encoder backend" OFF)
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

# isp-mpp capture is a self-contained backend on the Tina libisp (static musl
# archives in the sunxi sysroot); it does NOT use the generic v4l2_capture
# path or the A733 dlopen'd AWIspApi hooks.
if(ENABLE_CAPTURE_ISP_MPP)
    message(STATUS "native-pipeline: Allwinner isp-mpp (libisp) capture enabled")
    list(APPEND SOURCES isp_mpp_capture.cpp)
endif()

if(ENABLE_CAPTURE_AXERA)
    message(STATUS "native-pipeline: Axera MSP capture enabled")
    list(APPEND SOURCES axera_capture.cpp)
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
    # cedar comes in two API implementations, selected by sniffing vencoder.h
    # for the libcedarc_mpp entry point (architecture-independent):
    #   libcedarc (e.g. A733/sun60iw2): synchronous VideoEncCreate /
    #     VideoEncodeOneFrame, SDK ships shared libraries.
    #   libcedarc_mpp (e.g. V861/sun252iw1): asynchronous queue API
    #     (VencCreate / VencQueueInputBuf / VencDequeueOutputBuf +
    #     InputBufferDone callback), SDK ships static archives only.
    set(CEDAR_MPP OFF)
    set(_cedar_sniff_header "")
    if(DEFINED SUNXI_SYSROOT AND EXISTS "${SUNXI_SYSROOT}/include/vencoder.h")
        set(_cedar_sniff_header "${SUNXI_SYSROOT}/include/vencoder.h")
    elseif(NOT DEFINED SUNXI_SYSROOT AND EXISTS "/usr/include/vencoder.h")
        set(_cedar_sniff_header "/usr/include/vencoder.h")
    endif()
    if(_cedar_sniff_header)
        file(READ "${_cedar_sniff_header}" _cedar_vencoder_h)
        if(_cedar_vencoder_h MATCHES "VencCreate\\(")
            set(CEDAR_MPP ON)
        endif()
    endif()
    if(CEDAR_MPP)
        message(STATUS "native-pipeline: Allwinner cedar VE encoder enabled (libcedarc_mpp API)")
        # cedarc_log_stub.c provides log_printf, referenced by the prebuilt
        # static cedar archives (Allwinner liblog) but provided by nothing in
        # a fully static musl link.
        list(APPEND SOURCES encoder_cedar_mpp.cpp cedarc_log_stub.c)
    else()
        message(STATUS "native-pipeline: Allwinner cedar VE encoder enabled (libcedarc API)")
        list(APPEND SOURCES encoder_cedar.cpp)
    endif()
endif()

if(ENABLE_ENCODER_AXERA)
    message(STATUS "native-pipeline: Axera MSP VENC encoder enabled")
    list(APPEND SOURCES encoder_axera.cpp)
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
if(ENABLE_CAPTURE_ISP_MPP)
    target_compile_definitions(native-pipeline PRIVATE ENABLE_CAPTURE_ISP_MPP=1)
endif()
if(ENABLE_CAPTURE_AXERA)
    target_compile_definitions(native-pipeline PRIVATE ENABLE_CAPTURE_AXERA=1)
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
if(ENABLE_ENCODER_AXERA)
    target_compile_definitions(native-pipeline PRIVATE ENABLE_ENCODER_AXERA=1)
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
# When the cedar SDK headers AND matching libraries are present, encoder_cedar*.cpp
# compiles its real libvencoder implementation (SUNXI_HAS_CEDAR_SDK). Without them
# it falls back to a self-contained stub, so the skeleton builds on any Linux host.
if(ENABLE_BACKEND_SUNXI OR ENABLE_ENCODER_CEDAR)
    if(DEFINED SUNXI_SYSROOT)
        target_include_directories(native-pipeline PRIVATE ${SUNXI_SYSROOT}/include)
    endif()
endif()

set(CEDAR_MPP_LIBS
    vencoder venc_base venc_common venc_h264 venc_h265
    VE MemAdapter cdc_base gdc expat scaledown)
set(CEDAR_SHARED_LIBS
    vencoder venc_codec cdc_base venc_base VE MemAdapter)
set(ISP_MPP_ALGO_LIBS
    isp_ae isp_af isp_afs isp_awb isp_base
    isp_gtm isp_iso isp_md isp_pltm isp_rolloff)

set(CEDAR_MPP_SDK_READY OFF)
set(CEDAR_SHARED_SDK_READY OFF)
set(CEDAR_SYSTEM_SDK OFF)

if(ENABLE_ENCODER_CEDAR AND DEFINED SUNXI_SYSROOT)
    # Prefer a plain EXISTS check over find_path(): the latter caches its result
    # in CMakeCache.txt, and under `cross` the cache can be reused from a host
    # configure pass where the in-container /opt/sunxi-sysroot was not visible,
    # leaving a stale -NOTFOUND and silently compiling the cedar stub.
    set(CEDAR_VENCODER_HEADER "${SUNXI_SYSROOT}/include/vencoder.h")
    if(EXISTS "${CEDAR_VENCODER_HEADER}")
        if(CEDAR_MPP)
            set(_missing_cedar_libs "")
            foreach(cedar_lib ${CEDAR_MPP_LIBS})
                if(NOT EXISTS "${SUNXI_SYSROOT}/lib/lib${cedar_lib}.a")
                    list(APPEND _missing_cedar_libs "lib${cedar_lib}.a")
                endif()
            endforeach()
            if(_missing_cedar_libs)
                message(WARNING
                    "SUNXI_SYSROOT has libcedarc_mpp vencoder.h but missing static "
                    "archive(s): ${_missing_cedar_libs}; building cedar-mpp stub.")
            else()
                message(STATUS "native-pipeline: cedar VE SDK (libcedarc_mpp) found at ${SUNXI_SYSROOT}")
                target_compile_definitions(native-pipeline PRIVATE SUNXI_HAS_CEDAR_SDK=1)
                set(CEDAR_MPP_SDK_READY ON)
            endif()
        else()
            set(_missing_cedar_libs "")
            foreach(cedar_lib ${CEDAR_SHARED_LIBS})
                if(NOT EXISTS "${SUNXI_SYSROOT}/lib/lib${cedar_lib}.so")
                    list(APPEND _missing_cedar_libs "lib${cedar_lib}.so")
                endif()
            endforeach()
            if(_missing_cedar_libs)
                message(WARNING
                    "SUNXI_SYSROOT has libcedarc vencoder.h but missing shared "
                    "library(ies): ${_missing_cedar_libs}; building cedar stub.")
            else()
                message(STATUS "native-pipeline: cedar VE SDK (libcedarc) found at ${SUNXI_SYSROOT}")
                target_compile_definitions(native-pipeline PRIVATE SUNXI_HAS_CEDAR_SDK=1)
                set(CEDAR_SHARED_SDK_READY ON)
            endif()
        endif()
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
        if(CEDAR_MPP)
            message(WARNING
                "/usr/include/vencoder.h uses libcedarc_mpp static API, which "
                "requires SUNXI_SYSROOT; building cedar-mpp stub.")
        else()
            message(STATUS "native-pipeline: cedar VE SDK found in system paths (native build)")
            target_compile_definitions(native-pipeline PRIVATE SUNXI_HAS_CEDAR_SDK=1)
            set(CEDAR_SYSTEM_SDK ON)
        endif()
    else()
        message(STATUS "native-pipeline: cedar SDK headers not found "
                       "(no SUNXI_SYSROOT, no /usr/include/vencoder.h); building stub")
    endif()
endif()

# Axera MSP VENC (AX620Q / AX620E / AX630C / AX650N): flat sysroot
# {AXERA_SYSROOT}/include + {AXERA_SYSROOT}/lib. When the SDK headers and core
# libraries (libax_venc.so + libax_sys.so) are present, encoder_axera.cpp
# compiles the real AX_VENC implementation (AXERA_HAS_VENC_SDK). Otherwise it
# falls back to a host-compilable stub.
set(AXERA_VENC_REQUIRED_LIBS ax_venc ax_sys)
set(AXERA_VENC_OPTIONAL_LIBS ax_ivps ax_proton ax_engine ax_interpreter)
set(AXERA_CAPTURE_REQUIRED_LIBS ax_proton ax_mipi ax_ivps ax_ae ax_awb ax_sys)
set(AXERA_CAPTURE_OPTIONAL_LIBS ax_af ax_engine ax_interpreter)
set(AXERA_VENC_SDK_READY OFF)
set(AXERA_CAPTURE_SDK_READY OFF)
set(AXERA_SYSTEM_SDK OFF)

if((ENABLE_ENCODER_AXERA OR ENABLE_CAPTURE_AXERA) AND DEFINED AXERA_SYSROOT)
    target_include_directories(native-pipeline PRIVATE ${AXERA_SYSROOT}/include)
    if(ENABLE_ENCODER_AXERA AND EXISTS "${AXERA_SYSROOT}/include/ax_venc_api.h"
       AND EXISTS "${AXERA_SYSROOT}/include/ax_sys_api.h")
        set(_missing_axera_libs "")
        foreach(ax_lib ${AXERA_VENC_REQUIRED_LIBS})
            if(NOT EXISTS "${AXERA_SYSROOT}/lib/lib${ax_lib}.so")
                list(APPEND _missing_axera_libs "lib${ax_lib}.so")
            endif()
        endforeach()
        if(_missing_axera_libs)
            message(WARNING
                "AXERA_SYSROOT has ax_venc_api.h but missing shared "
                "library(ies): ${_missing_axera_libs}; building axera encoder stub.")
        else()
            message(STATUS "native-pipeline: Axera MSP VENC SDK found at ${AXERA_SYSROOT}")
            target_compile_definitions(native-pipeline PRIVATE AXERA_HAS_VENC_SDK=1)
            set(AXERA_VENC_SDK_READY ON)
        endif()
    elseif(ENABLE_ENCODER_AXERA)
        message(WARNING "AXERA_SYSROOT set but ${AXERA_SYSROOT}/include/ax_venc_api.h "
                        "not found; axera encoder will be a stub.")
    endif()
    if(ENABLE_CAPTURE_AXERA
       AND EXISTS "${AXERA_SYSROOT}/include/ax_vin_api.h"
       AND EXISTS "${AXERA_SYSROOT}/include/ax_mipi_rx_api.h"
       AND EXISTS "${AXERA_SYSROOT}/include/ax_ivps_api.h"
       AND EXISTS "${AXERA_SYSROOT}/include/ax_isp_api.h"
       AND EXISTS "${AXERA_SYSROOT}/include/ax_isp_3a_api.h")
        set(_missing_axcap_libs "")
        foreach(ax_lib ${AXERA_CAPTURE_REQUIRED_LIBS})
            if(NOT EXISTS "${AXERA_SYSROOT}/lib/lib${ax_lib}.so")
                list(APPEND _missing_axcap_libs "lib${ax_lib}.so")
            endif()
        endforeach()
        if(_missing_axcap_libs)
            message(WARNING
                "AXERA_SYSROOT missing capture shared library(ies): "
                "${_missing_axcap_libs}; building axera capture stub.")
        else()
            message(STATUS "native-pipeline: Axera MSP capture SDK found at ${AXERA_SYSROOT}")
            target_compile_definitions(native-pipeline PRIVATE AXERA_HAS_CAPTURE_SDK=1)
            set(AXERA_CAPTURE_SDK_READY ON)
        endif()
    elseif(ENABLE_CAPTURE_AXERA)
        message(WARNING "AXERA_SYSROOT missing VIN/MIPI/IVPS/ISP headers; axera capture will be a stub.")
    endif()
elseif((ENABLE_ENCODER_AXERA OR ENABLE_CAPTURE_AXERA) AND NOT DEFINED AXERA_SYSROOT)
    if(EXISTS "/opt/include/ax_venc_api.h" AND EXISTS "/opt/lib/libax_venc.so"
       AND EXISTS "/opt/lib/libax_sys.so")
        message(STATUS "native-pipeline: Axera MSP VENC SDK found in /opt (native build)")
        target_include_directories(native-pipeline PRIVATE /opt/include)
        if(ENABLE_ENCODER_AXERA)
            target_compile_definitions(native-pipeline PRIVATE AXERA_HAS_VENC_SDK=1)
        endif()
        if(ENABLE_CAPTURE_AXERA AND EXISTS "/opt/include/ax_vin_api.h"
           AND EXISTS "/opt/lib/libax_mipi.so" AND EXISTS "/opt/lib/libax_ivps.so")
            target_compile_definitions(native-pipeline PRIVATE AXERA_HAS_CAPTURE_SDK=1)
        endif()
        set(AXERA_SYSTEM_SDK ON)
    else()
        message(STATUS "native-pipeline: Axera MSP SDK not found "
                       "(no AXERA_SYSROOT, no /opt/include/ax_venc_api.h); building stub")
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
if(ENABLE_ENCODER_CEDAR AND CEDAR_MPP_SDK_READY)
    # The V861 SDK ships prebuilt STATIC archives (no .so) with circular
    # cross-references (libvenc_h264 <-> libvenc_common), which defeat GNU
    # ld's one-pass scan across separate .a files.  Merge the whole set
    # into a single archive: within one archive ld re-scans the index to a
    # fixpoint, so intra-SDK circularity resolves without --start-group
    # (which cargo cannot emit from a dependency build script anyway).
    # The merged archive lands in the cmake build dir; build.rs adds that
    # dir to rustc's search path and links it by name.
    set(CEDAR_MERGED_ARCHIVE "${CMAKE_BINARY_DIR}/libcedar_mpp_merged.a")
    set(CEDAR_MERGE_SCRIPT "${CMAKE_BINARY_DIR}/merge_cedar_mpp.cmake")
    set(_merge "file(REMOVE_RECURSE \"${CMAKE_BINARY_DIR}/cedar_mpp_objs\")\n")
    foreach(cedar_lib ${CEDAR_MPP_LIBS})
        string(APPEND _merge "
set(_sub \"${CMAKE_BINARY_DIR}/cedar_mpp_objs/${cedar_lib}\")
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
    set(_cedar_mpp_lib_paths "")
    foreach(cedar_lib ${CEDAR_MPP_LIBS})
        list(APPEND _cedar_mpp_lib_paths "${SUNXI_SYSROOT}/lib/lib${cedar_lib}.a")
    endforeach()
    add_custom_command(
        OUTPUT "${CEDAR_MERGED_ARCHIVE}"
        COMMAND "${CMAKE_COMMAND}" -P "${CEDAR_MERGE_SCRIPT}"
        DEPENDS ${_cedar_mpp_lib_paths}
        COMMENT "Merging cedar_mpp static SDK into libcedar_mpp_merged.a"
        VERBATIM)
    add_custom_target(cedar-mpp-merged ALL DEPENDS "${CEDAR_MERGED_ARCHIVE}")
    add_dependencies(native-pipeline cedar-mpp-merged)
    target_link_libraries(native-pipeline PRIVATE "${CEDAR_MERGED_ARCHIVE}")
    message(STATUS "native-pipeline: cedar_mpp static SDK merge: ${CEDAR_MERGED_ARCHIVE}")
    if(NOT EXISTS "${SUNXI_SYSROOT}/lib/libvencoder.a.prebuilt")
        message(WARNING
            "SUNXI_SYSROOT/lib/libvencoder.a appears to be the unpatched "
            "prebuilt archive (128 KiB musl thread stack risks SIGSEGV under load). "
            "Run native-pipeline/v861/build-rv64-sysroot.sh to patch and rebuild it.")
    endif()
endif()

if(ENABLE_ENCODER_CEDAR AND CEDAR_SHARED_SDK_READY)
    # SUNXI_SYSROOT is a flat sysroot ({root}/lib/lib<name>.so). CMake does not
    # support nested ${} expansion, so reference the absolute .so paths and
    # avoid find_library cache bookkeeping entirely.
    foreach(cedar_lib ${CEDAR_SHARED_LIBS})
        set(_cedar_lib_path "${SUNXI_SYSROOT}/lib/lib${cedar_lib}.so")
        target_link_libraries(native-pipeline PRIVATE ${_cedar_lib_path})
    endforeach()
endif()

# System-installed SDK (native on-device build): link by name, the loader
# path already covers the multiarch lib dir.
if(ENABLE_ENCODER_CEDAR AND CEDAR_SYSTEM_SDK)
    target_link_libraries(native-pipeline PRIVATE ${CEDAR_SHARED_LIBS})
endif()

# Allwinner isp-mpp (libisp) capture: headers and static musl archives come
# from the flat sunxi sysroot, populated by v861/build-rv64-sysroot.sh:
#   {SUNXI_SYSROOT}/include/AWIspApi.h + include/libisp/**
#   {SUNXI_SYSROOT}/lib/libisp_mpp.a (or legacy libisp_v861.a) + libisp_<algo>.a
# The archives carry the same circular cross-references as the cedar SDK, so
# merge them into a single libisp_mpp_merged.a (see the cedar merge above
# for why one archive beats --start-group here).
if(ENABLE_CAPTURE_ISP_MPP)
    set(_isp_core_lib "")
    set(_missing_isp_items "")
    if(DEFINED SUNXI_SYSROOT)
        if(NOT EXISTS "${SUNXI_SYSROOT}/include/AWIspApi.h")
            list(APPEND _missing_isp_items "include/AWIspApi.h")
        endif()
        if(NOT EXISTS "${SUNXI_SYSROOT}/include/libisp/include/device/video.h")
            list(APPEND _missing_isp_items "include/libisp/include/device/video.h")
        endif()
        if(EXISTS "${SUNXI_SYSROOT}/lib/libisp_mpp.a")
            set(_isp_core_lib isp_mpp)
        elseif(EXISTS "${SUNXI_SYSROOT}/lib/libisp_v861.a")
            set(_isp_core_lib isp_v861)
        else()
            list(APPEND _missing_isp_items "lib/libisp_mpp.a (or libisp_v861.a)")
        endif()
        foreach(isp_lib ${ISP_MPP_ALGO_LIBS})
            if(NOT EXISTS "${SUNXI_SYSROOT}/lib/lib${isp_lib}.a")
                list(APPEND _missing_isp_items "lib/lib${isp_lib}.a")
            endif()
        endforeach()
    endif()
    if(_isp_core_lib AND NOT _missing_isp_items)
        target_compile_definitions(native-pipeline PRIVATE SUNXI_HAS_ISP_MPP_SDK=1)
        target_include_directories(native-pipeline PRIVATE
            ${SUNXI_SYSROOT}/include
            ${SUNXI_SYSROOT}/include/libisp/include
            ${SUNXI_SYSROOT}/include/libisp/include/V4l2Camera)
        set(ISP_MPP_LIBS ${_isp_core_lib} ${ISP_MPP_ALGO_LIBS})
        set(ISP_MERGED_ARCHIVE "${CMAKE_BINARY_DIR}/libisp_mpp_merged.a")
        set(ISP_MERGE_SCRIPT "${CMAKE_BINARY_DIR}/merge_isp_mpp.cmake")
        set(_merge "file(REMOVE_RECURSE \"${CMAKE_BINARY_DIR}/isp_mpp_objs\")\n")
        foreach(isp_lib ${ISP_MPP_LIBS})
            string(APPEND _merge "
set(_sub \"${CMAKE_BINARY_DIR}/isp_mpp_objs/${isp_lib}\")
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
        set(_isp_mpp_lib_paths "")
        foreach(isp_lib ${ISP_MPP_LIBS})
            list(APPEND _isp_mpp_lib_paths "${SUNXI_SYSROOT}/lib/lib${isp_lib}.a")
        endforeach()
        add_custom_command(
            OUTPUT "${ISP_MERGED_ARCHIVE}"
            COMMAND "${CMAKE_COMMAND}" -P "${ISP_MERGE_SCRIPT}"
            DEPENDS ${_isp_mpp_lib_paths}
            COMMENT "Merging isp-mpp static SDK into libisp_mpp_merged.a"
            VERBATIM)
        add_custom_target(isp-mpp-merged ALL DEPENDS "${ISP_MERGED_ARCHIVE}")
        add_dependencies(native-pipeline isp-mpp-merged)
        target_link_libraries(native-pipeline PRIVATE "${ISP_MERGED_ARCHIVE}")
        message(STATUS "native-pipeline: isp-mpp static merge: ${ISP_MERGED_ARCHIVE}")
    elseif(DEFINED SUNXI_SYSROOT)
        message(WARNING "SUNXI_SYSROOT set but isp-mpp SDK is incomplete "
                        "(missing: ${_missing_isp_items}); "
                        "isp-mpp capture will be a stub. Run "
                        "native-pipeline/v861/build-rv64-sysroot.sh to stage them.")
    else()
        message(STATUS "native-pipeline: isp-mpp SDK not found (no SUNXI_SYSROOT); building stub")
    endif()
endif()


if((ENABLE_ENCODER_AXERA AND AXERA_VENC_SDK_READY) OR (ENABLE_CAPTURE_AXERA AND AXERA_CAPTURE_SDK_READY))
    set(_ax_link_libs "")
    if(ENABLE_ENCODER_AXERA AND AXERA_VENC_SDK_READY)
        list(APPEND _ax_link_libs ${AXERA_VENC_REQUIRED_LIBS})
        foreach(ax_lib ${AXERA_VENC_OPTIONAL_LIBS})
            if(EXISTS "${AXERA_SYSROOT}/lib/lib${ax_lib}.so")
                list(APPEND _ax_link_libs ${ax_lib})
            endif()
        endforeach()
    endif()
    if(ENABLE_CAPTURE_AXERA AND AXERA_CAPTURE_SDK_READY)
        list(APPEND _ax_link_libs ${AXERA_CAPTURE_REQUIRED_LIBS})
        foreach(ax_lib ${AXERA_CAPTURE_OPTIONAL_LIBS})
            if(EXISTS "${AXERA_SYSROOT}/lib/lib${ax_lib}.so")
                list(APPEND _ax_link_libs ${ax_lib})
            endif()
        endforeach()
        target_link_libraries(native-pipeline PRIVATE ${CMAKE_DL_LIBS})
    endif()
    list(REMOVE_DUPLICATES _ax_link_libs)
    foreach(ax_lib ${_ax_link_libs})
        target_link_libraries(native-pipeline PRIVATE "${AXERA_SYSROOT}/lib/lib${ax_lib}.so")
    endforeach()
elseif((ENABLE_ENCODER_AXERA OR ENABLE_CAPTURE_AXERA) AND AXERA_SYSTEM_SDK)
    target_link_directories(native-pipeline PRIVATE /opt/lib)
    set(_ax_sys_libs "")
    if(ENABLE_ENCODER_AXERA)
        list(APPEND _ax_sys_libs ${AXERA_VENC_REQUIRED_LIBS})
        foreach(ax_lib ${AXERA_VENC_OPTIONAL_LIBS})
            if(EXISTS "/opt/lib/lib${ax_lib}.so")
                list(APPEND _ax_sys_libs ${ax_lib})
            endif()
        endforeach()
    endif()
    if(ENABLE_CAPTURE_AXERA)
        list(APPEND _ax_sys_libs ${AXERA_CAPTURE_REQUIRED_LIBS})
        foreach(ax_lib ${AXERA_CAPTURE_OPTIONAL_LIBS})
            if(EXISTS "/opt/lib/lib${ax_lib}.so")
                list(APPEND _ax_sys_libs ${ax_lib})
            endif()
        endforeach()
        target_link_libraries(native-pipeline PRIVATE ${CMAKE_DL_LIBS})
    endif()
    list(REMOVE_DUPLICATES _ax_sys_libs)
    target_link_libraries(native-pipeline PRIVATE ${_ax_sys_libs})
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
    add_executable(sunxi-mpp-test tests/sunxi_mpp_test.cpp)
    target_include_directories(sunxi-mpp-test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR})
    add_test(NAME sunxi-mpp-test COMMAND sunxi-mpp-test)
    add_executable(axera-venc-test tests/axera_venc_test.cpp)
    target_include_directories(axera-venc-test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR})
    add_test(NAME axera-venc-test COMMAND axera-venc-test)
endif()
