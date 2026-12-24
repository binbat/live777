#!/usr/bin/env bash
# Stage an Axera AX620Q / AX620E MSP sysroot ({OUT_DIR}/include + {OUT_DIR}/lib)
# consumed by live777's livehal native-pipeline CMake build (`AXERA_SYSROOT`).
#
# Usage:
#   build-ax620q-sysroot.sh <SDK_MSP_OUT_DIR> <OUT_DIR> [BOARD_OPT_LIB_DIR]
#
# Example (arm_uclibc on Axera Pi Zero / AX620Q):
#   build-ax620q-sysroot.sh \
#     /path/to/ax620q_bsp_sdk/msp/out/arm_uclibc \
#     /path/to/ax620q-sysroot \
#     /path/to/board-opt-lib
#
# BOARD_OPT_LIB_DIR is optional when <SDK_MSP_OUT_DIR>/lib already contains
# libax_ivps.so, libax_proton.so, and libax_engine.so alongside libax_venc.so
# and libax_sys.so (those companion shared libraries satisfy transitive symbols
# referenced by libax_venc.so during cross-linking).
set -euo pipefail

SDK_OUT="${1:?usage: build-ax620q-sysroot.sh <SDK_MSP_OUT_DIR> <OUT_DIR> [BOARD_OPT_LIB_DIR]}"
OUT_DIR="${2:?usage: build-ax620q-sysroot.sh <SDK_MSP_OUT_DIR> <OUT_DIR> [BOARD_OPT_LIB_DIR]}"
BOARD_LIB="${3:-}"

for p in "$SDK_OUT/include/ax_venc_api.h" "$SDK_OUT/include/ax_sys_api.h" \
         "$SDK_OUT/lib/libax_venc.so" "$SDK_OUT/lib/libax_sys.so"; do
    [[ -e "$p" ]] || { echo "error: missing required path: $p" >&2; exit 1; }
done

mkdir -p "$OUT_DIR/include" "$OUT_DIR/lib"

echo "[1/3] Staging Axera MSP headers..."
cp -f "$SDK_OUT"/include/*.h "$OUT_DIR/include/"

echo "[2/3] Staging Axera MSP shared libraries..."
for lib in libax_venc.so libax_sys.so; do
    cp -f "$SDK_OUT/lib/$lib" "$OUT_DIR/lib/"
done

# Companion libraries referenced by libax_venc.so and capture-axera
# (AX_VIN_*, AX_MIPI_RX_*, AE/AWB/AF 3A, libax_proton -> engine -> interpreter,
# plus libax_ivps.so if referenced transitively by libax_venc.so).
for lib in libax_ivps.so libax_proton.so libax_mipi.so libax_ae.so libax_awb.so libax_af.so libax_engine.so libax_interpreter.so libax_syslog.so; do
    if [[ -e "$SDK_OUT/lib/$lib" ]]; then
        cp -f "$SDK_OUT/lib/$lib" "$OUT_DIR/lib/"
    elif [[ -n "$BOARD_LIB" && -e "$BOARD_LIB/$lib" ]]; then
        cp -f "$BOARD_LIB/$lib" "$OUT_DIR/lib/"
    fi
done

echo "[3/3] Verifying staged sysroot in $OUT_DIR..."
for req in include/ax_venc_api.h include/ax_sys_api.h lib/libax_venc.so lib/libax_sys.so; do
    [[ -f "$OUT_DIR/$req" ]] || { echo "error: missing staged file: $OUT_DIR/$req" >&2; exit 1; }
done

if command -v readelf >/dev/null 2>&1; then
    for so in "$OUT_DIR"/lib/*.so; do
        info="$(readelf -h "$so" 2>/dev/null | grep -E 'Class:|Machine:' | tr '\n' ' ')"
        echo "  $(basename "$so"): $info"
    done
fi

echo "OK: Axera MSP sysroot staged at $OUT_DIR"
