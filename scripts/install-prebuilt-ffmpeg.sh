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
RELEASE=${FFMPEG_RELEASE:-1}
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
if [[ ${FFMPEG_VCPKG:-0} == 1 ]]; then
    [[ ${PLATFORM} == windows ]] || { echo "The vcpkg archive is only available for Windows" >&2; exit 1; }
    PACKAGE_ARCH+=-vcpkg
fi
if [[ ${FFMPEG_HOMEBREW:-0} == 1 ]]; then
    [[ ${PLATFORM} == macos ]] || { echo "The Homebrew archive is only available for macOS" >&2; exit 1; }
    PACKAGE_ARCH+=-homebrew
fi
ARCHIVE="ffmpeg-webrtc_${VERSION}-${RELEASE}_${PACKAGE_ARCH}.tar.gz"
URL=${FFMPEG_ARCHIVE_URL:-"https://github.com/binbat/repo/releases/download/release-ffmpeg-webrtc-v${VERSION}/${ARCHIVE}"}
DOWNLOAD_DIR=$(mktemp -d)
trap 'rm -rf "${DOWNLOAD_DIR}"' EXIT

if [[ ${PLATFORM} == windows ]] && command -v cygpath >/dev/null 2>&1; then
    DESTINATION=$(cygpath -u "${DESTINATION}")
fi
curl --fail --location --retry 3 --silent --show-error --output "${DOWNLOAD_DIR}/${ARCHIVE}" "${URL}"
mkdir -p "${DESTINATION}"
tar -xzf "${DOWNLOAD_DIR}/${ARCHIVE}" -C "${DESTINATION}"
