# livehal — Agent Guide

Notes for the native capture/encoder backend crate. The root
[AGENTS.md](../AGENTS.md) covers repo-wide conventions — read it first. When
you change behavior documented here, update this file.

## What Lives Here

- The C++ native pipeline (`native-pipeline/`) behind the capture/encoder
  features (`capture-libcamera`, `capture-v4l2`, `capture-mock`,
  `capture-isp-mpp`,
  `encoder-v4l2-m2m`, `encoder-rdk`, `encoder-rkmpp`, `encoder-cedar`,
  `encoder-axera`);
  `native-source` is the required base feature. Native capture/encoder
  features require Linux.
- A pure-Rust audio path: `encoder-opus` (opus-rs, no C++ pipeline
  involvement) paired with the `sine` 440 Hz test-tone capture backend (no
  sound card — the test/CI path) or `capture-alsa` (ALSA microphone, Linux;
  implies `encoder-opus`).
- `encoder-cedar` is the Allwinner VE backend (H.264 + H.265), in two API
  implementations selected at CMake configure time by sniffing `vencoder.h`
  (in `SUNXI_SYSROOT/include/` or `/usr/include/`) for `VencCreate(` —
  neither `encoder-cedar`, `capture-isp-mpp`, `ENABLE_BACKEND_SUNXI`, nor
  `shim_musl_unwind` is locked to a specific `target_arch`, and both
  `encoder-cedar` and `capture-isp-mpp` fall back to host-compilable stubs
  when the corresponding SDK is absent:
  - **`libcedarc`** (`encoder_cedar.cpp`, shared-lib SDK, e.g. A733/sun60iw2):
    synchronous `VideoEncCreate`/`VideoEncodeOneFrame`; codec params are set
    BEFORE `VideoEncInit` (the SDK snapshots them into the parameter sets at
    init time).  It supports DMA-BUF zero-copy from the V4L2 NV12M capture
    via per-plane dma-buf → VE IOVA mapping cached per capture buffer — the
    SDK's `nShareBufFd` shortcut is not used because it assumes one
    contiguous dma-buf while VIN exports the two NV12M planes as separate
    dma-bufs.
  - **`libcedarc_mpp`** (`encoder_cedar_mpp.cpp`, static-lib SDK, e.g. V861/sun252iw1):
    asynchronous queue API (`USE_VENCODER_VERSION_2`) —
    `VencCreate` → `VencInit` → codec params AFTER init (opposite of
    `libcedarc`) → SPS/PPS via `VencGetParameter` → `VencAllocateInputBuf` ×4 →
    `VencSetCallbacks` → `VencStart`; per frame `VencQueueInputBuf` + a
    `VencDequeueOutputBuf` drain loop (`VENC_RESULT_BITSTREAM_IS_EMPTY`
    terminates, outputs lag ~1 frame) + `VencQueueOutputBuf` recycle.  Input
    buffers are recycled through an own free-list fed by the SDK's
    `InputBufferDone` callback (matched by `pAddrVirY`).  CPU-copy input only:
    the async API invalidates `libcedarc`'s "VE finished at submit() return"
    release contract, so dma-buf zero-copy is deferred (DmaBuf frames fall back
    to the copy path).
    Online channel mode (`EncoderSpec.online_channel`, `cedar_mpp` only):
    `VencBaseConfig.bOnlineChannel=1` with `sensor_id`/`bk_id` matching the
    VI node (the CSI BK write-back DMA fills a shared buffer the venclib
    picks up via the CSI hist registers), `nOnlineShareBufNum` shared
    buffers.  No input buffers, no `InputBufferDone`, no `submit()` — a
    drain thread polls `VencDequeueOutputBuf` at ~quarter-frame interval
    and applies pending keyframe requests; packets carry the SDK's own
    per-frame pts (monotonic us, supplied online).  Requires
    `capture.ve_online` on the `isp-mpp` capture; Rust derives
    `sensor_id = videoN % 4`, `bk_id = N / 4` from the capture device
    (overridable via `online_sensor_id`/`online_bk_id`), and
    `online_share_buf_num` must match the capture side's
    `ve_online_share_buf_num` (1 = BK_ONE_BUFFER, 2 = BK_TWO_BUFFER).
    `bVcuOn=1` + `bVcuAutoMode=1` is set unconditionally like eyesee-mpp:
    without it the SDK's OnlineVenc thread segfaults (verified on-device).
    Online H.264 and H.265 are both board-verified on 64-bit V861
    (720p120 `ve_online`, multi-hour soaks clean, zero decode errors).

    Two deep on-device fixes live in `native-pipeline/v861/` and `encoder_cedar_mpp.cpp`:
    - **Thread stack size** (`build-rv64-sysroot.sh` +
      `vencoder-v861-thread-stack.patch`): the SDK's OnlineVenc thread is
      created with the pthread default stack — 128 KiB under musl vs the
      8 MiB glibc/Tina default the SDK was developed on.  The e214 encoder
      compute path overruns it and silently corrupts neighbouring
      stacks/heap (random SIGSEGV in malloc/free/sem within seconds, worst
      for H.265).  The patch creates the thread with a 2 MiB stack and the
      script removes the prebuilt `libvencoder.a` (whose member is named
      `vencoder.c.o`, so `ar rs` with `vencoder.o` would leave the unpatched
      object in place and pull in undefined JPEG symbols) before creating a
      clean archive via `ar rcs` (backup kept as `.prebuilt`).  Re-run it
      whenever the cedar sysroot is rebuilt; `livehal/build.rs` tracks the
      sysroot `include`, `lib`, `include/vencoder.h`, `lib/libvencoder.a`,
      and `lib/libisp_mpp.a` (plus legacy `lib/libisp_v861.a`) via
      `rerun-if-changed`.
    - **Codec param ABI** (`encoder_cedar_mpp.cpp`): the sun252iw1
      `musl64/libvenc_h265.a` uses the current header's `VencH265Param` layout
      (compile-time checks pin LP64 `sizeof == 392`, `nBitrate@48`,
      `sRcParam@72`, `sGopParam@360` — `VencMBModeCtrl sQpMap` holds 3 pointers
      — matching `h265enc.c.o`; ILP32 uses `sizeof == 368`, `nBitrate@48`,
      `sRcParam@68`, `sGopParam@336`).  The older `isp_vencode/610` layout
      belongs to a different library; using it put the configured bitrate in
      `ol_adt_fps` and the GOP in `nBitrate`, breaking rate control.
      H.265 uses explicit `AW_CBR` + plain-P GOP (`AW_NORMALP`, no forward
      refs), with `nGopSize=2` independently of the IDR period; using the
      IDR period there produces invalid RPS/reference lists on this codec.
      H.264 deliberately keeps the header layout — applying the
      older 610 values stops periodic IDRs on e214 (verified), so H.264
      keeps its board-verified firmware rate/GOP behavior for now.
  - Both keep parameter sets out-of-band and prepend the cached Annex-B
    SPS/PPS (VPS/SPS/PPS for H.265) to IDRs only when the AU itself carries
    none (the online H.265 channel emits them in-band — duplicating them
    breaks decoders); H.264 is forced to High
    profile (the only one that yields a valid stream on the A733 VE family).
- `encoder-axera` (`encoder_axera.cpp`) is the Axera MSP VENC hardware encoder
  backend (AX620Q / AX620E / AX630C / AX650N; H.264 + H.265, CBR + VBR). It is
  architecture-independent (supports 32-bit ARMv7 uClibc/glibc and 64-bit
  AArch64 glibc) and falls back to a host-compilable stub when `AXERA_SYSROOT`
  (or `/opt/include/ax_venc_api.h` + `/opt/lib/libax_{venc,sys}.so`) is absent.
  A ref-counted process-global `AxeraRuntime` guards `AX_SYS_Init`/`AX_VENC_Init`
  and allocates free VENC channels (`0..15`) so multi-stream and pipeline
  rebuilds (tiers / on-demand) never collide; NV12 frames are copied into a
  dedicated non-cached CMM user pool (`AX_POOL_CreatePool`), submitted via
  `AX_VENC_SendFrame`, and drained on a dedicated `AX_VENC_GetStream` thread.
  Runtime bitrate retuning (`setBitrate`) uses `AX_VENC_GetRcParam` +
  `AX_VENC_SetRcParam`; IDR forcing uses `AX_VENC_RequestIDR`.
- Runtime encoder bitrate retuning (`EncoderBackend::setBitrate`) is
  supported by rkmpp, v4l2-m2m, cedar (both API generations), and axera — used
  by liveion's adaptive bitrate controller and tier API (see
  [liveion/AGENTS.md](../liveion/AGENTS.md)).
- `capture-mock` (`mock_capture.cpp`) synthesizes NV12 frames on a pacing
  thread — camera-free bring-up and regression testing of the hardware
  encoder backends (live777#519). It opens no device, emits CPU buffers only
  (`emitsDmabufFrames() == false`), and pairs with any encoder backend. The
  background pattern is selectable via `capture.pattern` (`smpte75` default,
  `snow`, `black`, `white`, `checkers`, `gradient`, `zone-plate`); every
  pattern carries a bouncing block, a 32-bit binary frame counter strip and a
  frame-number burn-in as verification overlays.
- `capture-isp-mpp` (`isp_mpp_capture.cpp`) is the Allwinner
  `libAWIspApi`/`libisp` VIN capture backend (e.g. V861 / sun252iw1).  A bare
  S_FMT + STREAMON is rejected by this pipeline, so unlike the A733 path
  (generic V4L2 + dlopen'd AWIspApi hooks) it is a self-contained backend on
  the Tina SDK libisp: `isp_md_open`/`isp_video_open` + `video_set_fmt` (the
  vendor S_INPUT/SET_VE_ONLINE/BUF_SHARE/S_PARM/S_FMT/COLOR_SPACE sequence) +
  REQBUFS/mmap in `init()` (buffer setup must happen BEFORE the cedar
  encoder init touches the same ion/CMA allocator), then in `start()`
  queue-all → STREAMON → `ispStart` (the ISP610 3A statistics thread starts
  AFTER STREAMON, mirroring awTuningApp's `start_video` → `select_isp`).
  NV12M only, CPU frames, `emitsDmabufFrames() == false`.  The libisp
  pieces come from `native-pipeline/v861/build-rv64-sysroot.sh` (compiles
  the SDK libisp sources with the Xuantie musl64 toolchain and stages them
  into `SUNXI_SYSROOT`; CMake merges the archives into
  `libisp_mpp_merged.a` like the cedar SDK).  Two driver quirks matter:
  the G_FMT plane geometry is stale state from earlier captures, so the
  backend derives the NV12M stride from the negotiated width (always
  tightly packed) and validates against the QUERYBUF plane sizes; and plane
  heights are 16-row aligned by the driver (1080p delivers 1088 rows — only
  the visible rows are exposed).  After `video_set_fmt`, the backend sets
  `VIDIOC_SET_TDMLBCRATIO` to `TDM_1_5_LBC` (argument `0`, 1.5:1 compression,
  `cmp_ratio=683`); the kernel's more aggressive 2.6:1 / 2.0:1 defaults
  overflowed on high-contrast scenes with `tdm0 rx0 lbc error` RX resets at
  720p120.  The older libisp UAPI header lacks this ioctl, so its
  private+52/int definition is local to the backend.
  The ISP tuning loads
  `/tmp/isp_test/color/isp_param_config.bin` when present (deploy the
  sensor's iq bin there) and falls back to the compiled-in
  `ov13850_mipi_isp610` header config otherwise.  `capture.ve_online`
  switches the backend to online-channel mode: `video_set_fmt` passes
  `ve_online_en` + `dma_buf_num` (BK_ONE/BK_TWO) through the vendor
  sequence (VIDIOC_SET_VE_ONLINE, libisp orders it after S_INPUT and
  before S_PARM), the VIN driver clamps REQBUFS to the shared-buffer
  count, and queue-all + STREAMON + `ispStart` run already in `init()`
  (BEFORE the encoder init — `VencStart` starts the online encode
  immediately, and `isp_init` racing the encoder's per-frame ion
  allocation crashed on-device; the smartIPC ordering is ISP first).
  `start()` then only flips state — no capture thread and no CPU frames,
  because the CSIC BK write-back DMA rewrites the shared buffer(s) and
  the cedar encoder's online channel pulls frames in hardware.

## Cross-Compilation

`Cross.toml` configures `cross` images for `aarch64-unknown-linux-gnu` and
`armv7-unknown-linux-gnueabihf`. Per-platform cross images are published to
ghcr with the sysroot baked in; `*_SYSROOT` env vars override them with a
device-pulled sysroot when developing locally:

- Rockchip RKMPP (RK3588, RV1126B):
  `ghcr.io/binbat/crossbuilder-aarch64-rkmpp:latest` (sysroot at
  `/opt/rkmpp-sysroot`), or set `RKMPP_SYSROOT`.
- Raspberry Pi: `ghcr.io/binbat/crossbuilder-aarch64-rpi:latest`, or set
  `RPI_SYSROOT`. The image includes `libasound2-dev:arm64` for
  `capture-alsa`; use a device-pulled sysroot when the target requires a
  different camera ABI.
- RDK X5: set `RDK_SYSROOT` (no published image).
- Allwinner A733 / sun60iw2 (Orange Pi Zero 3W): no published image (the
  cedar SDK is device-only); set `SUNXI_SYSROOT` to a device-extracted
  sysroot, build the `docker/Dockerfile.cross-aarch64-sunxi` image from it,
  or build natively on the device (the system-installed SDK is auto-detected
  via `/usr/include/vencoder.h`). Recipe: `just cedar-cross-build`.
- Allwinner V861 / sun252iw1 (Avaota F2, riscv64): `SUNXI_SYSROOT` points at
  the flat cedar + libisp sysroot (`{SUNXI_SYSROOT}/include` + `/lib` with the
  ELF64 musl64 STATIC archives).  The archives carry circular
  cross-references, so CMake merges them into `libcedar_mpp_merged.a` and
  `libisp_mpp_merged.a` (ld re-scans an archive's index to a fixpoint, unlike
  cross-archive resolution) — cargo cannot emit `--start-group` from a
  dependency build script, so this is the link strategy; `cedarc_log_stub.c`
  supplies `log_printf` (Allwinner liblog), which has no provider in a static
  link.  `riscv64gc-unknown-linux-musl` has native 64-bit atomics and native
  `ring` / `time64` musl support, so no external crate patches or
  `portable-atomic` are needed; build with nightly `-Zbuild-std=std,panic_abort`
  and the Xuantie rv64 musl toolchain (`lp64d` double-float ABI):

  ```bash
  # 1. Build libisp_mpp.a, copy musl64 + Cedar archives, and patch libvencoder.a
  ./livehal/native-pipeline/v861/build-rv64-sysroot.sh \
    /path/to/tina-v861-rv64 /path/to/v861-cedar-sysroot-rv64

  TC=/path/to/Xuantie-900-gcc-linux-6.6.36-musl64-x86_64-V3.3.0/bin
  export PATH="$TC:$PATH"
  export SUNXI_SYSROOT=/path/to/v861-cedar-sysroot-rv64
  export CC_riscv64gc_unknown_linux_musl="$TC/riscv64-unknown-linux-musl-gcc"
  export CXX_riscv64gc_unknown_linux_musl="$TC/riscv64-unknown-linux-musl-g++"
  export AR_riscv64gc_unknown_linux_musl="$TC/riscv64-unknown-linux-musl-ar"
  export CARGO_TARGET_RISCV64GC_UNKNOWN_LINUX_MUSL_LINKER="$TC/riscv64-unknown-linux-musl-gcc"
  export RUSTFLAGS="-C target-feature=+crt-static -C link-self-contained=no"

  cargo +nightly build --target riscv64gc-unknown-linux-musl \
    -Zbuild-std=std,panic_abort --release --bin live777 \
    --no-default-features --features capture-isp-mpp,encoder-cedar,rtsp,webui
  "$TC/riscv64-unknown-linux-musl-strip" \
    -o live777-online-rv64 target/riscv64gc-unknown-linux-musl/release/live777
  ```

  Swap `capture-isp-mpp` for `capture-mock` for camera-free encoder testing.
  `build-rv64-sysroot.sh` also accepts an optional `XUANTIE_TC` env override
  and a third argument pointing at an alternate thread-stack patch.  On the
  board, deploy the sensor's ISP tuning bin to
  `/tmp/isp_test/color/isp_param_config.bin` before starting (the ISP otherwise
  falls back to the compiled-in `ov13850_mipi_isp610` header config), and mind
  the 64 MB RAM (~17.3 MiB stripped binary, ~23 MiB RSS at 720p120 online).
  The capture backend string is `"isp-mpp"`.

  On-device gotchas verified during bring-up: `VencSetCallbacks` stores the
  `VencCbType` POINTER (no copy) — it must live as long as the encoder; and
  `VENC_IndexParamForceKeyFrame` dereferences its payload — pass `&int`, not
  NULL like the SDK demo's (never-executed) example code.

  `-C link-self-contained=no` makes rustc take the CRT startup objects from
  the toolchain, and `build.rs` shims the toolchain's `libgcc_eh.a` as
  `libunwind.a` (rustc's musl std links `-lunwind`; the Xuantie toolchain has
  none) and switches the C++ stdlib to a static link under `crt-static` —
  both use `resolve_cross_c_compiler` (`CARGO_TARGET_*_LINKER` → `CC_<target>`
  / `TARGET_CC` → `PATH` lookup including RISC-V `gc`-stripped prefixes such
  as `riscv64-unknown-linux-musl-gcc`).  When `CC_<target>`/`CXX_<target>` are
  unset, `build.rs` passes the derived C/C++ compilers (and sibling `ar` /
  `ranlib`) to both CMake defines and `cmake::Config::init_c_cfg` /
  `init_cxx_cfg` so `cc-rs` never falls back to probing host compilers.  Both
  `build.rs` and `CMakeLists.txt` verify the full static archive (or shared
  library) set before enabling `SUNXI_HAS_CEDAR_SDK` /
  `SUNXI_HAS_ISP_MPP_SDK`, falling back cleanly to the host-compilable stubs
  when a sysroot is incomplete or `/usr/include/vencoder.h` is a
  `libcedarc_mpp` header without `SUNXI_SYSROOT`.

Example:

```bash
CROSS_TARGET_AARCH64_UNKNOWN_LINUX_GNU_IMAGE=ghcr.io/binbat/crossbuilder-aarch64-rpi:latest \
  cross build --target aarch64-unknown-linux-gnu \
  --bin live777 --release \
  --no-default-features --features native-rpi,webui

# Rockchip RKMPP (RK3588, RV1126B), using the published cross image
CROSS_TARGET_AARCH64_UNKNOWN_LINUX_GNU_IMAGE=ghcr.io/binbat/crossbuilder-aarch64-rkmpp:latest \
  cross build --target aarch64-unknown-linux-gnu \
  --bin live777 --release \
  --no-default-features --features native-rkmpp,webui
```

- Axera AX620Q / AX620E (Axera Pi Zero, 32-bit ARMv7 hard-float uClibc): stage
  the flat MSP sysroot
  (`include/` + `lib/libax_{venc,sys,ivps,proton,engine,interpreter}.so`)
  with `livehal/native-pipeline/axera/build-ax620q-sysroot.sh`, then cross-build
  with nightly `-Zbuild-std=std,panic_abort` and the vendor uClibc toolchain
  (`arm-AX620E-linux-uclibcgnueabihf`):

  ```bash
  ./livehal/native-pipeline/axera/build-ax620q-sysroot.sh \
    /path/to/ax620q_bsp_sdk/msp/out/arm_uclibc /path/to/ax620q-sysroot \
    /path/to/board-opt-lib

  TC=/path/to/arm-AX620E-linux-uclibcgnueabihf/bin
  export PATH="$TC:$PATH"
  export AXERA_SYSROOT=/path/to/ax620q-sysroot
  export CC_armv7_unknown_linux_uclibceabihf="$TC/arm-AX620E-linux-uclibcgnueabihf-gcc"
  export CXX_armv7_unknown_linux_uclibceabihf="$TC/arm-AX620E-linux-uclibcgnueabihf-g++"
  export AR_armv7_unknown_linux_uclibceabihf="$TC/arm-AX620E-linux-uclibcgnueabihf-ar"
  export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_UCLIBCEABIHF_LINKER="$TC/arm-AX620E-linux-uclibcgnueabihf-gcc"
  export RUSTFLAGS="-C link-arg=-Wl,-rpath,/opt/lib"

  cargo +nightly build --target armv7-unknown-linux-uclibceabihf \
    -Zbuild-std=std,panic_abort --release --bin live777 \
    --no-default-features --features capture-mock,encoder-axera,rtsp,webui
  ```

`build.rs` reads `RPI_SYSROOT`/`RDK_SYSROOT`/`RKMPP_SYSROOT`/`SUNXI_SYSROOT`/`AXERA_SYSROOT`
to configure `pkg-config` and linker paths.
