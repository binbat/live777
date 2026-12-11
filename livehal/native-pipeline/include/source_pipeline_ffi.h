//! Pure C ABI for SourcePipeline.
//!
//! This header defines the FFI boundary between C++ and Rust.
//! All structs use ONLY C ABI-safe types:
//!   const char*, uint32_t, uint8_t, enum values.
//! No std::string, std::function, unique_ptr, or C++ classes are exposed.
//!
//! Data flow (C++ internal):
//!   CaptureBackend → RawFrame → EncoderBackend → EncodedPacket
//!
//! Only EncodedPacket crosses the FFI boundary to Rust.
//! RawFrame is C++ internal and does NOT cross this boundary.

#pragma once
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// ---------------------------------------------------------------------------
// Pure C FFI config structs (no std::string, no C++ types)
// ---------------------------------------------------------------------------

typedef struct {
    const char* backend;     // "libcamera", "v4l2", "v861" or "mock"
    const char* device;      // "/dev/video0" or camera_id; unused by "mock"
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    uint32_t pixel_format;   // RawPixelFormat enum value
    uint8_t prefer_dmabuf;   // 0 = false, 1 = true
    uint8_t hflip;           // mirror left-right (libcamera only; ISP-applied)
    uint8_t vflip;           // flip top-bottom; hflip+vflip = 180° rotation
    uint8_t ve_online;       // V861 only: VI feeds the VE online channel
    uint32_t ve_online_share_buf_num; // 1 = BK_ONE_BUFFER, 2 = BK_TWO_BUFFER
    const char* pattern;     // "mock" only: "" (default) or smpte75/snow/
                             // black/white/checkers/gradient/zone-plate
} CaptureConfigFFI;

typedef struct {
    const char* backend;     // "v4l2-m2m", "rdk", "rkmpp", or "cedar"
    uint32_t codec;          // VideoCodec enum value
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    uint32_t bitrate;
    const char* profile;     // "42001f" (H.264) or "main" (H.265)
    uint32_t profile_idc;    // 66=baseline,77=main,100=high (H.264); 1=main (H.265)
    uint32_t level_idc;      // 40=H.264 4.0, 120=H.265 4.0
    uint32_t tier_flag;      // 0=main tier (H.265 only; always 0 for H.264)
    uint32_t gop;
    uint32_t bitrate_mode; // 0 = driver default, 1 = VBR, 2 = CBR
    uint8_t prefer_dmabuf;   // 0 = false, 1 = true
    uint8_t online_channel;  // V861 cedar only: encode from the CSI online channel
    uint32_t online_sensor_id;  // CSI frame-source sensor id (videoN -> N % 4)
    uint32_t online_bk_id;      // CSI write-back DMA unit (videoN -> N / 4)
    uint32_t online_share_buf_num; // 1 or 2; matches the capture side
} EncoderConfigFFI;

typedef struct {
    CaptureConfigFFI capture;
    EncoderConfigFFI encoder;
    uint32_t payload_type;
    uint32_t clock_rate;
} SourcePipelineConfigFFI;

// ---------------------------------------------------------------------------
// EncodedPacket FFI — the only data crossing to Rust
//
// Lifetime: data pointer is valid ONLY during the on_packet callback.
// Rust must copy the data before the callback returns.
// ---------------------------------------------------------------------------

typedef struct {
    uint32_t codec;          // VideoCodec enum value
    const uint8_t* data;     // valid only during callback
    size_t size;
    uint64_t pts_us;
    uint64_t dts_us;
    uint32_t flags;          // EncodedFlags bitmask
} EncodedPacketFFI;

typedef void (*EncodedPacketCallbackFFI)(const EncodedPacketFFI* packet,
                                         void* user_data);

typedef struct {
    EncodedPacketCallbackFFI on_packet;
    void* user_data;
} SourcePipelineHooksFFI;

// ---------------------------------------------------------------------------
// Opaque handle
// ---------------------------------------------------------------------------

typedef struct SourcePipelineHandle SourcePipelineHandle;

// ---------------------------------------------------------------------------
// C API
// ---------------------------------------------------------------------------

SourcePipelineHandle* source_pipeline_create(
    const SourcePipelineConfigFFI* cfg,
    const SourcePipelineHooksFFI* hooks,
    char* errbuf,
    size_t errbuf_len) noexcept;

bool source_pipeline_start(SourcePipelineHandle* h,
                           char* errbuf,
                           size_t errbuf_len) noexcept;
void source_pipeline_stop(SourcePipelineHandle* h) noexcept;
bool source_pipeline_is_running(SourcePipelineHandle* h) noexcept;
void source_pipeline_request_keyframe(SourcePipelineHandle* h) noexcept;

/// Change the encoder target bitrate at runtime (adaptive bitrate control).
/// Returns false when the encoder backend does not support runtime retuning
/// or the pipeline is not running; on success the new target applies within
/// roughly one GOP (encoder rate-control reaction time).
bool source_pipeline_set_bitrate(SourcePipelineHandle* h,
                                 uint32_t bps) noexcept;
void source_pipeline_free(SourcePipelineHandle* h) noexcept;

#ifdef __cplusplus
}
#endif
