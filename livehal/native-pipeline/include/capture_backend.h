//! CaptureBackend — abstract interface for capture devices.
//!
//! Each backend (libcamera, generic V4L2, RDK X5 V4L2) implements this
//! interface to produce RawFrame objects.  The capture layer does NOT
//! create or own an Encoder.
//!
//! Usage:
//!   1. init(cfg, &err)
//!   2. start(frame_callback, &err)
//!   3. … frames arrive via callback …
//!   4. stop()

#pragma once
#include "media_types.h"
#include <functional>
#include <utility>
#include <memory>
#include <string>

// ---------------------------------------------------------------------------
// Capture configuration
// ---------------------------------------------------------------------------
struct CaptureConfig {
    std::string backend;   // "libcamera", "v4l2", "isp-mpp" or "mock"
    std::string device;    // "/dev/video0" or camera_id string; unused by "mock"
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    RawPixelFormat pixel_format;
    bool prefer_dmabuf = false;
    // Image flip, applied by the ISP on the libcamera backend (zero CPU
    // cost): hflip mirrors left-right, vflip flips top-bottom, both give a
    // 180° rotation.  90°/270° are not offered — the Pi ISP cannot
    // transpose.  Ignored by the V4L2 backends (validation rejects them).
    bool hflip = false;
    bool vflip = false;
    // Allwinner isp-mpp (e.g. V861) only: bind the VI output to the cedar VE
    // online channel (VIDIOC_SET_VE_ONLINE) so the CSIC BK DMA feeds the
    // encoder in hardware — no CPU frames are delivered to the pipeline
    // (start() emits no frames).  Requires the cedar encoder's online_channel
    // counterpart.
    bool ve_online = false;
    // Online shared frame-buffer count handed to VIDIOC_SET_VE_ONLINE's
    // dma_buf_num: 1 = BK_ONE_BUFFER (lowest latency, default), 2 =
    // BK_TWO_BUFFER.  Must match the encoder's online_share_buf_num.
    uint32_t ve_online_share_buf_num = 1;
    // Background pattern for the "mock" backend: "smpte75" (default),
    // "snow", "black", "white", "checkers", "gradient" or "zone-plate";
    // empty = default.
    // Ignored by the real capture backends (validation rejects it there).
    std::string pattern;
};

// ---------------------------------------------------------------------------
// Frame callback — invoked for every captured frame.
// The RawFrame reference is valid only during the callback.
// For DmaBuf frames carrying a release callback, the capture buffer itself
// stays owned by the consumer until it calls RawFrame::release — see the
// zero-copy lifetime contract in media_types.h.
// ---------------------------------------------------------------------------
using CaptureFrameCallback = std::function<void(const RawFrame&)>;

// ---------------------------------------------------------------------------
// Abstract capture backend
// ---------------------------------------------------------------------------
class CaptureBackend {
public:
    virtual ~CaptureBackend() = default;

    /// One-time initialisation.  Must be called before start().
    virtual bool init(const CaptureConfig& cfg, std::string* err) = 0;

    /// Begin capture.  Frames are delivered to `cb`.
    virtual bool start(CaptureFrameCallback cb, std::string* err) = 0;

    /// Stop capture and release streaming resources.
    /// Safe to call multiple times.
    virtual void stop() = 0;

    /// Returns true if the backend is currently streaming.
    virtual bool isRunning() const = 0;

    /// The pixel format of the frames this backend actually delivers,
    /// valid after a successful init().  May differ from
    /// `CaptureConfig::pixel_format` — e.g. the generic V4L2 backend
    /// converts YUYV to NV12, and libcamera always delivers YUV420P.
    virtual RawPixelFormat outputFormat() const = 0;

    /// The frame size actually negotiated with the driver, valid after a
    /// successful init().  May differ from CaptureConfig::width/height when
    /// the driver clamps to its supported range (e.g. Allwinner VIN clamps
    /// 3280x2464 to its 1920x1080 ISP output limit).  The SourcePipeline
    /// sizes the encoder from this, so the encoder always matches the
    /// delivered frames.  Backends that never clamp may keep the default
    /// (0x0 = "as configured").
    virtual std::pair<uint32_t, uint32_t> negotiatedSize() const {
        return {0, 0};
    }

    /// Whether frames from this backend carry the deferred-requeue dmabuf
    /// contract (BufferKind::DmaBuf with an armed release), valid after a
    /// successful init().  The SourcePipeline ANDs this with the encoder's
    /// prefer_dmabuf to pick the encoder's input mode; backends that only
    /// sometimes emit DmaBuf frames must return false.
    virtual bool emitsDmabufFrames() const { return false; }
};

/// Platform-specific capture factories — defined in backend .cpp files.
/// Callers should use create_capture_backend() (the dispatcher in backend_factory.cpp).
std::shared_ptr<CaptureBackend> create_libcamera_capture_backend(const CaptureConfig& cfg);
std::shared_ptr<CaptureBackend> create_v4l2_capture_backend(const CaptureConfig& cfg);
std::shared_ptr<CaptureBackend> create_rdk_v4l2_capture_backend(const CaptureConfig& cfg);
std::shared_ptr<CaptureBackend> create_mock_capture_backend(const CaptureConfig& cfg);
std::shared_ptr<CaptureBackend> create_isp_mpp_capture_backend(const CaptureConfig& cfg);
std::shared_ptr<CaptureBackend> create_axera_capture_backend(const CaptureConfig& cfg);

/// Dispatcher: selects the right backend based on cfg.backend.
/// Defined exactly once in src/pipeline/backend_factory.cpp.
std::shared_ptr<CaptureBackend> create_capture_backend(const CaptureConfig& cfg);
