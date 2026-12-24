//! EncoderBackend — abstract interface for video encoders.
//!
//! Each backend (V4L2 M2M, RDK X5) implements this interface to consume
//! RawFrame objects from the capture layer and produce EncodedPacket
//! objects (H.264 / H.265 Annex-B bytestream chunks).
//!
//! Usage:
//!   1. init(cfg, &err)
//!   2. setCallback(cb)
//!   3. start(&err)           — optional post-init start (e.g. online channel)
//!   4. submit(frame, &err)   — one call per captured frame (offline only)
//!   5. requestKeyframe()     — force a keyframe (an IDR for H.264/H.265)
//!   6. stop()

#pragma once
#include <cstddef>
#include <cstdint>
#include "media_types.h"
#include <functional>
#include <memory>
#include <string>

// ---------------------------------------------------------------------------
// Flags for EncodedPacket
// ---------------------------------------------------------------------------
enum EncodedFlags : uint32_t {
    EncodedKeyframe = 1u << 0, // keyframe (IDR for H.264/H.265)
    EncodedConfig = 1u << 1,   // codec parameter sets (SPS/PPS/VPS for H.264/H.265)
};

// ---------------------------------------------------------------------------
// Encoder configuration
// ---------------------------------------------------------------------------
struct EncoderConfig {
    std::string backend;  // "v4l2-m2m", "rdk", "rkmpp", "cedar", or "axera"
    VideoCodec codec;     // H264 or H265
    RawPixelFormat input_format = RawPixelFormat::Yuv420p;
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    uint32_t bitrate;     // bits per second
    std::string profile;  // e.g. "42001f"
    uint32_t profile_idc = 0;  // 66=baseline,77=main,100=high (H.264); 1=main (H.265)
    uint32_t level_idc = 0;    // 40=H.264 4.0, 120=H.265 4.0
    uint32_t tier_flag = 0;    // 0=main tier (H.265 only)
    uint32_t gop = 60;  // keyframe interval in frames; 0 = IDR only on
                        // request (FORCE_KEY_FRAME) — v4l2-m2m only
    // Rate-control mode: 0 = leave the driver default, 1 = VBR, 2 = CBR.
    // Only the v4l2-m2m backend honours this today.
    uint32_t bitrate_mode = 0;
    bool prefer_dmabuf = false;
    // Allwinner cedar_mpp (e.g. V861) only: encode straight from the CSI
    // online channel (the CSIC BK DMA writes frames into a shared buffer the
    // VE reads by physical address — zero CPU copies, no VencQueueInputBuf).
    // The backend drains the bitstream on its own thread; submit() is never
    // driven.  Requires an isp-mpp capture with ve_online = true on the same
    // video node.
    bool online_channel = false;
    // Which CSI frame source this channel matches, per the CSIC hist
    // registers: sensor_id is the VI node's ISP id (videoN -> N % 4), bk_id
    // its write-back DMA unit (videoN -> N / 4).  Rust derives both from
    // the capture device; explicit values override.
    uint32_t online_sensor_id = 0;
    uint32_t online_bk_id = 0;
    // Shared online frame-buffer count (VencBaseConfig.nOnlineShareBufNum):
    // 1 or 2, must equal the capture side's dma_buf_num.
    uint32_t online_share_buf_num = 1;
};

// ---------------------------------------------------------------------------
// Encoded packet — output of the encoder layer.
//
// Lifetime: valid only within the EncodedPacketCallback.  The consumer
// must copy data if it needs it beyond the callback return.
// ---------------------------------------------------------------------------
struct EncodedPacket {
    VideoCodec codec;
    const uint8_t* data; // valid only during callback
    size_t size;
    uint64_t pts_us;
    uint64_t dts_us;
    uint32_t flags; // bitmask of EncodedFlags
};

// ---------------------------------------------------------------------------
// Callback type for encoded output
// ---------------------------------------------------------------------------
using EncodedPacketCallback = std::function<void(const EncodedPacket&)>;

// ---------------------------------------------------------------------------
// Abstract encoder backend
// ---------------------------------------------------------------------------
class EncoderBackend {
public:
    virtual ~EncoderBackend() = default;

    /// One-time initialisation.  Must be called before start()/submit().
    virtual bool init(const EncoderConfig& cfg, std::string* err) = 0;

    /// Optional post-init start hook (called by SourcePipeline::start() after
    /// the callback worker thread is running and setCallback() has fired).
    /// Backends that drive their own output thread (e.g. V861 online channel)
    /// start encoding here rather than in init() so early IDR packets cannot
    /// be dropped before the pipeline is ready.
    virtual bool start(std::string* err) {
        (void)err;
        return true;
    }

    /// True when the encoder consumes frames directly from hardware (e.g.
    /// V861 CSI->VE online channel) rather than via submit().  SourcePipeline
    /// stops online encoders BEFORE capture so the VE is halted before
    /// capture frees the shared physical DMA buffers.
    virtual bool isOnlineChannel() const { return false; }

    /// Submit a raw frame for encoding.
    /// The frame struct and CPU plane pointers must be valid for the
    /// duration of the call.  If the frame carries a release callback
    /// (DmaBuf zero-copy), the implementation MUST invoke it exactly once:
    /// immediately on any path that does not retain the buffer (including
    /// every error return), or later once the hardware finished reading
    /// it.  stop() must release all still-held frames.
    virtual bool submit(const RawFrame& frame, std::string* err) = 0;

    /// Request a keyframe at the next opportunity (an IDR for H.264/H.265).
    virtual void requestKeyframe() = 0;

    /// Monotonic generation of the encoder's codec context.  Any in-place
    /// context rebuild — stall recovery today, dynamic resolution/framerate
    /// changes later — increments it.  Bitstream consumers (e.g. the RTP
    /// packager) compare it against a previously seen value: on a change the
    /// codec state was reset, so request a keyframe / resend parameter sets
    /// instead of relying on pre-rebuild stream state.  Backends that never
    /// rebuild in place may leave the default.
    ///
    /// NOTE: no consumer is wired yet.  Post-rebuild decodability is
    /// currently carried by the forced keyframe + parameter sets on the
    /// first AU of a new context (EncodedKeyframe | EncodedConfig); this
    /// API exists for the planned dynamic-reconfigure consumers.
    virtual uint64_t contextGeneration() const { return 0; }

    /// Change the target bitrate of a running encoder (adaptive bitrate
    /// control).  Returns false when the backend cannot retune a running
    /// encoder; the default is "unsupported".
    virtual bool setBitrate(uint32_t bps) {
        (void)bps;
        return false;
    }

    /// Stop encoding and release hardware resources.
    virtual void stop() = 0;

    /// Returns true if the backend is currently encoding.
    virtual bool isRunning() const = 0;

    /// Register the callback for encoded output packets.
    virtual void setCallback(EncodedPacketCallback cb) = 0;
};

/// Platform-specific encoder factories — defined in backend .cpp files.
/// Callers should use create_encoder_backend() (the dispatcher in backend_factory.cpp).
std::shared_ptr<EncoderBackend> create_v4l2_m2m_encoder_backend(const EncoderConfig& cfg);
std::shared_ptr<EncoderBackend> create_rdk_x5_encoder_backend(const EncoderConfig& cfg);
std::shared_ptr<EncoderBackend> create_rkmpp_encoder_backend(const EncoderConfig& cfg);
std::shared_ptr<EncoderBackend> create_cedar_encoder_backend(const EncoderConfig& cfg);
std::shared_ptr<EncoderBackend> create_axera_encoder_backend(const EncoderConfig& cfg);

/// Dispatcher: selects the right backend based on cfg.backend.
/// Defined exactly once in src/pipeline/backend_factory.cpp.
std::shared_ptr<EncoderBackend> create_encoder_backend(const EncoderConfig& cfg);
