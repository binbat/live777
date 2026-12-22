#!/usr/bin/env bash
set -euo pipefail

case "${1:?usage: $0 ARCH DESTINATION}" in
    X64 | x86_64 | amd64)
        ARCH=amd64
        ;;
    ARM64 | aarch64 | arm64)
        ARCH=arm64
        ;;
    *)
        echo "Unsupported architecture: $1" >&2
        exit 1
        ;;
esac

DESTINATION=${2:?usage: $0 ARCH DESTINATION}
VERSION=${FFMPEG_VERSION:-8.1.2}
RELEASE=${FFMPEG_RELEASE:-2}
PLATFORM=${FFMPEG_PLATFORM:-linux}
case "${PLATFORM}" in
    linux) PACKAGE_ARCH=${ARCH} ;;
    macos) PACKAGE_ARCH=macos-${ARCH} ;;
    windows) PACKAGE_ARCH=windows-${ARCH} ;;
    *)
        echo "Unsupported platform: ${PLATFORM}" >&2
        exit 1
        ;;
esac

IS_SOURCE=${FFMPEG_SOURCES:-0}
if [[ ${FFMPEG_VCPKG:-0} == 1 ]]; then
    [[ ${PLATFORM} == windows ]] || { echo "The vcpkg archive is only available for Windows" >&2; exit 1; }
    IS_SOURCE=1
fi
if [[ ${FFMPEG_HOMEBREW:-0} == 1 ]]; then
    [[ ${PLATFORM} == macos ]] || { echo "The Homebrew archive is only available for macOS" >&2; exit 1; }
    IS_SOURCE=1
fi
if [[ ${IS_SOURCE} == 1 ]]; then
    case "${PLATFORM}" in
        linux) PACKAGE_ARCH+=-sources ;;
        macos) PACKAGE_ARCH+=-homebrew ;;
        windows) PACKAGE_ARCH+=-vcpkg ;;
    esac
fi

ARCHIVE="ffmpeg-webrtc_${VERSION}-${RELEASE}_${PACKAGE_ARCH}.tar.gz"
BASE_URL=${FFMPEG_ARCHIVE_BASE_URL:-"https://github.com/binbat/repo/releases/download/release-ffmpeg-webrtc-v${VERSION}"}
CUSTOM_URL=0
if [[ ${IS_SOURCE} == 1 ]]; then
    if [[ -n ${FFMPEG_SOURCE_ARCHIVE_URL:-} ]]; then
        URL=${FFMPEG_SOURCE_ARCHIVE_URL}
        CUSTOM_URL=1
    elif [[ -n ${FFMPEG_ARCHIVE_URL:-} ]]; then
        echo "FFMPEG_ARCHIVE_URL points to a binary archive; set FFMPEG_SOURCE_ARCHIVE_URL or FFMPEG_ARCHIVE_BASE_URL when downloading sources" >&2
        exit 1
    else
        URL="${BASE_URL}/${ARCHIVE}"
        [[ -n ${FFMPEG_ARCHIVE_BASE_URL:-} ]] && CUSTOM_URL=1
    fi
else
    if [[ -n ${FFMPEG_ARCHIVE_URL:-} ]]; then
        URL=${FFMPEG_ARCHIVE_URL}
        CUSTOM_URL=1
    else
        URL="${BASE_URL}/${ARCHIVE}"
        [[ -n ${FFMPEG_ARCHIVE_BASE_URL:-} ]] && CUSTOM_URL=1
    fi
fi

expected_sha256() {
    # Populated from binbat/repo release-ffmpeg-webrtc-v8.1.2 (8.1.2-2 assets).
    case "$1" in
        ffmpeg-webrtc_8.1.2-2_amd64.tar.gz) echo "95bb18ac998486a96a1504d930586a0a694fc5d83c312586db85429368dcfbdb" ;;
        ffmpeg-webrtc_8.1.2-2_amd64-sources.tar.gz) echo "813df34bcdbdeb0b47796ddc60b6598d09f74bfa66c996ddd4a7a8e40c786bae" ;;
        ffmpeg-webrtc_8.1.2-2_arm64.tar.gz) echo "1cd3a850590bf372373853dd5665eea837af3e118545e2bce5eda33b4d9e3c29" ;;
        ffmpeg-webrtc_8.1.2-2_arm64-sources.tar.gz) echo "9df1ea1d12518abc30f6b0629d94e1c79e1101c4b115a957a57c3df2303c967a" ;;
        ffmpeg-webrtc_8.1.2-2_macos-amd64.tar.gz) echo "72164b49204f1f6afe7290bd28b57a4658bc2eda74b34da595021045904e3471" ;;
        ffmpeg-webrtc_8.1.2-2_macos-amd64-homebrew.tar.gz) echo "bdb949f5532b43f792054c0bc6ad09d1b6bcb3a263a8f137006d3618099c6409" ;;
        ffmpeg-webrtc_8.1.2-2_macos-arm64.tar.gz) echo "3ad4b944f8847df061631f4aad026fb582d844ea3679705ddf12a421fc1d6fcd" ;;
        ffmpeg-webrtc_8.1.2-2_macos-arm64-homebrew.tar.gz) echo "b126008f1400720455ce7e6930cb57a9da4d47cba4c298c476d2b5d48d53f003" ;;
        ffmpeg-webrtc_8.1.2-2_windows-amd64.tar.gz) echo "94674f96524f3b1e58faaafd483aff595f95cf55b0f4f6f62f26cd1f26361d6e" ;;
        ffmpeg-webrtc_8.1.2-2_windows-amd64-vcpkg.tar.gz) echo "f20d7cf409585b52c3d0996e10213dbc65969055239ae6a035dd56e485a5f3d6" ;;
        *) echo "" ;;
    esac
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        echo "No SHA-256 tool found (expected sha256sum or shasum)" >&2
        exit 1
    fi
}

DOWNLOAD_DIR=$(mktemp -d)
trap 'rm -rf "${DOWNLOAD_DIR}"' EXIT

if [[ ${PLATFORM} == windows ]] && command -v cygpath >/dev/null 2>&1; then
    DESTINATION=$(cygpath -u "${DESTINATION}")
fi

curl --fail --location --retry 3 --silent --show-error --output "${DOWNLOAD_DIR}/${ARCHIVE}" "${URL}"

EXPECTED_SHA256=${FFMPEG_ARCHIVE_SHA256:-$(expected_sha256 "${ARCHIVE}")}
EXPECTED_SHA256=$(printf '%s' "${EXPECTED_SHA256#sha256:}" | tr '[:upper:]' '[:lower:]')
if [[ -n ${EXPECTED_SHA256} ]]; then
    ACTUAL_SHA256=$(sha256_file "${DOWNLOAD_DIR}/${ARCHIVE}" | tr '[:upper:]' '[:lower:]')
    if [[ ${ACTUAL_SHA256} != "${EXPECTED_SHA256}" ]]; then
        echo "SHA-256 mismatch for ${ARCHIVE}: expected ${EXPECTED_SHA256}, got ${ACTUAL_SHA256}" >&2
        exit 1
    fi
elif [[ ${CUSTOM_URL} != 1 && ${FFMPEG_SKIP_SHA256:-0} != 1 ]]; then
    echo "No pinned SHA-256 checksum for ${ARCHIVE}; update scripts/install-prebuilt-ffmpeg.sh or set FFMPEG_ARCHIVE_SHA256" >&2
    exit 1
fi

mkdir -p "${DESTINATION}"
tar -xzf "${DOWNLOAD_DIR}/${ARCHIVE}" -C "${DESTINATION}"
