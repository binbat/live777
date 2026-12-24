//! SDK-independent validation and Annex-B bitstream helpers shared by
//! encoder_axera.cpp and tests/axera_venc_test.cpp.

#pragma once

#include "encoder_backend.h"
#include "media_types.h"

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <string>
#include <vector>

namespace axera_venc {

// Mirror AX620Q / AX620E / AX650N MSP VENC limits (ax_venc_comm.h / ax_venc_rc.h).
inline constexpr uint32_t kMinWidthH264 = 144u;
inline constexpr uint32_t kMinHeightH264 = 144u;
inline constexpr uint32_t kMinWidthH265 = 136u;
inline constexpr uint32_t kMinHeightH265 = 136u;
inline constexpr uint32_t kMaxWidth = 5120u;
inline constexpr uint32_t kMaxHeight = 5120u;
inline constexpr uint32_t kMinFps = 1u;
inline constexpr uint32_t kMaxFps = 240u;
inline constexpr uint32_t kMinBitrateKbps = 3u;
inline constexpr uint32_t kMaxBitrateKbps = 160000u;
inline constexpr uint32_t kMinGop = 1u;
inline constexpr uint32_t kMaxGop = 65536u;

/// 16-byte aligned row stride for AX_VENC NV12 input frames.
inline uint32_t aligned_stride(uint32_t width) {
    return (width + 15u) & ~15u;
}

/// 16-row aligned height for CMM block allocation.
inline uint32_t aligned_height(uint32_t height) {
    return (height + 15u) & ~15u;
}

/// CMM block size in bytes for one NV12 frame (64-bit arithmetic to avoid overflow).
inline uint64_t nv12_block_size(uint32_t width, uint32_t height) {
    const uint64_t s = aligned_stride(width);
    const uint64_t h = aligned_height(height);
    return s * h * 3u / 2u;
}

/// Convert bitrate from bits/sec to Axera VENC kbps, clamped to [3, 160000].
inline uint32_t bps_to_kbps(uint32_t bps) {
    const uint64_t rounded = (static_cast<uint64_t>(bps) + 500u) / 1000u;
    if (rounded < kMinBitrateKbps) return kMinBitrateKbps;
    if (rounded > kMaxBitrateKbps) return kMaxBitrateKbps;
    return static_cast<uint32_t>(rounded);
}

/// Clamp GOP / IDR interval into Axera VENC's [1, 65536] range.
inline uint32_t clamp_gop(uint32_t gop) {
    return std::clamp(gop, kMinGop, kMaxGop);
}

/// Validate codec, geometry, and framerate against Axera VENC hardware limits.
inline bool validate_geometry(VideoCodec codec,
                              uint32_t width,
                              uint32_t height,
                              uint32_t fps,
                              std::string* err) {
    if (codec != VideoCodec::H264 && codec != VideoCodec::H265) {
        if (err) *err = "axera: only H.264 and H.265 codecs are supported";
        return false;
    }
    const uint32_t min_w = (codec == VideoCodec::H265) ? kMinWidthH265 : kMinWidthH264;
    const uint32_t min_h = (codec == VideoCodec::H265) ? kMinHeightH265 : kMinHeightH264;
    if (width < min_w || width > kMaxWidth || height < min_h || height > kMaxHeight) {
        if (err) {
            *err = "axera: width/height out of hardware range ("
                   + std::to_string(min_w) + ".." + std::to_string(kMaxWidth) + ")";
        }
        return false;
    }
    if ((width & 1u) != 0 || (height & 1u) != 0) {
        if (err) *err = "axera: requires even width and height";
        return false;
    }
    if (fps < kMinFps || fps > kMaxFps) {
        if (err) *err = "axera: fps must be in 1..=240";
        return false;
    }
    return true;
}

/// Validate an incoming 2-plane NV12 CPU frame before copying into CMM memory.
inline bool validate_nv12_frame(const RawFrame& frame,
                                uint32_t width,
                                uint32_t height,
                                std::string* err) {
    if (frame.format != RawPixelFormat::Nv12 || frame.plane_count < 2
        || !frame.planes[0].data || !frame.planes[1].data) {
        if (err) *err = "axera: expected a 2-plane NV12 frame";
        return false;
    }
    if (width == 0 || height == 0 || (width & 1u) != 0 || (height & 1u) != 0) {
        if (err) *err = "axera: requires non-zero even width and height";
        return false;
    }
    if (frame.width != width || frame.height != height) {
        if (err) *err = "axera: frame dimensions do not match encoder config";
        return false;
    }
    const uint32_t y_stride = frame.planes[0].stride ? frame.planes[0].stride : width;
    const uint32_t c_stride = frame.planes[1].stride ? frame.planes[1].stride : width;
    if (y_stride < width || c_stride < width) {
        if (err) *err = "axera: plane stride smaller than frame width";
        return false;
    }
    const size_t y_needed = static_cast<size_t>(y_stride) * (height - 1u) + width;
    const size_t c_needed = static_cast<size_t>(c_stride) * (height / 2u - 1u) + width;
    if ((frame.planes[0].bytes != 0 && frame.planes[0].bytes < y_needed)
        || (frame.planes[1].bytes != 0 && frame.planes[1].bytes < c_needed)) {
        if (err) *err = "axera: plane byte length smaller than frame geometry";
        return false;
    }
    return true;
}

inline bool is_annex_b_start_code(const uint8_t* data,
                                  size_t pos,
                                  size_t len,
                                  size_t* start_len) {
    if (pos + 4 <= len && data[pos] == 0 && data[pos + 1] == 0
        && data[pos + 2] == 0 && data[pos + 3] == 1) {
        *start_len = 4;
        return true;
    }
    if (pos + 3 <= len && data[pos] == 0 && data[pos + 1] == 0
        && data[pos + 2] == 1) {
        *start_len = 3;
        return true;
    }
    return false;
}

/// Scan an Annex-B H.264 access unit for IDR (type 5) and SPS/PPS (7/8).
inline uint32_t detect_h264_flags(const uint8_t* data, size_t len) {
    uint32_t flags = 0;
    size_t pos = 0;
    while (pos < len) {
        size_t sc_len = 0;
        if (!is_annex_b_start_code(data, pos, len, &sc_len)) {
            ++pos;
            continue;
        }
        const size_t nal_start = pos + sc_len;
        if (nal_start >= len) break;
        const uint8_t nal_type = data[nal_start] & 0x1Fu;
        if (nal_type == 5u) {
            flags |= static_cast<uint32_t>(EncodedKeyframe);
        } else if (nal_type == 7u || nal_type == 8u) {
            flags |= static_cast<uint32_t>(EncodedConfig);
        }
        pos = nal_start;
    }
    return flags;
}

/// Scan an Annex-B H.265 access unit for IDR (19/20) and VPS/SPS/PPS (32..34).
inline uint32_t detect_h265_flags(const uint8_t* data, size_t len) {
    uint32_t flags = 0;
    size_t pos = 0;
    while (pos < len) {
        size_t sc_len = 0;
        if (!is_annex_b_start_code(data, pos, len, &sc_len)) {
            ++pos;
            continue;
        }
        const size_t nal_start = pos + sc_len;
        if (nal_start >= len) break;
        const uint8_t nal_type = (data[nal_start] >> 1) & 0x3Fu;
        if (nal_type == 19u || nal_type == 20u) {
            flags |= static_cast<uint32_t>(EncodedKeyframe);
        } else if (nal_type >= 32u && nal_type <= 34u) {
            flags |= static_cast<uint32_t>(EncodedConfig);
        }
        pos = nal_start;
    }
    return flags;
}

/// Extract Annex-B parameter-set NALUs (SPS/PPS for H.264, VPS/SPS/PPS for
/// H.265) from an access unit, preserving start codes.
inline std::vector<uint8_t> extract_param_sets(VideoCodec codec,
                                               const uint8_t* data,
                                               size_t len) {
    std::vector<uint8_t> out;
    if (!data || len < 4) return out;

    size_t pos = 0;
    while (pos < len) {
        size_t sc_len = 0;
        if (!is_annex_b_start_code(data, pos, len, &sc_len)) {
            ++pos;
            continue;
        }
        const size_t nal_start = pos + sc_len;
        if (nal_start >= len) break;

        // Locate next start code to bound this NALU.
        size_t next = nal_start + 1;
        while (next < len) {
            size_t next_sc = 0;
            if (is_annex_b_start_code(data, next, len, &next_sc)) break;
            ++next;
        }

        bool is_ps = false;
        if (codec == VideoCodec::H265) {
            const uint8_t nal_type = (data[nal_start] >> 1) & 0x3Fu;
            is_ps = (nal_type >= 32u && nal_type <= 34u);
        } else {
            const uint8_t nal_type = data[nal_start] & 0x1Fu;
            is_ps = (nal_type == 7u || nal_type == 8u);
        }
        if (is_ps) {
            out.insert(out.end(), data + pos, data + next);
        }
        pos = next;
    }
    return out;
}

}  // namespace axera_venc
