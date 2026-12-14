# livehal — Agent Guide

Notes for the native capture/encoder backend crate. The root
[AGENTS.md](../AGENTS.md) covers repo-wide conventions — read it first. When
you change behavior documented here, update this file.

## What Lives Here

- The C++ native pipeline (`native-pipeline/`) behind the capture/encoder
  features (`capture-libcamera`, `capture-v4l2`, `capture-mock`,
  `capture-v861`,
  `encoder-v4l2-m2m`, `encoder-rdk`, `encoder-rkmpp`, `encoder-cedar`);
  `native-source` is the required base feature. Native capture/encoder
  features require Linux.
- A pure-Rust audio path: `encoder-opus` (opus-rs, no C++ pipeline
  involvement) paired with the `sine` 440 Hz test-tone capture backend (no
  sound card — the test/CI path) or `capture-alsa` (ALSA microphone, Linux;
  implies `encoder-opus`).
- `encoder-cedar` is the Allwinner VE backend (H.264 + H.265), in two API
  generations selected at CMake configure time by sniffing the sysroot's
  `vencoder.h` for `VencCreate(`:
  - **A733/sun60iw2** (`encoder_cedar.cpp`, aarch64, shared-lib SDK):
    synchronous `VideoEncCreate`/`VideoEncodeOneFrame`; codec params are set
    BEFORE `VideoEncInit` (the SDK snapshots them into the parameter sets at
    init time).  It supports DMA-BUF zero-copy from the V4L2 NV12M capture
    via per-plane dma-buf → VE IOVA mapping cached per capture buffer — the
    SDK's `nShareBufFd` shortcut is not used because it assumes one
    contiguous dma-buf while VIN exports the two NV12M planes as separate
    dma-bufs.
  - **V861/sun252iw1** (`encoder_cedar_v2.cpp`, riscv32, static-lib SDK):
    asynchronous queue API — `VencCreate` → `VencInit` → codec params AFTER
    init (opposite of v1) → SPS/PPS via `VencGetParameter` →
    `VencAllocateInputBuf` ×4 → `VencSetCallbacks` → `VencStart`; per frame
    `VencQueueInputBuf` + a `VencDequeueOutputBuf` drain loop
    (`VENC_RESULT_BITSTREAM_IS_EMPTY` terminates, outputs lag ~1 frame) +
    `VencQueueOutputBuf` recycle.  Input buffers are recycled through an own
    free-list fed by the SDK's `InputBufferDone` callback (matched by
    `pAddrVirY`).  CPU-copy input only: the async API invalidates v1's
    "VE finished at submit() return" release contract, so dma-buf zero-copy
    is deferred (DmaBuf frames fall back to the copy path).
    Online channel mode (`EncoderSpec.online_channel`, V861 only):
    `VencBaseConfig.bOnlineChannel=1` with `sensor_id`/`bk_id` matching the
    VI node (the CSI BK write-back DMA fills a shared buffer the venclib
    picks up via the CSI hist registers), `nOnlineShareBufNum` shared
    buffers.  No input buffers, no `InputBufferDone`, no `submit()` — a
    drain thread polls `VencDequeueOutputBuf` at ~quarter-frame interval
    and applies pending keyframe requests; packets carry the SDK's own
    per-frame pts (monotonic us, supplied online).  Requires
    `capture.ve_online` on the v861 capture; Rust derives
    `sensor_id = videoN % 4`, `bk_id = N / 4` from the capture device
    (overridable via `online_sensor_id`/`online_bk_id`), and
    `online_share_buf_num` must match the capture side's
    `ve_online_share_buf_num` (1 = BK_ONE_BUFFER, 2 = BK_TWO_BUFFER).
    `bVcuOn=1` + `bVcuAutoMode=1` is set unconditionally like eyesee-mpp:
    without it the SDK's OnlineVenc thread segfaults (verified on-device).
    Online H.264 and H.265 are both board-verified (720p60 ≈ 58 fps wire,
    ~10% of one E907 core, multi-minute soaks clean, zero decode errors).

    Two deep on-device fixes live in `native-pipeline/v861/`:
    - **Thread stack size** (`build-vencoder-sysroot.sh` +
      `vencoder-v861-thread-stack.patch`): the SDK's OnlineVenc thread is
      created with the pthread default stack — 128 KiB under musl vs the
      8 MiB glibc/Tina default the SDK was developed on.  The e214 encoder
      compute path overruns it and silently corrupts neighbouring
      stacks/heap (random SIGSEGV in malloc/free/sem within seconds, worst
      for H.265).  The patch creates the thread with a 2 MiB stack and the
      script rebuilds the sysroot's `libvencoder.a` from the SDK source
      (replacing the prebuilt; backup kept as `.prebuilt`).  Re-run it
      whenever the cedar sysroot is rebuilt; `livehal/build.rs` tracks the
      sysroot `vencoder.h` / `libvencoder.a` / `libisp_v861.a` via
      `rerun-if-changed`.
    - **Codec param ABI** (`encoder_cedar_v2.cpp`): the sun252iw1
      `library/musl/libvenc_h265.a` uses the current header's
      `VencH265Param` layout (compile-time checks pin `nBitrate` at 48,
      `sRcParam` at 68 and `sGopParam` at 336, matching the codec's
      `h265enc.S`).  The older `isp_vencode/610` layout belongs to a
      different library; using it put the configured bitrate in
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
- Runtime encoder bitrate retuning (`EncoderBackend::setBitrate`) is
  supported by rkmpp, v4l2-m2m and cedar (both API generations) — used by
  liveion's adaptive bitrate controller and tier API (see
  [liveion/AGENTS.md](../liveion/AGENTS.md)).
- `capture-mock` (`mock_capture.cpp`) synthesizes NV12 frames on a pacing
  thread — camera-free bring-up and regression testing of the hardware
  encoder backends (live777#519). It opens no device, emits CPU buffers only
  (`emitsDmabufFrames() == false`), and pairs with any encoder backend. The
  background pattern is selectable via `capture.pattern` (`smpte75` default,
  `snow`, `black`, `white`, `checkers`, `gradient`, `zone-plate`); every
  pattern carries a bouncing block, a 32-bit binary frame counter strip and a
  frame-number burn-in as verification overlays.
- `capture-v861` (`v861_capture.cpp`) is the Allwinner V861 / sun252iw1
  (Avaota F2, riscv32) VIN capture backend.  A bare S_FMT + STREAMON is
  rejected by this pipeline, so unlike the A733 path (generic V4L2 +
  dlopen'd AWIspApi hooks) it is a self-contained backend on the Tina SDK
  libisp: `isp_md_open`/`isp_video_open` + `video_set_fmt` (the vendor
  S_INPUT/SET_VE_ONLINE/BUF_SHARE/S_PARM/S_FMT/COLOR_SPACE sequence) +
  REQBUFS/mmap in `init()` (buffer setup must happen BEFORE the cedar
  encoder init touches the same ion/CMA allocator), then in `start()`
  queue-all → STREAMON → `ispStart` (the ISP610 3A statistics thread starts
  AFTER STREAMON, mirroring awTuningApp's `start_video` → `select_isp`).
  NV12M only, CPU frames, `emitsDmabufFrames() == false`.  The libisp
  pieces come from `native-pipeline/v861/build-libisp-sysroot.sh` (compiles
  the SDK libisp sources with the Xuantie musl toolchain and stages them
  into `SUNXI_SYSROOT`; CMake merges the archives into
  `libisp_v861_merged.a` like the cedar SDK).  Two driver quirks matter:
  the G_FMT plane geometry is stale state from earlier captures, so the
  backend derives the NV12M stride from the negotiated width (always
  tightly packed) and validates against the QUERYBUF plane sizes; and plane
  heights are 16-row aligned by the driver (1080p delivers 1088 rows — only
  the visible rows are exposed).  After `video_set_fmt`, the backend sets
  `VIDIOC_SET_TDMLBCRATIO` to `TDM_2_0_LBC` (the SDK realtime-capture
  default); the kernel's more aggressive 2.6:1 default caused periodic
  `tdm0 rx0 lbc error` RX resets at 720p120.  The older libisp UAPI header
  lacks this ioctl, so its private+52/int definition is local to the backend.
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
- Allwinner V861 / sun252iw1 (Avaota F2, riscv32): `SUNXI_SYSROOT` points at
  the flat cedar sysroot (`{SUNXI_SYSROOT}/include` + `/lib` with the
  prebuilt STATIC archives).  The archives carry circular cross-references,
  so CMake merges them into a single `libcedar_v861_merged.a` (ld re-scans an
  archive's index to a fixpoint, unlike cross-archive resolution) — cargo
  cannot emit `--start-group` from a dependency build script, so this is the
  link strategy; `cedarc_log_stub.c` supplies `log_printf` (Allwinner liblog)
  which no provider exists for in a static link.  `riscv32gc-unknown-linux-musl`
  has no rustup std — build with nightly `-Zbuild-std` and a Xuantie rv32 musl
  toolchain (ilp32d double-float ABI, matching rust's riscv32gc):

  ```bash
  # 1. Stage patched riscv32 dependencies once (ring, rtc-rtp, prometheus, opendal)
  ./livehal/native-pipeline/v861/prepare-rv32-patches.sh /tmp/v861-patches
  # 2. Build the patched libvencoder.a + libisp into SUNXI_SYSROOT
  ./livehal/native-pipeline/v861/build-libisp-sysroot.sh /path/to/tina-sdk /path/to/xuantie-tc /path/to/v861-cedar-sysroot
  ./livehal/native-pipeline/v861/build-vencoder-sysroot.sh /path/to/tina-sdk /path/to/xuantie-tc /path/to/v861-cedar-sysroot

  TC=/path/to/Xuantie-900-gcc-linux-6.6.36-musl32-x86_64-V3.3.0/bin
  CARGO_TARGET_RISCV32GC_UNKNOWN_LINUX_MUSL_LINKER=$TC/riscv32-unknown-linux-musl-gcc \
  CARGO_CFG_LIBC_UNSTABLE_MUSL_V1_2_3=1 CARGO_CFG_LIBC_UNSTABLE_MUSL_V1_2=1 \
  RUSTFLAGS="-C target-feature=+crt-static -C link-self-contained=no" \
  SUNXI_SYSROOT=/path/to/v861-cedar-sysroot \
  cargo +nightly build --config /tmp/v861-patches/cargo-config.toml \
    -Zbuild-std --target riscv32gc-unknown-linux-musl \
    --release --bin live777 --bin whepfrom \
    --no-default-features --features capture-mock,encoder-cedar
  ```

  For the real-camera build swap `capture-mock` for `capture-v861` (e.g.
  `--features capture-v861,encoder-cedar,rtsp`).  That additionally needs the
  libisp sysroot pieces, staged once into the same `SUNXI_SYSROOT` by
  `native-pipeline/v861/build-libisp-sysroot.sh` (arguments: Tina SDK dir,
  Xuantie toolchain dir, sysroot dir).  CMake merges `libisp_v861.a` + the
  prebuilt musl `libisp_<algo>.a` archives into `libisp_v861_merged.a` with
  the same single-archive trick as the cedar SDK.  On the board, deploy the
  sensor's ISP tuning bin to `/tmp/isp_test/color/isp_param_config.bin`
  before starting (the ISP otherwise falls back to the compiled-in
  `ov13850_mipi_isp610` header config), and mind the 64 MB RAM: the stripped
  binary is ~17 MB and runs ~39 MB RSS at 1080p — keep tmpfs deployments
  lean (2 V4L2 capture buffers are granted when memory is tight; the
  pipeline still runs).  The capture backend string is `"v861"`.

  `CARGO_CFG_LIBC_UNSTABLE_MUSL_V1_2_3=1` is NOT optional: libc < 0.2.190
  (std's pinned copy under `-Zbuild-std`) does not auto-detect riscv32 as a
  musl ≥1.2 target, so it silently picks the time32 `struct stat` (104 bytes)
  while the Xuantie musl 1.2.5 on the device writes 128 bytes — the 24-byte
  overflow clobbers the stack and the process dies with pc/ra = 0 on the
  first `stat()` (e.g. `Path::try_exists` on the config file).  The env var
  forces the time64 layout.  libc's build.rs does not declare
  rerun-if-env-changed for it: after toggling, wipe
  `target/riscv32gc-unknown-linux-musl` or the stale objects are reused.
  On-device gotchas verified during bring-up: `VencSetCallbacks` stores the
  `VencCbType` POINTER (no copy) — it must live as long as the encoder; and
  `VENC_IndexParamForceKeyFrame` dereferences its payload — pass `&int`, not
  NULL like the SDK demo's (never-executed) example code.

  `-C link-self-contained=no` makes rustc take the CRT startup objects from
  the toolchain (rust ships no self-contained musl CRT for this tier-3
  target), and build.rs shims the toolchain's `libgcc_eh.a` as `libunwind.a`
  (rustc's musl std links `-lunwind`; the Xuantie toolchain has none) and
  switches the C++ stdlib to a static link under crt-static — both keyed off
  the `CARGO_TARGET_*_LINKER` env var, so the recipe above is complete.
  build.rs also derives the C/C++ compilers for the CMake side from that
  linker (the `-gcc` → `-g++` sibling) when `CC_<target>`/`CXX_<target>` are
  unset; strip with the toolchain's `riscv32-unknown-linux-musl-strip`.
  `livehal/native-pipeline/v861/prepare-rv32-patches.sh <out-dir>` stages
  patched copies of four crates.io crates from Cargo's registry cache using
  tiny unified diffs in `livehal/native-pipeline/v861/patches/` and writes
  `<out-dir>/cargo-config.toml` (`[patch.crates-io]`, passed via `--config`):
  - `ring` — upstream 0.17 has no riscv32 target detection
    (`include/ring-core/target.h` never sets `OPENSSL_32_BIT` for
    `__riscv_xlen == 32`); `ring-riscv32.patch` adds it (needed by rustls/rtc).
  - `rtc-rtp`, `prometheus`, `opendal` — use `std` `AtomicU64`/`AtomicI64`,
    which riscv32 lacks (max-atomic-width = 32); the patch files (and the
    in-tree livetwo/liveion/root `AtomicU64` uses) switch to
    `portable-atomic`, whose global-lock fallback covers 64-bit ops on
    targets with 32-bit CAS.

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

`build.rs` reads `RPI_SYSROOT`/`RDK_SYSROOT`/`RKMPP_SYSROOT`/`SUNXI_SYSROOT`
to configure `pkg-config` and linker paths.
