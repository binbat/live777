#!/usr/bin/env bash
# Stage the Allwinner V861 (sun252iw1) 64-bit RISC-V (lp64d musl) static
# Cedar VE + libisp userspace sysroot ({OUT_DIR}/include + {OUT_DIR}/lib)
# consumed by live777's livehal native-pipeline CMake build.
#
# Usage:
#   build-rv64-sysroot.sh <TINA_DIR> <OUT_DIR> [THREAD_STACK_PATCH]
# Environment overrides:
#   XUANTIE_TC  Path to Xuantie-900 musl64 toolchain root (defaults to the
#               prebuilt toolchain inside <TINA_DIR>).
set -euo pipefail

TINA_DIR="${1:?usage: build-rv64-sysroot.sh <TINA_DIR> <OUT_DIR> [THREAD_STACK_PATCH]}"
OUT_DIR="${2:?usage: build-rv64-sysroot.sh <TINA_DIR> <OUT_DIR> [THREAD_STACK_PATCH]}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
THREAD_STACK_PATCH="${3:-$SCRIPT_DIR/vencoder-v861-thread-stack.patch}"

TC="${XUANTIE_TC:-$TINA_DIR/prebuilt/rootfsbuilt/riscv/Xuantie-900-gcc-linux-6.6.36-musl64-x86_64-V3.3.0}"
CC="$TC/bin/riscv64-unknown-linux-musl-gcc"
AR="$TC/bin/riscv64-unknown-linux-musl-ar"
READELF="$TC/bin/riscv64-unknown-linux-musl-readelf"

V861_ISP="$TINA_DIR/platform/allwinner/vision/libAWIspApi/isp_mpp/isp_v861"
LIBISP="$V861_ISP/libisp"
CEDAR="$TINA_DIR/platform/allwinner/multimedia/libcedarc_mpp/sun252iw1"

for p in "$CC" "$AR" "$READELF" "$LIBISP/isp.c" "$V861_ISP/AWIspApi.c" \
         "$CEDAR/vencoder/vencoder.c" "$CEDAR/InstallDev/usr/lib/libvencoder.a" \
         "$THREAD_STACK_PATCH"; do
    [[ -e "$p" ]] || { echo "error: missing required path: $p" >&2; exit 1; }
done

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

mkdir -p "$OUT_DIR/lib" "$OUT_DIR/include/libisp/isp_dev"

echo "[1/4] Building libisp_mpp.a (lp64d musl)..."
ISP_INC=(
    "-I$LIBISP/include/V4l2Camera"
    "-I$LIBISP/include/device"
    "-I$LIBISP/include"
    "-I$LIBISP/isp_dev"
    "-I$LIBISP/isp_tuning"
    "-I$LIBISP"
    "-I$V861_ISP"
)
ISP_CFLAGS=(-O2 -fPIC -g0 -DUSE_STD_LOG -DTINA_PLATFORM -DLIBISP_CFG_FASTBOOT=0 \
    -DSENSOR_OV13850=1 -Wno-unused-but-set-variable -Wno-overflow)
ISP_SRCS=(
    "$LIBISP/isp.c"
    "$LIBISP/isp_events/events.c"
    "$LIBISP/isp_tuning/isp_tuning.c"
    "$LIBISP/isp_manage/isp_manage.c"
    "$LIBISP/isp_manage/isp_helper.c"
    "$LIBISP/isp_dev/video.c"
    "$LIBISP/isp_dev/media.c"
    "$LIBISP/isp_dev/isp_dev.c"
    "$LIBISP/isp_dev/isp_v4l2_helper.c"
    "$LIBISP/iniparser/src/dictionary.c"
    "$LIBISP/iniparser/src/iniparser.c"
    "$LIBISP/isp_cfg/isp_ini_parse.c"
    "$LIBISP/isp_cfg/bsdiff/isp_bsdiff.c"
    "$LIBISP/isp_math/isp_math_util.c"
    "$LIBISP/isp_math/matrix.c"
    "$V861_ISP/AWIspApi.c"
)
ISP_OBJS=()
for s in "${ISP_SRCS[@]}"; do
    o="$WORK/isp_$(basename "$s" .c).o"
    "$CC" "${ISP_CFLAGS[@]}" "${ISP_INC[@]}" -c "$s" -o "$o"
    ISP_OBJS+=("$o")
done
"$AR" rcs "$OUT_DIR/lib/libisp_mpp.a" "${ISP_OBJS[@]}"

echo "[2/4] Copying musl64 prebuilt libisp + Cedar archives and headers..."
for algo in ae af afs awb base gtm iso md pltm rolloff; do
    cp -f "$LIBISP/out/library/musl64/libisp_${algo}.a" "$OUT_DIR/lib/"
done

for lib in libcdc_base.a libMemAdapter.a libVE.a libvenc_base.a \
           libvenc_common.a libvenc_h264.a libvenc_h265.a \
           libscaledown.a libgdc.a libvencoder.a; do
    cp -f "$CEDAR/InstallDev/usr/lib/$lib" "$OUT_DIR/lib/"
done

if [[ -f "$TINA_DIR/openwrt/openwrt/staging_dir/target/usr/lib/libexpat.a" ]]; then
    cp -f "$TINA_DIR/openwrt/openwrt/staging_dir/target/usr/lib/libexpat.a" "$OUT_DIR/lib/"
else
    EXPAT_A="$(find "$TINA_DIR/openwrt/openwrt/staging_dir" -path '*/usr/lib/libexpat.a' -print -quit 2>/dev/null || true)"
    if [[ -z "$EXPAT_A" ]]; then
        echo "error: libexpat.a not found under $TINA_DIR/openwrt/openwrt/staging_dir (build OpenWrt expat first)" >&2
        exit 1
    fi
    cp -f "$EXPAT_A" "$OUT_DIR/lib/"
fi

cp -f "$V861_ISP/AWIspApi.h" "$OUT_DIR/include/"
cp -f "$LIBISP/isp_version.h" "$OUT_DIR/include/libisp/"
cp -f "$LIBISP/isp_dev/media.h" "$OUT_DIR/include/libisp/isp_dev/"
cp -rf "$LIBISP/include" "$OUT_DIR/include/libisp/"

cp -f "$CEDAR"/InstallDev/usr/include/*.h "$OUT_DIR/include/" 2>/dev/null || true
cp -f "$CEDAR"/include/*.h "$OUT_DIR/include/"
cp -f "$CEDAR"/base/include/*.h "$OUT_DIR/include/"
cp -f "$CEDAR"/vencoder/base/include/*.h "$OUT_DIR/include/"

echo "[3/4] Applying musl 2 MiB OnlineVenc thread-stack fix to libvencoder.a..."
cp -f "$OUT_DIR/lib/libvencoder.a" "$OUT_DIR/lib/libvencoder.a.prebuilt"
cp -f "$CEDAR/vencoder/vencoder.c" "$WORK/vencoder.c"
patch -d "$WORK" -p1 < "$THREAD_STACK_PATCH"

VENC_CFLAGS=(-O2 -fPIC -fno-strict-aliasing -D_GNU_SOURCE)
VENC_DEFS=(-DCONFIG_ENABLE_VENCODER_H264 -DCONFIG_ENABLE_VENCODER_H265)
VENC_INC=(
    "-I$CEDAR/include"
    "-I$CEDAR/base/include"
    "-I$CEDAR/vencoder/base/include"
    "-I$CEDAR/vencoder/libcodec/include"
    "-I$CEDAR/vencoder/libcodec/v2/lowlevel/e214/e214_vcu"
    "-I$CEDAR/vencoder"
)
"$CC" "${VENC_CFLAGS[@]}" "${VENC_DEFS[@]}" "${VENC_INC[@]}" -c "$WORK/vencoder.c" -o "$WORK/vencoder.o"
# Remove the prebuilt archive first: it stores its member as vencoder.c.o, so
# `ar rs` with vencoder.o would leave the unpatched object in place and pull
# in undefined JPEG encoder symbols.
rm -f "$OUT_DIR/lib/libvencoder.a"
"$AR" rcs "$OUT_DIR/lib/libvencoder.a" "$WORK/vencoder.o"

echo "[4/4] Verifying all .a archives in $OUT_DIR/lib are ELF64 RISC-V..."
if [[ ! -f "$OUT_DIR/lib/libexpat.a" ]]; then
    echo "error: missing staged archive: $OUT_DIR/lib/libexpat.a" >&2
    exit 1
fi
bad=0
count=0
for a in "$OUT_DIR"/lib/*.a; do
    count=$((count + 1))
    info="$("$READELF" -h "$a" 2>/dev/null | grep -E 'Class:|Machine:' | sort -u | tr '\n' ' ')"
    if ! echo "$info" | grep -q 'ELF64' || ! echo "$info" | grep -q 'RISC-V'; then
        echo "FAIL: $a -> $info" >&2
        bad=$((bad + 1))
    fi
done
if (( bad > 0 )); then
    echo "error: $bad non-ELF64 archive(s) found" >&2
    exit 1
fi
if (( count < 22 )); then
    echo "error: expected at least 22 static archives in $OUT_DIR/lib, found $count" >&2
    exit 1
fi
echo "OK: verified $count ELF64 RISC-V static archives in $OUT_DIR/lib"
