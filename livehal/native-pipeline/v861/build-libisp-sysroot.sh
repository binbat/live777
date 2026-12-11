#!/bin/sh
# Build the Allwinner V861 (sun252iw1) libisp userspace from the Tina SDK
# sources and install it into the flat livehal sysroot ({SYSROOT}/include +
# {SYSROOT}/lib) that the native-pipeline CMake consumes.
#
# Produces:
#   lib/libisp_v861.a            — libisp core, device layer, iniparser,
#                                  isp_ini (OV13850 tuning compiled in),
#                                  isp_math, bsdiff, AWIspApi glue
#   lib/libisp_<algo>.a          — prebuilt musl ISP algorithm archives
#                                  (ae/af/afs/awb/base/gtm/iso/md/pltm/rolloff),
#                                  copied verbatim from the SDK
#   include/AWIspApi.h           — ISP lifecycle vtable (same shape as A733)
#   include/libisp/...           — device/video/media headers (preserves the
#                                  SDK-relative include layout)
#
# Usage:
#   build-libisp-sysroot.sh <tina-sdk-dir> <xuantie-toolchain-dir> <sysroot-dir>
# e.g.
#   build-libisp-sysroot.sh ~/tmp/sdk/tina-v861-v1.1 \
#       /tmp/v861tc/Xuantie-900-gcc-linux-6.6.36-musl32-x86_64-V3.3.0 \
#       /tmp/v861-cedar-sysroot
#
# The CMake side merges libisp_v861.a + the algorithm archives into a single
# libisp_v861_merged.a at build time (same trick as the cedar SDK: circular
# cross-references resolve within one archive's index scan).
set -eu

SDK=${1:?usage: build-libisp-sysroot.sh <sdk> <toolchain> <sysroot>}
TC=${2:?usage: build-libisp-sysroot.sh <sdk> <toolchain> <sysroot>}
SYSROOT=${3:?usage: build-libisp-sysroot.sh <sdk> <toolchain> <sysroot>}

V861="$SDK/platform/allwinner/vision/libAWIspApi/isp_mpp/isp_v861"
LIBISP="$V861/libisp"
CC="$TC/bin/riscv32-unknown-linux-musl-gcc"
AR="$TC/bin/riscv32-unknown-linux-musl-ar"

for f in "$CC" "$AR" "$LIBISP/isp.c" "$V861/AWIspApi.c"; do
    [ -e "$f" ] || { echo "missing: $f" >&2; exit 1; }
done

OUT=$(mktemp -d)
trap 'rm -rf "$OUT"' EXIT

INC="-I$LIBISP/include/V4l2Camera -I$LIBISP/include/device -I$LIBISP/include \
-I$LIBISP/isp_dev -I$LIBISP/isp_tuning -I$LIBISP -I$V861"
# USE_STD_LOG: route the vendor logging macros to plain stdio (the default
# glogCWrapper is not part of the SDK source drop).
# TINA_PLATFORM: selects the stdio-capable log path in isp_debug.h.
# LIBISP_CFG_FASTBOOT=0: full ISP tuning/statistics path (matches the
# awTuningApp build).
# SENSOR_OV13850=1: compile the ov13850_mipi_isp610 tuning header into the
# isp_ini config table (the SDK ships the header but gates it behind this
# define; see libisp/isp_cfg/tina.mk in the avaota-f2 patch set).
CFLAGS="-O2 -fPIC -g0 -DUSE_STD_LOG -DTINA_PLATFORM -DLIBISP_CFG_FASTBOOT=0 \
-DSENSOR_OV13850=1 -Wno-unused-but-set-variable -Wno-overflow"

SRCS="
$LIBISP/isp.c
$LIBISP/isp_events/events.c
$LIBISP/isp_tuning/isp_tuning.c
$LIBISP/isp_manage/isp_manage.c
$LIBISP/isp_manage/isp_helper.c
$LIBISP/isp_dev/video.c
$LIBISP/isp_dev/media.c
$LIBISP/isp_dev/isp_dev.c
$LIBISP/isp_dev/isp_v4l2_helper.c
$LIBISP/iniparser/src/dictionary.c
$LIBISP/iniparser/src/iniparser.c
$LIBISP/isp_cfg/isp_ini_parse.c
$LIBISP/isp_cfg/bsdiff/isp_bsdiff.c
$LIBISP/isp_math/isp_math_util.c
$LIBISP/isp_math/matrix.c
$V861/AWIspApi.c
"

OBJS=""
for s in $SRCS; do
    o="$OUT/$(basename "$s" .c).o"
    # shellcheck disable=SC2086
    "$CC" $CFLAGS $INC -c "$s" -o "$o"
    OBJS="$OBJS $o"
done

mkdir -p "$SYSROOT/lib" "$SYSROOT/include/libisp/isp_dev"
# shellcheck disable=SC2086
"$AR" rcs "$SYSROOT/lib/libisp_v861.a" $OBJS

# Prebuilt musl ISP algorithm archives (no source in the SDK).
for a in ae af afs awb base gtm iso md pltm rolloff; do
    cp "$LIBISP/out/library/musl/libisp_$a.a" "$SYSROOT/lib/"
done

# Headers: keep the SDK-relative layout so quoted includes like
# ../../isp_version.h and ../V4l2Camera/sunxi_camera_v2.h resolve.
cp "$V861/AWIspApi.h" "$SYSROOT/include/"
cp "$LIBISP/isp_version.h" "$SYSROOT/include/libisp/"
cp "$LIBISP/isp_dev/media.h" "$SYSROOT/include/libisp/isp_dev/"
cp -r "$LIBISP/include" "$SYSROOT/include/libisp/"

echo "libisp sysroot installed into $SYSROOT"
echo "  lib: $(ls "$SYSROOT/lib" | tr '\n' ' ')"
