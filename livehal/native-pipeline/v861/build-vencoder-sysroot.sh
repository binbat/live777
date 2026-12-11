#!/bin/sh
# Build the Allwinner V861 (sun252iw1) vencoder front-end (vencoder.c from the
# Tina SDK source) with the Xuantie musl toolchain and install it into the
# flat livehal sysroot as lib/libvencoder.a, REPLACING the SDK's prebuilt
# archive (backed up as libvencoder.a.prebuilt on first run).
#
# Why: the prebuilt archive crashes intermittently under load — its
# OnlineVenc thread is created with the pthread default stack, which under
# musl is 128 KiB (vs 8 MiB on the glibc/Tina stack the SDK was developed
# on).  The e214 encoder compute path overruns it, silently corrupting
# neighboring stacks/heap (random SIGSEGV in malloc/free/sem within seconds
# of streaming, worst for H.265).  The shipped patch creates the thread with
# a 2 MiB stack; verified on-device by long H.264/H.265 soaks.
#
# Usage:
#   build-vencoder-sysroot.sh <tina-sdk-dir> <xuantie-toolchain-dir> <sysroot-dir>
# e.g.
#   build-vencoder-sysroot.sh ~/tmp/sdk/tina-v861-v1.1 \
#       /tmp/v861tc/Xuantie-900-gcc-linux-6.6.36-musl32-x86_64-V3.3.0 \
#       /tmp/v861-cedar-sysroot
#
# Run this AFTER build-libisp-sysroot.sh (same sysroot), then rebuild live777
# (`livehal/build.rs` tracks the sysroot archives via rerun-if-changed).
set -eu

SDK=${1:?usage: build-vencoder-sysroot.sh <sdk> <toolchain> <sysroot>}
TC=${2:?usage: build-vencoder-sysroot.sh <sdk> <toolchain> <sysroot>}
SYSROOT=${3:?usage: build-vencoder-sysroot.sh <sdk> <toolchain> <sysroot>}

CEDAR="$SDK/platform/allwinner/multimedia/libcedarc_mpp/sun252iw1"
CC="$TC/bin/riscv32-unknown-linux-musl-gcc"
AR="$TC/bin/riscv32-unknown-linux-musl-ar"
PATCH="$(dirname "$0")/vencoder-v861-thread-stack.patch"

for f in "$CC" "$AR" "$CEDAR/vencoder/vencoder.c" "$PATCH"; do
    [ -e "$f" ] || { echo "missing: $f" >&2; exit 1; }
done

OUT=$(mktemp -d)
trap 'rm -rf "$OUT"' EXIT

cp "$CEDAR/vencoder/vencoder.c" "$OUT/vencoder.c"
git -C "$OUT" apply -p1 < "$PATCH" 2>/dev/null || git apply --unsafe-paths -p1 --directory="$OUT" < "$PATCH"

CFLAGS="-O2 -fPIC -fno-strict-aliasing -D_GNU_SOURCE"
# Register the H.264/H.265 codec devices (the video_encoder_devices[] slots
# are empty without these) — the SDK build system passes the CONFIG_*
# variants from Kconfig.
DEFS="-DCONFIG_ENABLE_VENCODER_H264 -DCONFIG_ENABLE_VENCODER_H265"
INC="-I$CEDAR/include -I$CEDAR/base/include -I$CEDAR/vencoder/base/include \
-I$CEDAR/vencoder/libcodec/include -I$CEDAR/vencoder/libcodec/v2/lowlevel/e214/e214_vcu \
-I$CEDAR/vencoder"

"$CC" $CFLAGS $DEFS $INC -c "$OUT/vencoder.c" -o "$OUT/vencoder.o"

mkdir -p "$SYSROOT/lib"
if [ -e "$SYSROOT/lib/libvencoder.a" ] && [ ! -e "$SYSROOT/lib/libvencoder.a.prebuilt" ]; then
    cp "$SYSROOT/lib/libvencoder.a" "$SYSROOT/lib/libvencoder.a.prebuilt"
fi

PREBUILT=""
if [ -e "$SYSROOT/lib/libvencoder.a.prebuilt" ]; then
    PREBUILT="$SYSROOT/lib/libvencoder.a.prebuilt"
elif [ -e "$SYSROOT/lib/libvencoder.a" ]; then
    PREBUILT="$SYSROOT/lib/libvencoder.a"
fi

if [ -n "$PREBUILT" ]; then
    cp "$PREBUILT" "$OUT/libvencoder.a"
    "$AR" rs "$OUT/libvencoder.a" "$OUT/vencoder.o"
else
    "$AR" rcs "$OUT/libvencoder.a" "$OUT/vencoder.o"
fi

cp "$OUT/libvencoder.a" "$SYSROOT/lib/libvencoder.a"
echo "installed $SYSROOT/lib/libvencoder.a (prebuilt backup: libvencoder.a.prebuilt)"
