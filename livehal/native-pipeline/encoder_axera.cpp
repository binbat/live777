//! Axera MSP hardware video encoder backend (AX620Q / AX620E / AX630C / AX650N).
//!
//! Uses Axera's `AX_VENC_*` + `AX_SYS_*` + `AX_POOL_*` MSP API to hardware-
//! encode NV12 frames into H.264 or H.265 Annex-B access units:
//!   AX_SYS_Init -> AX_VENC_Init (process-global, ref-counted) ->
//!   AX_POOL_CreatePool/MmapPool -> AX_VENC_CreateChn -> AX_VENC_StartRecvFrame.
//! Each submit() copies the incoming NV12 planes into a CMM pool block, calls
//! AX_VENC_SendFrame() with a bounded timeout, and releases the caller's pool
//! block reference (the kernel holds its own reference until VENC finishes).
//! A dedicated receive thread drains AX_VENC_GetStream() / ReleaseStream() and
//! delivers EncodedPacket callbacks.
//!
//! Supports:
//!   - H.264 (Baseline / Main / High) and H.265 (Main)
//!   - CBR (default) and VBR rate control (`bitrate_mode`)
//!   - Runtime keyframe forcing (`AX_VENC_RequestIDR`)
//!   - Runtime bitrate retuning (`AX_VENC_GetRcParam` / `AX_VENC_SetRcParam`)
//!     for liveion's adaptive bitrate controller and quality tiers
//!   - Zero-copy CMM frame-handle fast path (`prefer_dmabuf = true` paired
//!     with `capture-axera`, passing `RawFrame::native_frame` directly to
//!     `AX_VENC_SendFrame` without IVPS or a user CMM input pool)
//!   - CPU NV12 copy fallback via an internal CMM pool (e.g. `capture-mock`)
//!
//! The real SDK implementation is compiled only when `AXERA_HAS_VENC_SDK` is
//! defined by CMake (headers + `libax_venc.so` + `libax_sys.so` found in
//! `AXERA_SYSROOT` or system paths). Without the SDK headers/libs this
//! translation unit compiles a self-contained stub so host/CI builds succeed.

#include "include/axera_runtime.h"
#include "include/axera_venc_validate.h"
#include "include/encoder_backend.h"

#include <atomic>
#include <chrono>
#include <climits>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

#if defined(AXERA_HAS_VENC_SDK)
extern "C" {
#include "ax_global_type.h"
#include "ax_pool_type.h"
#include "ax_sys_api.h"
#include "ax_venc_api.h"
}
#endif

namespace {

#if defined(AXERA_HAS_VENC_SDK)

// ---------------------------------------------------------------------------
// Process-global Axera MSP runtime (ref-counted AX_SYS/AX_VENC + channel pool)
// ---------------------------------------------------------------------------
class AxeraRuntime {
public:
    static AxeraRuntime& instance() {
        static AxeraRuntime rt;
        return rt;
    }

    /// Initialize AX_SYS + AX_VENC on first caller and reserve a free channel.
    /// Returns channel id in [0, AX_MAX_VENC_CHN_NUM) or -1 on failure.
    VENC_CHN acquire_channel(std::string* err) {
        std::lock_guard<std::mutex> lock(mu_);
        if (ref_count_ == 0) {
            if (!axera_rt::sys_acquire(err)) {
                return -1;
            }
            AX_VENC_MOD_ATTR_T mod_attr{};
            mod_attr.enVencType = AX_VENC_VIDEO_ENCODER;
            mod_attr.stModThdAttr.bExplicitSched = AX_FALSE;
            mod_attr.stModThdAttr.u32TotalThreadNum = 2;
            AX_S32 ret = AX_VENC_Init(&mod_attr);
            if (ret != AX_SUCCESS) {
                axera_rt::sys_release();
                if (err) {
                    char buf[96];
                    std::snprintf(buf, sizeof(buf),
                                  "axera: AX_VENC_Init failed (0x%x)",
                                  static_cast<unsigned>(ret));
                    *err = buf;
                }
                return -1;
            }
        }

        for (VENC_CHN ch = 0; ch < AX_MAX_VENC_CHN_NUM; ++ch) {
            if (!used_[ch]) {
                used_[ch] = true;
                ++ref_count_;
                return ch;
            }
        }

        if (ref_count_ == 0) {
            AX_VENC_Deinit();
            axera_rt::sys_release();
        }
        if (err) *err = "axera: all VENC channels are in use";
        return -1;
    }

    void release_channel(VENC_CHN ch) {
        std::lock_guard<std::mutex> lock(mu_);
        if (ch >= 0 && ch < AX_MAX_VENC_CHN_NUM && used_[ch]) {
            used_[ch] = false;
            if (ref_count_ > 0) {
                --ref_count_;
                if (ref_count_ == 0) {
                    AX_VENC_Deinit();
                    axera_rt::sys_release();
                }
            }
        }
    }

private:
    std::mutex mu_;
    int ref_count_ = 0;
    bool used_[AX_MAX_VENC_CHN_NUM] = {};
};

AX_VENC_PROFILE_E map_h264_profile(uint32_t profile_idc) {
    switch (profile_idc) {
        case 66u: return AX_VENC_H264_BASE_PROFILE;
        case 77u: return AX_VENC_H264_MAIN_PROFILE;
        case 100u: return AX_VENC_H264_HIGH_PROFILE;
        default: return AX_VENC_H264_MAIN_PROFILE;
    }
}

AX_VENC_LEVEL_E map_h264_level(uint32_t level_idc) {
    switch (level_idc) {
        case 10u: return AX_VENC_H264_LEVEL_1;
        case 11u: return AX_VENC_H264_LEVEL_1_1;
        case 12u: return AX_VENC_H264_LEVEL_1_2;
        case 13u: return AX_VENC_H264_LEVEL_1_3;
        case 20u: return AX_VENC_H264_LEVEL_2;
        case 21u: return AX_VENC_H264_LEVEL_2_1;
        case 22u: return AX_VENC_H264_LEVEL_2_2;
        case 30u: return AX_VENC_H264_LEVEL_3;
        case 31u: return AX_VENC_H264_LEVEL_3_1;
        case 32u: return AX_VENC_H264_LEVEL_3_2;
        case 40u: return AX_VENC_H264_LEVEL_4;
        case 41u: return AX_VENC_H264_LEVEL_4_1;
        case 42u: return AX_VENC_H264_LEVEL_4_2;
        case 50u: return AX_VENC_H264_LEVEL_5;
        case 51u: return AX_VENC_H264_LEVEL_5_1;
        case 52u: return AX_VENC_H264_LEVEL_5_2;
        case 60u: return AX_VENC_H264_LEVEL_6;
        case 61u: return AX_VENC_H264_LEVEL_6_1;
        case 62u: return AX_VENC_H264_LEVEL_6_2;
        default: return AX_VENC_H264_LEVEL_5_1;
    }
}

AX_VENC_LEVEL_E map_h265_level(uint32_t level_idc) {
    switch (level_idc) {
        case 30u: return AX_VENC_HEVC_LEVEL_1;
        case 60u: return AX_VENC_HEVC_LEVEL_2;
        case 63u: return AX_VENC_HEVC_LEVEL_2_1;
        case 90u: return AX_VENC_HEVC_LEVEL_3;
        case 93u: return AX_VENC_HEVC_LEVEL_3_1;
        case 120u: return AX_VENC_HEVC_LEVEL_4;
        case 123u: return AX_VENC_HEVC_LEVEL_4_1;
        case 150u: return AX_VENC_HEVC_LEVEL_5;
        case 153u: return AX_VENC_HEVC_LEVEL_5_1;
        case 156u: return AX_VENC_HEVC_LEVEL_5_2;
        case 180u: return AX_VENC_HEVC_LEVEL_6;
        case 183u: return AX_VENC_HEVC_LEVEL_6_1;
        case 186u: return AX_VENC_HEVC_LEVEL_6_2;
        default: return AX_VENC_HEVC_LEVEL_5_1;
    }
}

void copy_nv12_plane(uint8_t* dst,
                     uint32_t dst_stride,
                     const uint8_t* src,
                     uint32_t src_stride,
                     uint32_t width,
                     uint32_t rows) {
    if (dst_stride == src_stride && dst_stride == width) {
        std::memcpy(dst, src, static_cast<size_t>(width) * rows);
        return;
    }
    for (uint32_t r = 0; r < rows; ++r) {
        std::memcpy(dst + static_cast<size_t>(r) * dst_stride,
                    src + static_cast<size_t>(r) * src_stride,
                    width);
    }
}

class AxeraVencEncoder : public EncoderBackend {
public:
    ~AxeraVencEncoder() override { stop(); }

    bool init(const EncoderConfig& cfg, std::string* err) override {
        std::lock_guard<std::mutex> lock(api_mutex_);
        if (chn_ >= 0) {
            if (err) *err = "axera: encoder already initialised";
            return false;
        }

        if (!axera_venc::validate_geometry(cfg.codec, cfg.width, cfg.height, cfg.fps, err)) {
            return false;
        }
        if (cfg.input_format != RawPixelFormat::Nv12) {
            if (err) *err = "axera: encoder expects NV12 input (RawPixelFormat::Nv12)";
            return false;
        }
        if (cfg.bitrate == 0 || cfg.bitrate > static_cast<uint32_t>(INT32_MAX)) {
            if (err) *err = "axera: bitrate out of valid range";
            return false;
        }

        width_ = cfg.width;
        height_ = cfg.height;
        fps_ = cfg.fps;
        codec_ = cfg.codec;
        native_zero_copy_ = cfg.prefer_dmabuf;
        stride_ = axera_venc::aligned_stride(width_);
        blk_size_ = axera_venc::nv12_block_size(width_, height_);
        uv_offset_ = static_cast<uint64_t>(stride_) * height_;

        chn_ = AxeraRuntime::instance().acquire_channel(err);
        if (chn_ < 0) {
            return false;
        }

        // In native zero-copy mode (capture-axera no-IVPS path), frames already
        // live in CMM blocks owned by VIN — skip the user CMM input pool.
        if (!native_zero_copy_) {
            AX_POOL_CONFIG_T pool_cfg{};
            pool_cfg.MetaSize = 0;
            pool_cfg.BlkSize = blk_size_;
            pool_cfg.BlkCnt = kInputPoolCount;
            pool_cfg.IsMergeMode = AX_FALSE;
            pool_cfg.CacheMode = AX_POOL_CACHE_MODE_NONCACHE;
            std::snprintf(reinterpret_cast<char*>(pool_cfg.PartitionName),
                          sizeof(pool_cfg.PartitionName), "anonymous");
            std::snprintf(reinterpret_cast<char*>(pool_cfg.PoolName),
                          sizeof(pool_cfg.PoolName), "livehal_v%d", chn_);

            pool_id_ = AX_POOL_CreatePool(&pool_cfg);
            if (pool_id_ == AX_INVALID_POOLID) {
                if (err) *err = "axera: AX_POOL_CreatePool failed (check CMM memory)";
                cleanup_locked();
                return false;
            }
            AX_S32 ret = AX_POOL_MmapPool(pool_id_);
            if (ret != AX_SUCCESS) {
                if (err) {
                    char buf[96];
                    std::snprintf(buf, sizeof(buf),
                                  "axera: AX_POOL_MmapPool failed (0x%x)",
                                  static_cast<unsigned>(ret));
                    *err = buf;
                }
                cleanup_locked();
                return false;
            }
            pool_mapped_ = true;
        }

        // Configure VENC channel attributes.
        AX_VENC_CHN_ATTR_T attr{};
        const bool is_h265 = (codec_ == VideoCodec::H265);
        const uint32_t kbps = axera_venc::bps_to_kbps(cfg.bitrate);
        const uint32_t gop = axera_venc::clamp_gop(cfg.gop ? cfg.gop : fps_ * 2u);
        const bool use_vbr = (cfg.bitrate_mode == 1u);

        attr.stVencAttr.enType = is_h265 ? PT_H265 : PT_H264;
        attr.stVencAttr.u32PicWidthSrc = width_;
        attr.stVencAttr.u32PicHeightSrc = height_;
        attr.stVencAttr.u32MaxPicWidth = width_;
        attr.stVencAttr.u32MaxPicHeight = height_;
        attr.stVencAttr.enLinkMode = AX_UNLINK_MODE;
        attr.stVencAttr.enMemSource = AX_MEMORY_SOURCE_CMM;
        const uint64_t min_buf = 512u * 1024u;
        const uint64_t calc_buf = static_cast<uint64_t>(width_) * height_ * 3u / 2u;
        attr.stVencAttr.u32BufSize = static_cast<AX_U32>(std::max(calc_buf, min_buf));
        // On AX620Q at 120fps, depth=2 avoids the frame drops seen at depth=1.
        attr.stVencAttr.u8InFifoDepth = native_zero_copy_ ? 2 : 4;
        attr.stVencAttr.u8OutFifoDepth = native_zero_copy_ ? 2 : 4;
        attr.stVencAttr.s32StopWaitTime = 0;

        if (is_h265) {
            attr.stVencAttr.enProfile = AX_VENC_HEVC_MAIN_PROFILE;
            attr.stVencAttr.enLevel = map_h265_level(cfg.level_idc);
            attr.stVencAttr.enTier = (cfg.tier_flag == 1u) ? AX_VENC_HEVC_HIGH_TIER
                                                           : AX_VENC_HEVC_MAIN_TIER;
        } else {
            attr.stVencAttr.enProfile = map_h264_profile(cfg.profile_idc);
            attr.stVencAttr.enLevel = map_h264_level(cfg.level_idc);
        }

        attr.stRcAttr.s32FirstFrameStartQp = -1;
        attr.stRcAttr.stFrameRate.fSrcFrameRate = static_cast<AX_F32>(fps_);
        attr.stRcAttr.stFrameRate.fDstFrameRate = static_cast<AX_F32>(fps_);

        if (is_h265) {
            if (use_vbr) {
                attr.stRcAttr.enRcMode = AX_VENC_RC_MODE_H265VBR;
                auto& vbr = attr.stRcAttr.stH265Vbr;
                vbr.u32Gop = gop;
                vbr.u32StatTime = 1;
                vbr.u32MaxBitRate = kbps;
                vbr.enVQ = AX_VENC_VBR_QUALITY_LEVEL_INV;
                vbr.u32MinQp = 10;
                vbr.u32MaxQp = 51;
                vbr.u32MinIQp = 10;
                vbr.u32MaxIQp = 51;
                vbr.s32IntraQpDelta = -2;
                vbr.s32DeBreathQpDelta = -2;
                vbr.u32IdrQpDeltaRange = 10;
            } else {
                attr.stRcAttr.enRcMode = AX_VENC_RC_MODE_H265CBR;
                auto& cbr = attr.stRcAttr.stH265Cbr;
                cbr.u32Gop = gop;
                cbr.u32StatTime = 1;
                cbr.u32BitRate = kbps;
                cbr.u32MinQp = 10;
                cbr.u32MaxQp = 51;
                cbr.u32MinIQp = 10;
                cbr.u32MaxIQp = 51;
                cbr.u32MaxIprop = 40;
                cbr.u32MinIprop = 30;
                cbr.s32IntraQpDelta = -2;
                cbr.s32DeBreathQpDelta = -2;
                cbr.u32IdrQpDeltaRange = 10;
            }
        } else {
            if (use_vbr) {
                attr.stRcAttr.enRcMode = AX_VENC_RC_MODE_H264VBR;
                auto& vbr = attr.stRcAttr.stH264Vbr;
                vbr.u32Gop = gop;
                vbr.u32StatTime = 1;
                vbr.u32MaxBitRate = kbps;
                vbr.enVQ = AX_VENC_VBR_QUALITY_LEVEL_INV;
                vbr.u32MinQp = 10;
                vbr.u32MaxQp = 51;
                vbr.u32MinIQp = 10;
                vbr.u32MaxIQp = 51;
                vbr.s32IntraQpDelta = -2;
                vbr.s32DeBreathQpDelta = -2;
                vbr.u32IdrQpDeltaRange = 10;
            } else {
                attr.stRcAttr.enRcMode = AX_VENC_RC_MODE_H264CBR;
                auto& cbr = attr.stRcAttr.stH264Cbr;
                cbr.u32Gop = gop;
                cbr.u32StatTime = 1;
                cbr.u32BitRate = kbps;
                cbr.u32MinQp = 10;
                cbr.u32MaxQp = 51;
                cbr.u32MinIQp = 10;
                cbr.u32MaxIQp = 51;
                cbr.u32MaxIprop = 40;
                cbr.u32MinIprop = 10;
                cbr.s32IntraQpDelta = -2;
                cbr.s32DeBreathQpDelta = -2;
                cbr.u32IdrQpDeltaRange = 10;
            }
        }

        attr.stGopAttr.enGopMode = AX_VENC_GOPMODE_NORMALP;

        AX_S32 ret = AX_VENC_CreateChn(chn_, &attr);
        if (ret != AX_SUCCESS) {
            if (err) {
                char buf[96];
                std::snprintf(buf, sizeof(buf),
                              "axera: AX_VENC_CreateChn(chn=%d) failed (0x%x)",
                              chn_, static_cast<unsigned>(ret));
                *err = buf;
            }
            cleanup_locked();
            return false;
        }
        chn_created_ = true;

        std::fprintf(stderr,
                     "[AxeraVencEncoder] initialised chn=%d %ux%u@%ufps %s %s %ukbps gop=%u%s\n",
                     chn_, width_, height_, fps_, is_h265 ? "H.265" : "H.264",
                     use_vbr ? "VBR" : "CBR", kbps, gop,
                     native_zero_copy_ ? " (native zero-copy CMM)" : "");
        return true;
    }

    bool start(std::string* err) override {
        std::lock_guard<std::mutex> lock(api_mutex_);
        if (!chn_created_) {
            if (err) *err = "axera: encoder not initialised";
            return false;
        }
        if (running_.load()) {
            return true;
        }

        AX_VENC_RECV_PIC_PARAM_T recv_param{};
        recv_param.s32RecvPicNum = -1;
        AX_S32 ret = AX_VENC_StartRecvFrame(chn_, &recv_param);
        if (ret != AX_SUCCESS) {
            if (err) {
                char buf[96];
                std::snprintf(buf, sizeof(buf),
                              "axera: AX_VENC_StartRecvFrame(chn=%d) failed (0x%x)",
                              chn_, static_cast<unsigned>(ret));
                *err = buf;
            }
            return false;
        }
        recv_started_ = true;
        running_.store(true);
        recv_thread_ = std::thread(&AxeraVencEncoder::recv_loop, this);
        return true;
    }

    bool submit(const RawFrame& frame, std::string* err) override {
        // Release any capture-side buffer handle on every return path.
        FrameReleaseGuard release_guard(frame);
        if (!running_.load()) {
            if (err) *err = "axera: encoder is not running";
            return false;
        }
        // Direct zero-copy path: submit capture-owned CMM frame handle straight
        // to VENC (AX_VENC_SendFrame takes its own block refcount, so capture
        // can release its handle right after submit() returns).
        if (frame.native_frame != nullptr) {
            const auto* vf = static_cast<const AX_VIDEO_FRAME_INFO_T*>(frame.native_frame);
            const AX_S32 ret = AX_VENC_SendFrame(chn_, vf, kSendTimeoutMs);
            if (ret != AX_SUCCESS) {
                if (!running_.load()) return false;
                if (err) {
                    char buf[96];
                    std::snprintf(buf, sizeof(buf),
                                  "axera: AX_VENC_SendFrame(zc chn=%d) failed (0x%x)",
                                  chn_, static_cast<unsigned>(ret));
                    *err = buf;
                }
                return false;
            }
            return true;
        }
        if (native_zero_copy_) {
            if (err) *err = "axera: encoder expects native CMM frame handle";
            return false;
        }
        if (!axera_venc::validate_nv12_frame(frame, width_, height_, err)) {
            return false;
        }

        // Acquire a CMM block from our user pool (bounded retry on transient
        // backpressure so stop() cannot stall).
        AX_BLK blk = AX_INVALID_BLOCKID;
        for (int attempt = 0; attempt < 10 && running_.load(); ++attempt) {
            blk = AX_POOL_GetBlock(pool_id_, blk_size_, nullptr);
            if (blk != AX_INVALID_BLOCKID) break;
            std::this_thread::sleep_for(std::chrono::milliseconds(5));
        }
        if (blk == AX_INVALID_BLOCKID) {
            if (err) *err = "axera: AX_POOL_GetBlock failed (pool exhausted)";
            return false;
        }

        const AX_U64 phys = AX_POOL_Handle2PhysAddr(blk);
        auto* vir = static_cast<uint8_t*>(AX_POOL_GetBlockVirAddr(blk));
        if (phys == 0 || !vir) {
            AX_POOL_ReleaseBlock(blk);
            if (err) *err = "axera: failed to resolve CMM block address";
            return false;
        }

        const uint32_t src_y_stride = frame.planes[0].stride ? frame.planes[0].stride : width_;
        const uint32_t src_uv_stride = frame.planes[1].stride ? frame.planes[1].stride : width_;
        copy_nv12_plane(vir, stride_, frame.planes[0].data, src_y_stride, width_, height_);
        copy_nv12_plane(vir + uv_offset_, stride_, frame.planes[1].data, src_uv_stride,
                        width_, height_ / 2u);

        AX_VIDEO_FRAME_INFO_T vf{};
        vf.stVFrame.u32Width = width_;
        vf.stVFrame.u32Height = height_;
        vf.stVFrame.enImgFormat = AX_FORMAT_YUV420_SEMIPLANAR;
        vf.stVFrame.u32PicStride[0] = stride_;
        vf.stVFrame.u32PicStride[1] = stride_;
        vf.stVFrame.u64PhyAddr[0] = phys;
        vf.stVFrame.u64PhyAddr[1] = phys + uv_offset_;
        vf.stVFrame.u64VirAddr[0] = static_cast<AX_U64>(reinterpret_cast<uintptr_t>(vir));
        vf.stVFrame.u64VirAddr[1] =
            static_cast<AX_U64>(reinterpret_cast<uintptr_t>(vir + uv_offset_));
        vf.stVFrame.u32BlkId[0] = blk;
        vf.stVFrame.u32FrameSize = static_cast<AX_U32>(blk_size_);
        vf.stVFrame.u64PTS = frame.pts_us;
        vf.stVFrame.u64SeqNum = ++seq_num_;

        AX_S32 ret = AX_VENC_SendFrame(chn_, &vf, kSendTimeoutMs);
        // The VENC driver holds its own block refcount while encoding, so the
        // caller releases its handle immediately after SendFrame returns.
        AX_POOL_ReleaseBlock(blk);

        if (ret != AX_SUCCESS) {
            if (!running_.load()) {
                return false;
            }
            if (err) {
                char buf[96];
                std::snprintf(buf, sizeof(buf),
                              "axera: AX_VENC_SendFrame(chn=%d) failed (0x%x)",
                              chn_, static_cast<unsigned>(ret));
                *err = buf;
            }
            return false;
        }
        return true;
    }

    void requestKeyframe() override { force_keyframe_.store(true); }

    bool setBitrate(uint32_t bps) override {
        if (bps == 0 || bps > static_cast<uint32_t>(INT32_MAX)) return false;
        std::lock_guard<std::mutex> lock(api_mutex_);
        if (!chn_created_ || !running_.load()) return false;

        AX_VENC_RC_PARAM_T rc{};
        AX_S32 ret = AX_VENC_GetRcParam(chn_, &rc);
        if (ret != AX_SUCCESS) {
            return false;
        }
        const uint32_t kbps = axera_venc::bps_to_kbps(bps);
        switch (rc.enRcMode) {
            case AX_VENC_RC_MODE_H264CBR:
                rc.stH264Cbr.u32BitRate = kbps;
                break;
            case AX_VENC_RC_MODE_H264VBR:
                rc.stH264Vbr.u32MaxBitRate = kbps;
                break;
            case AX_VENC_RC_MODE_H265CBR:
                rc.stH265Cbr.u32BitRate = kbps;
                break;
            case AX_VENC_RC_MODE_H265VBR:
                rc.stH265Vbr.u32MaxBitRate = kbps;
                break;
            default:
                return false;
        }
        return AX_VENC_SetRcParam(chn_, &rc) == AX_SUCCESS;
    }

    void stop() override {
        running_.store(false);
        {
            std::lock_guard<std::mutex> lock(api_mutex_);
            if (recv_started_ && chn_ >= 0) {
                AX_VENC_StopRecvFrame(chn_);
                recv_started_ = false;
            }
        }
        if (recv_thread_.joinable()) {
            recv_thread_.join();
        }
        std::lock_guard<std::mutex> lock(api_mutex_);
        cleanup_locked();
    }

    bool isRunning() const override { return running_.load(); }

    void setCallback(EncodedPacketCallback cb) override {
        std::lock_guard<std::mutex> lock(cb_mutex_);
        encoded_cb_ = std::move(cb);
    }

private:
    static constexpr uint32_t kInputPoolCount = 6;
    static constexpr AX_S32 kSendTimeoutMs = 200;
    static constexpr AX_S32 kRecvTimeoutMs = 50;

    void recv_loop() {
        while (running_.load()) {
            if (force_keyframe_.exchange(false)) {
                AX_VENC_RequestIDR(chn_, AX_TRUE);
            }

            AX_VENC_STREAM_T stream{};
            const AX_S32 ret = AX_VENC_GetStream(chn_, &stream, kRecvTimeoutMs);
            if (ret != AX_SUCCESS) {
                if (ret == AX_ERR_VENC_BUF_EMPTY || ret == AX_ERR_VENC_QUEUE_EMPTY
                    || ret == AX_ERR_VENC_TIMEOUT || ret == AX_ERR_VENC_FLOW_END) {
                    continue;
                }
                if (running_.load()) {
                    std::fprintf(stderr,
                                 "[AxeraVencEncoder] WARNING: AX_VENC_GetStream(chn=%d) rc=0x%x\n",
                                 chn_, static_cast<unsigned>(ret));
                    std::this_thread::sleep_for(std::chrono::milliseconds(5));
                }
                continue;
            }

            const uint8_t* data = stream.stPack.pu8Addr;
            const size_t len = stream.stPack.u32Len;
            if (data && len > 0 && len <= 16u * 1024u * 1024u) {
                uint32_t flags = (codec_ == VideoCodec::H265)
                                     ? axera_venc::detect_h265_flags(data, len)
                                     : axera_venc::detect_h264_flags(data, len);
                const bool is_keyframe =
                    (stream.stPack.enCodingType == AX_VENC_INTRA_FRAME)
                    || ((flags & static_cast<uint32_t>(EncodedKeyframe)) != 0);
                if (is_keyframe) {
                    flags |= static_cast<uint32_t>(EncodedKeyframe);
                }

                // Cache parameter sets whenever the encoder emits them in-band;
                // prepend them on any IDR that lacks them so late-joining WHEP
                // subscribers can always start decoding immediately.
                if ((flags & static_cast<uint32_t>(EncodedConfig)) != 0) {
                    auto ps = axera_venc::extract_param_sets(codec_, data, len);
                    if (!ps.empty()) {
                        param_sets_ = std::move(ps);
                    }
                }

                const uint8_t* emit_ptr = data;
                size_t emit_len = len;
                if (is_keyframe && (flags & static_cast<uint32_t>(EncodedConfig)) == 0
                    && !param_sets_.empty()) {
                    au_buf_.clear();
                    au_buf_.reserve(param_sets_.size() + len);
                    au_buf_.insert(au_buf_.end(), param_sets_.begin(), param_sets_.end());
                    au_buf_.insert(au_buf_.end(), data, data + len);
                    emit_ptr = au_buf_.data();
                    emit_len = au_buf_.size();
                    flags |= static_cast<uint32_t>(EncodedConfig);
                }

                EncodedPacketCallback cb;
                {
                    std::lock_guard<std::mutex> lock(cb_mutex_);
                    cb = encoded_cb_;
                }
                if (cb) {
                    EncodedPacket pkt{};
                    pkt.codec = codec_;
                    pkt.data = emit_ptr;
                    pkt.size = emit_len;
                    pkt.pts_us = stream.stPack.u64PTS;
                    pkt.dts_us = stream.stPack.u64PTS;
                    pkt.flags = flags;
                    cb(pkt);
                }
            }

            AX_VENC_ReleaseStream(chn_, &stream);
        }
    }

    // Idempotent teardown; caller holds api_mutex_ and recv_thread_ is joined.
    void cleanup_locked() {
        if (recv_started_ && chn_ >= 0) {
            AX_VENC_StopRecvFrame(chn_);
            recv_started_ = false;
        }
        if (chn_created_ && chn_ >= 0) {
            AX_S32 ret = AX_SUCCESS;
            for (int retry = 0; retry < 10; ++retry) {
                ret = AX_VENC_DestroyChn(chn_);
                if (ret != AX_ERR_VENC_BUSY) break;
                std::this_thread::sleep_for(std::chrono::milliseconds(20));
            }
            if (ret != AX_SUCCESS) {
                std::fprintf(stderr,
                             "[AxeraVencEncoder] WARNING: AX_VENC_DestroyChn(chn=%d) rc=0x%x\n",
                             chn_, static_cast<unsigned>(ret));
            }
            chn_created_ = false;
        }
        if (pool_mapped_ && pool_id_ != AX_INVALID_POOLID) {
            AX_POOL_MunmapPool(pool_id_);
            pool_mapped_ = false;
        }
        if (pool_id_ != AX_INVALID_POOLID) {
            AX_POOL_DestroyPool(pool_id_);
            pool_id_ = AX_INVALID_POOLID;
        }
        if (chn_ >= 0) {
            AxeraRuntime::instance().release_channel(chn_);
            chn_ = -1;
        }
        param_sets_.clear();
        au_buf_.clear();
    }

    VENC_CHN chn_ = -1;
    AX_POOL pool_id_ = AX_INVALID_POOLID;
    bool pool_mapped_ = false;
    bool chn_created_ = false;
    bool recv_started_ = false;
    bool native_zero_copy_ = false;

    uint32_t width_ = 0;
    uint32_t height_ = 0;
    uint32_t fps_ = 0;
    uint32_t stride_ = 0;
    uint64_t blk_size_ = 0;
    uint64_t uv_offset_ = 0;
    VideoCodec codec_ = VideoCodec::H264;
    std::atomic<uint64_t> seq_num_{0};

    std::atomic<bool> running_{false};
    std::atomic<bool> force_keyframe_{false};
    std::thread recv_thread_;

    std::mutex api_mutex_;
    std::mutex cb_mutex_;
    EncodedPacketCallback encoded_cb_;
    std::vector<uint8_t> param_sets_;
    std::vector<uint8_t> au_buf_;
};

#else
// ---------------------------------------------------------------------------
// Stub (no AXERA_SYSROOT headers/libs): keeps host and CI builds compilable.
// ---------------------------------------------------------------------------
class AxeraVencEncoder : public EncoderBackend {
public:
    bool init(const EncoderConfig& cfg, std::string* err) override {
        (void)cfg;
        if (err) {
            *err = "axera encoder backend: SDK headers/libraries not available at "
                   "build time (AXERA_HAS_VENC_SDK not defined); rebuild with "
                   "AXERA_SYSROOT pointing at an Axera MSP sysroot";
        }
        return false;
    }

    bool submit(const RawFrame& frame, std::string* err) override {
        FrameReleaseGuard release_guard(frame);
        if (err) *err = "axera encoder backend is not available (stub build)";
        return false;
    }

    void requestKeyframe() override {}
    void stop() override {}
    bool isRunning() const override { return false; }
    void setCallback(EncodedPacketCallback cb) override { (void)cb; }
};
#endif

}  // namespace

std::shared_ptr<EncoderBackend> create_axera_encoder_backend(const EncoderConfig& cfg) {
    (void)cfg;
    return std::make_shared<AxeraVencEncoder>();
}
