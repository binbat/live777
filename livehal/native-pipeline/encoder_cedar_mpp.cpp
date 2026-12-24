//! Allwinner cedar VE hardware video encoder backend — V861 / sun252iw1
//! (riscv64, e.g. Avaota F2), the libcedarc_mpp (`USE_VENCODER_VERSION_2`)
//! queue-based cedar API generation.
//!
//! Supports H.264 and H.265.  Unlike the A733/sun60iw2 libcedarc API
//! (encoder_cedar.cpp: synchronous VideoEncCreate/VideoEncodeOneFrame), the
//! V861 libcedarc_mpp SDK is asynchronous and queue-based:
//!   VencCreate -> VencInit -> VencSetParameter(codec params AFTER init,
//!   opposite of libcedarc) -> VencGetParameter(SPS/PPS) ->
//!   VencAllocateInputBuf x4 -> VencSetCallbacks -> VencStart, then per frame
//!   VencQueueInputBuf + VencDequeueOutputBuf drain loop
//!   (VENC_RESULT_BITSTREAM_IS_EMPTY terminates) + VencQueueOutputBuf recycle.
//! Input buffers are allocated once and recycled through an own free-list fed
//! by the SDK's InputBufferDone callback (matched by pAddrVirY).
//!
//! The VE consumes input asynchronously, so a dma-buf frame CANNOT be
//! released when submit() returns (libcedarc's synchronous contract does not
//! hold).  Zero-copy via VencGetVeIommuAddr is therefore deferred: DmaBuf
//! frames take the CPU-copy path like any CPU frame and are released at
//! submit() return.  Future work: hold armed dma-buf frames per input slot and
//! release them from InputBufferDone.
//!
//! Online channel mode (cfg.online_channel, EncoderConfig): instead of CPU
//! input buffers the VE binds to the CSI online channel — the CSIC BK
//! write-back DMA (paired with an isp-mpp capture running VIDIOC_SET_VE_ONLINE
//! on the same video node) writes frames into a shared physical buffer, and
//! the venclib picks them up by polling the CSI hist registers, matched by
//! VencBaseConfig.sensor_id/bk_id.  No VencAllocateInputBuf, no
//! InputBufferDone, no submit(): a drain thread polls
//! VencDequeueOutputBuf/VencQueueOutputBuf (VENC_RESULT_BITSTREAM_IS_EMPTY
//! boundary, ~quarter-frame interval) and packets carry the SDK's own
//! per-frame pts (monotonic us, supplied online).  `bVcuOn=1` is required:
//! without it the SDK's OnlineVenc thread segfaults (verified on-device).
//!
//! The real SDK implementation is compiled only when SUNXI_HAS_CEDAR_SDK is
//! defined by CMake (i.e. SUNXI_SYSROOT supplies vencoder.h); without the SDK
//! headers this translation unit falls back to a self-contained stub, so the
//! skeleton still builds on any host (CI / no-sysroot checks).  CMake selects
//! this file over encoder_cedar.cpp when the sysroot's vencoder.h declares
//! VencCreate (the libcedarc_mpp API marker).
//!
//! Reference: the lifecycle below mirrors the board-verified smoke test
//! (90-frame 720p H.264 encode on real V861 hardware).

#include "include/encoder_backend.h"
#include "include/sunxi_mpp_validate.h"

#include <algorithm>
#include <array>
#include <atomic>
#include <climits>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <condition_variable>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

#if defined(SUNXI_HAS_CEDAR_SDK)
#include <vencoder.h>
#include <memoryAdapter.h>
#include <veAdapter.h>
#include "include/latency_stats.h"  // monotonic_now_us (online-channel pts)
#endif

namespace {

#if defined(SUNXI_HAS_CEDAR_SDK)
// ---------------------------------------------------------------------------
// H.264/H.265 Annex-B NAL flags — identical logic to encoder_cedar.cpp (kept
// local: exactly one of the two files is ever compiled).
// ---------------------------------------------------------------------------
bool is_annex_b_start_code(const uint8_t* data, size_t pos, size_t len,
                            size_t* start_len) {
    if (pos + 4 <= len && data[pos] == 0 && data[pos + 1] == 0 &&
        data[pos + 2] == 0 && data[pos + 3] == 1) {
        *start_len = 4;
        return true;
    }
    if (pos + 3 <= len && data[pos] == 0 && data[pos + 1] == 0 && data[pos + 2] == 1) {
        *start_len = 3;
        return true;
    }
    return false;
}

uint32_t detect_h264_flags(const uint8_t* data, size_t len) {
    uint32_t flags = 0;
    size_t pos = 0;
    while (pos < len) {
        size_t start_len = 0;
        if (!is_annex_b_start_code(data, pos, len, &start_len)) {
            ++pos;
            continue;
        }
        const size_t nal_start = pos + start_len;
        if (nal_start >= len) break;
        const uint8_t nal_type = data[nal_start] & 0x1F;
        if (nal_type == 5) {
            flags |= static_cast<uint32_t>(EncodedKeyframe);
        } else if (nal_type == 7 || nal_type == 8) {
            flags |= static_cast<uint32_t>(EncodedConfig);
        }
        pos = nal_start;
    }
    return flags;
}

// H.265 Annex-B: NAL type is (byte >> 1) & 0x3F. IDR_W_RADL/IDR_N_LP = 19/20,
// VPS/SPS/PPS = 32/33/34.
uint32_t detect_h265_flags(const uint8_t* data, size_t len) {
    uint32_t flags = 0;
    size_t pos = 0;
    while (pos < len) {
        size_t start_len = 0;
        if (!is_annex_b_start_code(data, pos, len, &start_len)) {
            ++pos;
            continue;
        }
        const size_t nal_start = pos + start_len;
        if (nal_start >= len) break;
        const uint8_t nal_type = (data[nal_start] >> 1) & 0x3F;
        if (nal_type == 19 || nal_type == 20) {
            flags |= static_cast<uint32_t>(EncodedKeyframe);
        } else if (nal_type >= 32 && nal_type <= 34) {
            flags |= static_cast<uint32_t>(EncodedConfig);
        }
        pos = nal_start;
    }
    return flags;
}

// Copy one NV12 plane row-by-row, tolerating a capture stride that differs
// from the encoder's 16-aligned stride.
void copy_plane(uint8_t* dst, uint32_t dst_stride, const uint8_t* src,
                uint32_t src_stride, uint32_t width, uint32_t rows) {
    for (uint32_t row = 0; row < rows; ++row) {
        std::memcpy(dst + static_cast<size_t>(row) * dst_stride,
                    src + static_cast<size_t>(row) * src_stride, width);
    }
}

// The sun252iw1 musl H.265 codec reads the header-layout ABI (verified in
// h265enc.c.o): LP64 uses size=392, nBitrate@48, sRcParam@72, sGopParam@360
// (VencMBModeCtrl sQpMap holds 3 pointers); ILP32 uses size=368, nBitrate@48,
// sRcParam@68, sGopParam@336.  The older layout under isp_vencode/610 belongs
// to a different libvenc_h265.a.
static_assert(
    (sizeof(void*) == 8 && sizeof(VencH265Param) == 392
     && offsetof(VencH265Param, nBitrate) == 48
     && offsetof(VencH265Param, sRcParam) == 72
     && offsetof(VencH265Param, sGopParam) == 360)
        || (sizeof(void*) == 4 && sizeof(VencH265Param) == 368
            && offsetof(VencH265Param, nBitrate) == 48
            && offsetof(VencH265Param, sRcParam) == 68
            && offsetof(VencH265Param, sGopParam) == 336),
    "VencH265Param must match the sun252iw1 codec ABI");

class CedarMppEncoder : public EncoderBackend {
public:
    ~CedarMppEncoder() override { stop(); }

    bool init(const EncoderConfig& cfg, std::string* err) override {
        width_ = cfg.width;
        height_ = cfg.height;
        fps_ = cfg.fps;
        codec_ = cfg.codec;
        online_ = cfg.online_channel;
        if (!validate_cedar_mpp_geometry(width_, height_, fps_, err)) {
            return false;
        }
        stride_ = (width_ + 15u) & ~15u;
        // The VE reads input buffers in 16-row units: a height that is not
        // 16-aligned (e.g. 1080) with an exactly-sized buffer hangs the VE on
        // A733 (verified there: 1080 fails, 1088 works).  Allocate with the
        // aligned height; the padding rows are neutral-filled at submit time.
        alloc_height_ = (height_ + 15u) & ~15u;

        if (codec_ != VideoCodec::H264 && codec_ != VideoCodec::H265) {
            if (err) *err = "cedar-mpp backend supports H.264 and H.265 only";
            return false;
        }
        if (cfg.input_format != RawPixelFormat::Nv12) {
            if (err) *err = "cedar-mpp backend expects NV12 input (RawPixelFormat::Nv12)";
            return false;
        }
        if (cfg.bitrate == 0 || cfg.bitrate > static_cast<uint32_t>(INT32_MAX)) {
            if (err) *err = "cedar-mpp: bitrate out of signed 32-bit range";
            return false;
        }
        const char* enc_age_env = std::getenv("LIVE777_CEDAR_ENC_AGE");
        enc_age_enabled_ = (enc_age_env && std::strcmp(enc_age_env, "1") == 0);
        if (online_) {
            online_sensor_id_ = cfg.online_sensor_id;
            online_bk_id_ = cfg.online_bk_id;
            online_share_buf_num_ = cfg.online_share_buf_num;
            if (online_share_buf_num_ != 1 && online_share_buf_num_ != 2) {
                if (err) {
                    *err = "cedar-mpp: online_share_buf_num must be 1 or 2, got "
                           + std::to_string(online_share_buf_num_);
                }
                return false;
            }
            // No input frames are queued online; output carries the SDK's
            // own per-frame pts (verified on-device).
        }

        enc_ = VencCreate(codec_ == VideoCodec::H265 ? VENC_CODEC_H265
                                                     : VENC_CODEC_H264);
        if (!enc_) {
            if (err) *err = "cedar-mpp: VencCreate failed";
            return false;
        }

        VencBaseConfig base{};
        base.nInputWidth = width_;
        base.nInputHeight = height_;
        base.nDstWidth = width_;
        base.nDstHeight = height_;
        base.nStride = stride_;
        base.eInputFormat = VENC_PIXEL_YUV420SP;  // NV12
        base.memops = MemAdapterGetOpsS();        // libMemAdapter
        if (!base.memops || CdcMemOpen(base.memops) != 0) {
            if (err) *err = "cedar-mpp: MemAdapterGetOpsS/CdcMemOpen failed";
            destroy();
            return false;
        }
        memops_ = base.memops;
        base.veOpsS = GetVeOpsS(0);  // libVE, generic VE ops
        base.pVeOpsSelf = nullptr;
        // eyesee-mpp unconditionally enables the VCU for both online and
        // offline encoders ("always enable vcu for multi online and offline
        // encoder").  bVcuOn=0 crashes the SDK's OnlineVenc thread
        // on-device (mq==NULL in CdcMessageQueueWaitMessage), verified for
        // both the online and offline channels.
        base.bVcuOn = 1;
        base.bVcuAutoMode = 1;
        // Online mode feeds the VE through the driver's streaming channel.
        // bOnlineChannel=0: CPU input buffers (proven on-device).
        // bOnlineChannel=1: the CSI BK write-back DMA feeds the VE directly —
        // sensor_id/bk_id match the frame source in the CSI hist registers.
        base.bOnlineMode = 1;
        base.bOnlineChannel = online_ ? 1 : 0;
        if (online_) {
            base.sensor_id = online_sensor_id_;
            base.bk_id = online_bk_id_;
            base.nOnlineShareBufNum = online_share_buf_num_;
        }

        if (VencInit(enc_, &base) != 0) {
            if (err) *err = "cedar-mpp: VencInit failed";
            destroy();
            return false;
        }

        // libcedarc_mpp snapshots the codec parameters when they are SET, not
        // at init: configure them AFTER VencInit (the opposite order of the
        // A733 libcedarc SDK, which snapshots at VideoEncInit).  The SPS/PPS
        // read below reflects these values.
        if (codec_ == VideoCodec::H265) {
            if (!setup_h265(cfg, err)) {
                destroy();
                return false;
            }
        } else {
            if (!setup_h264(cfg, err)) {
                destroy();
                return false;
            }
        }

        // VBV sized for ~4 s of stream at the target bitrate, floored at
        // 4 MiB (the vendor sample uses ~3.5 MB; the extra headroom absorbs
        // drain-thread hiccups so the online scheduler never sees BSbuf full)
        // and capped at 8 MiB to protect the SoC's small RAM.
        unsigned int vbv = static_cast<unsigned int>(cfg.bitrate / 8) * 4;
        vbv = vbv < (4u << 20) ? (4u << 20) : (vbv > (8u << 20) ? (8u << 20) : vbv);
        if (VencSetParameter(enc_, VENC_IndexParamSetVbvSize, &vbv) != 0) {
            std::fprintf(stderr, "[CedarMppEncoder] WARNING: set VbvSize failed\n");
        }

        // cedar emits the parameter sets out-of-band and does NOT prepend
        // them to IDR frames.  Cache the Annex-B header and prepend it to
        // every keyframe so a WHEP subscriber can initialise its decoder at
        // any join point.  H.264: SPS/PPS; H.265: VPS/SPS/PPS.
        const int header_index = codec_ == VideoCodec::H265
                                     ? VENC_IndexParamH265Header
                                     : VENC_IndexParamH264SPSPPS;
        VencHeaderData header{};
        if (VencGetParameter(enc_, header_index, &header) == 0
            && header.pBuffer && header.nLength > 0 && header.nLength <= 4096) {
            sps_pps_.assign(header.pBuffer, header.pBuffer + header.nLength);
            std::fprintf(stderr, "[CedarMppEncoder] cached %s header: %zu bytes\n",
                         codec_ == VideoCodec::H265 ? "VPS/SPS/PPS" : "SPS/PPS",
                         sps_pps_.size());
        } else {
            std::fprintf(stderr,
                         "[CedarMppEncoder] WARNING: could not read parameter-set "
                         "header; in-band keyframes will lack parameter sets\n");
        }

        // SDK-allocated input frames, recycled via the InputBufferDone
        // callback into our free-list (the SDK never hands them back by
        // itself on libcedarc_mpp).  Online channel: no input buffers at all —
        // the CSI BK DMA feeds the VE through the shared online buffer.
        if (!online_) {
            VencAllocateBufferParam ab{};
            ab.nBufferNum = kInputBufferCount;
            ab.nSizeY = stride_ * alloc_height_;
            ab.nSizeC = stride_ * alloc_height_ / 2;
            for (InputSlot& slot : slots_) {
                if (VencAllocateInputBuf(enc_, &ab, &slot.buf) != 0
                    || !slot.buf.pAddrVirY || !slot.buf.pAddrVirC) {
                    if (err) *err = "cedar-mpp: VencAllocateInputBuf failed";
                    destroy();
                    return false;
                }
            }
        }

        // The SDK keeps the pointer (no copy): the VencCbType must outlive
        // init() — a stack local dies on return and the SDK's worker thread
        // later jumps through the clobbered pointer (verified on-device:
        // vcs_intListen/OnlineVenc SIGSEGV ~0.5 s into streaming).  Online
        // has no input buffers to recycle, but a no-op InputBufferDone is
        // still registered: the SDK's online thread calls it per frame and
        // warns when it's NULL.
        cb_.EventHandler = &CedarMppEncoder::on_event;
        cb_.InputBufferDone = &CedarMppEncoder::on_input_done;
        VencSetCallbacks(enc_, &cb_, this);

        // Online mode defers VencStart + drain_thread_ until start() so
        // SourcePipeline has wired setCallback() and launched worker_thread_
        // before the initial IDR access unit is emitted.
        if (!online_) {
            if (VencStart(enc_) != 0) {
                if (err) *err = "cedar-mpp: VencStart failed";
                destroy();
                return false;
            }
            running_.store(true);
        }
        std::fprintf(stderr,
                     "[CedarMppEncoder] %s %ux%u @%u fps, bitrate=%u, gop=%u, stride=%u%s\n",
                     codec_ == VideoCodec::H265 ? "H265" : "H264",
                     width_, height_, fps_, cfg.bitrate, cfg.gop, stride_,
                     online_ ? " (online channel)" : "");
        return true;
    }

    bool start(std::string* err) override {
        std::lock_guard<std::mutex> api_lock(api_mutex_);
        if (!enc_) {
            if (err) *err = "cedar-mpp: encoder not initialised";
            return false;
        }
        if (!online_) {
            return running_.load();
        }
        if (running_.load()) {
            return true;
        }
        if (VencStart(enc_) != 0) {
            if (err) *err = "cedar-mpp: VencStart failed";
            return false;
        }
        running_.store(true);
        // The venclib's internal online thread encodes frames as the CSI
        // reports them; this drain pulls the finished access units.
        drain_thread_ = std::thread(&CedarMppEncoder::drain_loop, this);
        return true;
    }

    bool isOnlineChannel() const override { return online_; }

    // H.264 parameters, set AFTER VencInit (libcedarc_mpp style).
    //
    // Profile: the A733 cedar VE (same vencoder family) only produces a
    // stream whose slices match the SPS in High profile — Baseline/Main
    // decode as green/gray (verified on A733 across Baseline/Main/High x
    // L3.1/L4.0/L5.1).  The Rust config layer rejects non-High profiles for
    // cedar; force High here as well so the wire always matches the SDP.
    bool setup_h264(const EncoderConfig& cfg, std::string* err) {
        int level = VENC_H264Level51;
        if (cfg.level_idc >= 10 && cfg.level_idc <= 62) {
            level = static_cast<int>(cfg.level_idc);
        }

        VencH264Param h264{};
        h264.nFramerate = static_cast<int>(cfg.fps);
        h264.nSrcFramerate = static_cast<int>(cfg.fps);
        h264.nBitrate = static_cast<int>(cfg.bitrate);
        h264.nMaxKeyInterval = cfg.gop > 0 ? static_cast<int>(cfg.gop)
                                           : static_cast<int>(cfg.fps);
        h264.bEntropyCodingCABAC = 1;
        h264.sProfileLevel.nProfile = VENC_H264ProfileHigh;
        h264.sProfileLevel.nLevel = static_cast<VENC_H264LEVELTYPE>(level);
        // NOTE: H.264 deliberately keeps the header layout. Applying the
        // older 610 layout made the e214 path stop emitting periodic IDRs
        // (verified on-device); the current values retain the firmware's
        // working rate/GOP behavior until its field semantics are mapped.
        h264.sQPRange.nMaxqp = 51;
        h264.sQPRange.nMinqp = 10;
        h264.sQPRange.nMaxPqp = 51;
        h264.sQPRange.nMinPqp = 10;
        h264.sQPRange.nQpInit = 26;
        if (VencSetParameter(enc_, VENC_IndexParamH264Param, &h264) != 0) {
            if (err) *err = "cedar-mpp: failed to set H264 params";
            return false;
        }
        return true;
    }

    // H.265 parameters, set AFTER VencInit (libcedarc_mpp style).  Values mirror
    // EncoderTest's initH265Func defaults (Level 4.1, QPInit 30, idr-driven
    // GOP, QP range 10-50) — the SDK's e214 encoder path is fragile about
    // this parameter set (on-device: other combos crashed intermittently).
    bool setup_h265(const EncoderConfig& cfg, std::string* err) {
        const int gop = cfg.gop > 0 ? static_cast<int>(cfg.gop)
                                    : static_cast<int>(cfg.fps);
        VencH265Param h265{};
        h265.idr_period = gop;
        h265.sProfileLevel.nProfile =
            cfg.profile_idc != 0
                ? static_cast<VENC_H265PROFILETYPE>(cfg.profile_idc)
                : VENC_H265ProfileMain;
        h265.sProfileLevel.nLevel =
            cfg.level_idc != 0 ? static_cast<VENC_H265LEVELTYPE>(cfg.level_idc)
                               : VENC_H265Level41;
        h265.sQPRange.nMaxqp = 50;
        h265.sQPRange.nMinqp = 10;
        h265.sQPRange.nMaxPqp = 50;
        h265.sQPRange.nMinPqp = 10;
        h265.sQPRange.nQpInit = 30;
        h265.sGopParam.bUseGopCtrlEn = 1;
        h265.sGopParam.eGopMode = AW_NORMALP;
        h265.sRcParam.eRcMode = AW_CBR;
        h265.nFramerate = static_cast<int>(cfg.fps);
        h265.nSrcFramerate = static_cast<int>(cfg.fps);
        h265.ol_adt_fps = 0;
        h265.nBitrate = static_cast<int>(cfg.bitrate);
        h265.nIntraPeriod = gop;
        // Online H.265 uses a two-frame plain-P RPS; putting the IDR period
        // here produces invalid reference lists and undecodable P frames.
        h265.nGopSize = 2;
        h265.nQPInit = 30;
        if (VencSetParameter(enc_, VENC_IndexParamH265Param, &h265) != 0) {
            if (err) *err = "cedar-mpp: failed to set H265 params";
            return false;
        }
        return true;
    }

    bool submit(const RawFrame& frame, std::string* err) override {
        // CPU-copy only for now (see the file header): the frame is never
        // retained past submit(), so the guard releases an armed capture
        // buffer on every exit path.
        FrameReleaseGuard release_guard(frame);
        if (online_) {
            // Online channel: frames flow VI->VE in hardware and submit() is
            // never driven.  Warn once — receiving frames here means the
            // capture side is running without ve_online, so nothing is
            // reaching the encoder either.
            if (!online_submit_warned_.exchange(true)) {
                std::fprintf(stderr,
                             "[CedarMppEncoder] WARNING: submit() in online-channel "
                             "mode; is the capture side missing ve_online?\n");
            }
            return true;
        }
        std::lock_guard<std::mutex> api_lock(api_mutex_);

        if (!enc_ || !running_.load()) {
            if (err) *err = "cedar-mpp: encoder not running";
            return false;
        }
        if (!validate_cedar_mpp_nv12_frame(frame, width_, height_, err)) {
            return false;
        }

        // A pending PLI/FIR forces a keyframe on the next submitted frame.
        // NOTE: although the SDK demo passes NULL here, this libvenc_h264
        // build dereferences the payload unconditionally
        // (H264SetParameterVer2: lw a5,0(a2)) — pass a real int.
        if (force_keyframe_.exchange(false)) {
            int force = 1;
            VencSetParameter(enc_, VENC_IndexParamForceKeyFrame, &force);
        }

        InputSlot* slot = take_free_slot(err);
        if (!slot) {
            return false;
        }

        const uint32_t y_stride = frame.planes[0].stride ? frame.planes[0].stride : width_;
        const uint32_t c_stride = frame.planes[1].stride ? frame.planes[1].stride : width_;
        copy_plane(slot->buf.pAddrVirY, stride_, frame.planes[0].data, y_stride, width_, height_);
        copy_plane(slot->buf.pAddrVirC, stride_, frame.planes[1].data, c_stride, width_, height_ / 2);
        // Neutral-fill the padding rows the VE reads past the picture height
        // (Y = flat black, C = neutral chroma), so stale bytes in the
        // recycled buffer cannot bleed color artifacts into the bottom rows.
        if (alloc_height_ > height_) {
            std::memset(slot->buf.pAddrVirY + static_cast<size_t>(stride_) * height_, 0x10,
                        static_cast<size_t>(stride_) * (alloc_height_ - height_));
            std::memset(slot->buf.pAddrVirC + static_cast<size_t>(stride_) * (height_ / 2), 0x80,
                        static_cast<size_t>(stride_) * (alloc_height_ - height_) / 2);
        }
        slot->buf.nPts = static_cast<long long>(frame.pts_us);
        slot->buf.bNeedFlushCache = 1;

        if (VencQueueInputBuf(enc_, &slot->buf) != 0) {
            {
                std::lock_guard<std::mutex> slots_lock(slots_mutex_);
                slot->in_encoder = false;
            }
            slots_cv_.notify_one();
            if (err) *err = "cedar-mpp: VencQueueInputBuf failed";
            return false;
        }

        return drain(frame.pts_us, err);
    }

    void requestKeyframe() override { force_keyframe_.store(true); }

    bool setBitrate(uint32_t bps) override {
        if (bps == 0 || bps > static_cast<uint32_t>(INT32_MAX)) return false;
        std::lock_guard<std::mutex> api_lock(api_mutex_);
        if (!enc_ || !running_.load()) return false;
        int br = static_cast<int>(bps);
        return VencSetParameter(enc_, VENC_IndexParamBitrate, &br) == 0;
    }

    void stop() override {
        running_.store(false);
        slots_cv_.notify_all();
        // Join the online-channel drain thread before destroy() so no SDK
        // call outlives the encoder context.
        if (drain_thread_.joinable()) drain_thread_.join();
        // Serialise destroy() under api_mutex_ against any in-flight
        // submit() / setBitrate() / start().  VencDestroy joins the SDK's
        // internal worker threads, whose callbacks (on_input_done) only
        // acquire slots_mutex_ — never api_mutex_ — so there is no lock-
        // order cycle.  Call destroy() even when stop() runs after init()
        // without start() (online mode).
        std::lock_guard<std::mutex> api_lock(api_mutex_);
        destroy();
    }

    bool isRunning() const override { return running_.load(); }

    void setCallback(EncodedPacketCallback cb) override {
        std::lock_guard<std::mutex> api_lock(api_mutex_);
        encoded_cb_ = std::move(cb);
    }

private:
    static constexpr uint32_t kInputBufferCount = 4;
    static constexpr int kMaxDrainPerFrame = 16;

    struct InputSlot {
        VencInputBuffer buf{};
        bool in_encoder = false;  // inside the SDK between Queue and Done
    };

    // SDK callback trampolines (C linkage via function pointers in VencCbType).
    static int on_event(VideoEncoder* /*enc*/, void* /*appdata*/, VencEventType /*e*/,
                        unsigned int /*d1*/, unsigned int /*d2*/, void* /*pd*/) {
        return 0;
    }

    static int on_input_done(VideoEncoder* /*enc*/, void* appdata,
                             VencCbInputBufferDoneInfo* info) {
        auto* self = static_cast<CedarMppEncoder*>(appdata);
        if (!self || !info || !info->pInputBuffer) return 0;
        {
            std::lock_guard<std::mutex> lock(self->slots_mutex_);
            for (InputSlot& slot : self->slots_) {
                if (slot.buf.pAddrVirY == info->pInputBuffer->pAddrVirY) {
                    // Pick up any SDK-updated fields; the addresses are stable.
                    slot.buf = *info->pInputBuffer;
                    slot.in_encoder = false;
                    break;
                }
            }
        }
        self->slots_cv_.notify_one();
        return 0;
    }

    // Borrow a free SDK input buffer, waiting on the Done callback when the
    // encoder holds all of them.  Caller holds api_mutex_.
    InputSlot* take_free_slot(std::string* err) {
        const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(2);
        std::unique_lock<std::mutex> lock(slots_mutex_);
        for (;;) {
            if (!running_.load()) {
                if (err) *err = "cedar-mpp: encoder stopped";
                return nullptr;
            }
            for (InputSlot& slot : slots_) {
                if (!slot.in_encoder) {
                    slot.in_encoder = true;
                    return &slot;
                }
            }
            if (slots_cv_.wait_until(lock, deadline) == std::cv_status::timeout) {
                if (err) *err = "cedar-mpp: no free input buffer (encoder stalled?)";
                return nullptr;
            }
        }
    }

    // Pull every currently-available access unit and dispatch via the
    // callback.  The libcedarc_mpp encoder runs asynchronously: the output of
    // frame N typically surfaces one frame later, which adds a bounded
    // one-frame pipeline delay.  Caller holds api_mutex_.
    bool drain(uint64_t pts_us, std::string* err) {
        for (int i = 0; i < kMaxDrainPerFrame; ++i) {
            VencOutputBuffer out{};
            const int rc = VencDequeueOutputBuf(enc_, &out);
            if (rc == VENC_RESULT_BITSTREAM_IS_EMPTY) return true;
            if (rc != VENC_RESULT_OK) {
                std::fprintf(stderr, "[CedarMppEncoder] WARNING: dequeue rc=%d\n", rc);
                return true;
            }

            const bool keyframe = (out.nFlag & VENC_BUFFERFLAG_KEYFRAME) != 0;
            au_.clear();
            if (out.pData0 && out.nSize0) {
                au_.insert(au_.end(), out.pData0, out.pData0 + out.nSize0);
            }
            if (out.pData1 && out.nSize1) {
                au_.insert(au_.end(), out.pData1, out.pData1 + out.nSize1);
            }
            if (out.pData2 && out.nSize2) {
                au_.insert(au_.end(), out.pData2, out.pData2 + out.nSize2);
            }
            if (!au_.empty() && au_.size() <= 16u * 1024u * 1024u && encoded_cb_) {
                uint32_t flags = codec_ == VideoCodec::H265
                                     ? detect_h265_flags(au_.data(), au_.size())
                                     : detect_h264_flags(au_.data(), au_.size());
                // cedar advertises out-of-band SPS/PPS, but the online H.265
                // channel emits them IN-BAND with each IDR (verified
                // on-device): prepend the cached header only when the AU
                // carries no parameter sets of its own, or the duplicated
                // VPS/SPS/PPS breaks decoders.
                if (keyframe && !sps_pps_.empty()
                    && !(flags & static_cast<uint32_t>(EncodedConfig))) {
                    au_.insert(au_.begin(), sps_pps_.begin(), sps_pps_.end());
                    flags = codec_ == VideoCodec::H265
                                ? detect_h265_flags(au_.data(), au_.size())
                                : detect_h264_flags(au_.data(), au_.size());
                }
                if (keyframe) {
                    flags |= static_cast<uint32_t>(EncodedKeyframe);
                }
                EncodedPacket pkt{};
                pkt.codec = codec_;
                pkt.data = au_.data();  // valid only during the callback
                pkt.size = au_.size();
                // The SDK echoes the input pts on the output buffer; the
                // online channel supplies its own per-frame pts (monotonic
                // us), so this path covers both modes.
                pkt.pts_us = out.nPts > 0 ? static_cast<uint64_t>(out.nPts) : pts_us;
                pkt.dts_us = pkt.pts_us;
                pkt.flags = flags;
                // Age probe: capture-SOF (monotonic) -> bitstream dequeued.
                // Opt-in via LIVE777_CEDAR_ENC_AGE=1 to avoid stderr noise.
                if (enc_age_enabled_) {
                    const uint64_t now_us = monotonic_now_us();
                    if (pkt.pts_us > 0 && now_us > pkt.pts_us) {
                        age_sum_us_ += now_us - pkt.pts_us;
                        const uint64_t age = now_us - pkt.pts_us;
                        if (age > age_max_us_) age_max_us_ = age;
                        if (++age_n_ >= 120) {
                            std::fprintf(stderr,
                                         "[CedarMppEncoder] enc_age: n=%u avg=%.2fms max=%.2fms\n",
                                         age_n_, age_sum_us_ / 1000.0 / age_n_,
                                         age_max_us_ / 1000.0);
                            age_n_ = 0;
                            age_sum_us_ = 0;
                            age_max_us_ = 0;
                        }
                    }
                }
                encoded_cb_(pkt);
            }
            VencQueueOutputBuf(enc_, &out);
        }
        (void)err;
        return true;
    }

    // Idempotent teardown of the SDK encoder.  VencDestroy releases the
    // SDK-allocated input buffers; the memory adapter closes afterwards.
    void destroy() {
        if (enc_) {
            VencDestroy(enc_);
            enc_ = nullptr;
        }
        {
            std::lock_guard<std::mutex> slots_lock(slots_mutex_);
            slots_ = {};
        }
        if (memops_) {
            CdcMemClose(memops_);
            memops_ = nullptr;
        }
    }

    // Online-channel bitstream drain: the venclib's internal online thread
    // encodes every frame the CSI BK reports; this loop only pulls the
    // finished access units and applies pending keyframe requests.
    void drain_loop() {
        // Poll at roughly a quarter frame period (EncoderTest polls at a
        // fixed 20 ms): tight enough to add no measurable latency, loose
        // enough not to busy-spin the C907 cores.
        const uint32_t poll_ms =
            fps_ ? std::max(1u, std::min(10u, 1000u / (fps_ * 4u))) : 10u;
        uint32_t stat_ticks = 0;
        while (running_.load()) {
            {
                std::lock_guard<std::mutex> api_lock(api_mutex_);
                if (force_keyframe_.exchange(false)) {
                    // Never force an IDR while the bitstream buffer is full:
                    // the online scheduler waits for BS space before it can
                    // encode the IDR, but freeing that space is this drain
                    // thread's job — calling into the SDK here while full can
                    // deadlock the online channel (observed on-device as a
                    // frozen VIN pipeline, "tdm0 rx0 buffer full").
                    unsigned int bs_full = 0;
                    VencGetParameter(enc_, VENC_IndexParamBSbufIsFull, &bs_full);
                    if (bs_full) {
                        std::fprintf(stderr,
                                     "[CedarMppEncoder] skip forced IDR: "
                                     "bitstream buffer full\n");
                    } else {
                        std::fprintf(stderr,
                                     "[CedarMppEncoder] forcing IDR (PLI/FIR)\n");
                        int force = 1;
                        VencSetParameter(enc_, VENC_IndexParamForceKeyFrame, &force);
                    }
                }
                std::string drain_err;
                drain(monotonic_now_us(), &drain_err);

                // Periodic health stat: the online channel wedges when the
                // bitstream buffer stays full (drain not keeping up).
                if (++stat_ticks * poll_ms >= 10000) {
                    stat_ticks = 0;
                    unsigned int bs_full = 0;
                    if (VencGetParameter(enc_, VENC_IndexParamBSbufIsFull, &bs_full) == 0
                        && (bs_full != 0 || enc_age_enabled_)) {
                        std::fprintf(stderr, "[CedarMppEncoder] stat: bs_full=%u\n",
                                     bs_full);
                    }
                }
            }
            std::this_thread::sleep_for(std::chrono::milliseconds(poll_ms));
        }
    }

    VideoEncoder* enc_ = nullptr;  // VideoEncoder is void*, so this is void**
    struct ScMemOpsS* memops_ = nullptr;
    uint32_t age_n_ = 0;         // enc_age probe: frames in current window
    uint64_t age_sum_us_ = 0;    // sum of (dequeue-now - output pts)
    uint64_t age_max_us_ = 0;
    bool enc_age_enabled_ = false;
    uint32_t width_ = 0;
    uint32_t height_ = 0;
    uint32_t fps_ = 0;
    uint32_t stride_ = 0;
    uint32_t alloc_height_ = 0;  // height_ rounded up to 16 (VE reads whole rows)
    VideoCodec codec_ = VideoCodec::H264;
    // Online-channel config (bOnlineChannel=1): VI feeds the VE in hardware.
    bool online_ = false;
    uint32_t online_sensor_id_ = 0;
    uint32_t online_bk_id_ = 0;
    uint32_t online_share_buf_num_ = 1;
    std::thread drain_thread_;
    std::atomic<bool> online_submit_warned_{false};
    std::atomic<bool> running_{false};
    std::atomic<bool> force_keyframe_{false};
    // Serialises the SDK API (init/submit/setBitrate/stop/setCallback).  The
    // SDK's callback thread never takes it — see stop().
    std::mutex api_mutex_;
    // Input-buffer free-list, shared with the SDK's InputBufferDone thread.
    std::mutex slots_mutex_;
    std::condition_variable slots_cv_;
    std::array<InputSlot, kInputBufferCount> slots_{};
    // Lives as long as the encoder itself: the SDK stores this pointer.
    VencCbType cb_{};
    EncodedPacketCallback encoded_cb_;
    std::vector<uint8_t> au_;       // scratch for assembling pData0/1/2 into one AU
    std::vector<uint8_t> sps_pps_;  // out-of-band Annex-B SPS/PPS (VPS/SPS/PPS for
                                    // H.265), prepended to IDRs
};
#else
// ---------------------------------------------------------------------------
// Stub (no SUNXI_SYSROOT headers): keeps the skeleton compilable on any host.
// ---------------------------------------------------------------------------
class CedarMppEncoder : public EncoderBackend {
public:
    bool init(const EncoderConfig& cfg, std::string* err) override {
        (void)cfg;
        if (err) {
            *err = "cedar encoder backend (mpp): SDK headers not available at "
                   "build time (SUNXI_HAS_CEDAR_SDK not defined); rebuild with "
                   "SUNXI_SYSROOT pointing at a V861/sun252iw1 cedar sysroot";
        }
        return false;
    }
    bool submit(const RawFrame& frame, std::string* err) override {
        FrameReleaseGuard release_guard(frame);
        if (err) *err = "cedar encoder backend is not available (stub build)";
        return false;
    }
    void requestKeyframe() override {}
    void stop() override {}
    bool isRunning() const override { return false; }
    void setCallback(EncodedPacketCallback cb) override { (void)cb; }
};
#endif

}  // namespace

std::shared_ptr<EncoderBackend> create_cedar_encoder_backend(const EncoderConfig& cfg) {
    (void)cfg;
    return std::make_shared<CedarMppEncoder>();
}
