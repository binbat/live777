vcpkg_from_github(
    OUT_SOURCE_PATH SOURCE_PATH
    REPO videolan/dav1d
    REF "${VERSION}"
    SHA512 8d976b93135213d41385c20205475269a6826a68ebfd716c4d9a7a3ff2a79703e8df0573e43207c81b5db44807d2721db18ec84c0fc6bef98efab86a2cccb6cc
    HEAD_REF master
)

# dav1d 1.5.3 tests __has_include_next in the same #if expression as
# __clang__. MSVC 14.52 errors on the unknown function-like macro even though
# __clang__ is false. Nest the feature check so MSVC skips it altogether.
if(VCPKG_TARGET_IS_WINDOWS)
    set(STDATOMIC_HEADER "${SOURCE_PATH}/include/compat/msvc/stdatomic.h")
    file(READ "${STDATOMIC_HEADER}" STDATOMIC_CONTENT)
    string(REPLACE
        "#if defined(__clang__) && __has_include_next(<stdatomic.h>)"
        "#if defined(__clang__)\n#  if __has_include_next(<stdatomic.h>)\n#    define DAV1D_USE_CLANG_STDATOMIC\n#  endif\n#endif\n\n#if defined(DAV1D_USE_CLANG_STDATOMIC)"
        STDATOMIC_PATCHED
        "${STDATOMIC_CONTENT}"
    )
    if(STDATOMIC_PATCHED MATCHES "#if defined\\(__clang__\\) && __has_include_next")
        message(FATAL_ERROR "Could not apply the MSVC stdatomic compatibility patch")
    endif()
    file(WRITE "${STDATOMIC_HEADER}" "${STDATOMIC_PATCHED}")
endif()

if (VCPKG_TARGET_ARCHITECTURE STREQUAL "x86" OR VCPKG_TARGET_ARCHITECTURE STREQUAL "x64")
    vcpkg_find_acquire_program(NASM)
    get_filename_component(NASM_EXE_PATH ${NASM} DIRECTORY)
    vcpkg_add_to_path(${NASM_EXE_PATH})
elseif (VCPKG_TARGET_IS_WINDOWS)
    vcpkg_find_acquire_program(GASPREPROCESSOR)
    foreach(GAS_PATH ${GASPREPROCESSOR})
        get_filename_component(GAS_ITEM_PATH ${GAS_PATH} DIRECTORY)
        vcpkg_add_to_path(${GAS_ITEM_PATH})
    endforeach(GAS_PATH)
endif()

set(LIBRARY_TYPE ${VCPKG_LIBRARY_LINKAGE})
if (LIBRARY_TYPE STREQUAL "dynamic")
    set(LIBRARY_TYPE "shared")
endif(LIBRARY_TYPE STREQUAL "dynamic")

vcpkg_configure_meson(
    SOURCE_PATH "${SOURCE_PATH}"
    OPTIONS
        --default-library=${LIBRARY_TYPE}
        -Denable_tests=false
        -Denable_tools=false
)

vcpkg_install_meson()
vcpkg_copy_pdbs()
vcpkg_fixup_pkgconfig()

file(INSTALL "${CMAKE_CURRENT_LIST_DIR}/usage" DESTINATION "${CURRENT_PACKAGES_DIR}/share/${PORT}")
vcpkg_install_copyright(FILE_LIST "${SOURCE_PATH}/COPYING")
