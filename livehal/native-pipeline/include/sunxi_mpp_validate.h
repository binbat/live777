//! SDK-independent validation helpers shared by isp_mpp_capture.cpp,
//! encoder_cedar_mpp.cpp, and tests/sunxi_mpp_test.cpp.

#pragma once

#include "media_types.h"

#include <cctype>
#include <climits>
#include <cstddef>
#include <cstdint>
#include <string>

/// Parse a V4L2 video node id from paths like "/dev/video0" or "video12".
/// Returns -1 for missing, non-numeric, empty, trailing-junk, or > INT_MAX ids.
inline int parse_isp_mpp_video_id(const std::string& device) {
    const size_t pos = device.rfind("video");
    if (pos == std::string::npos || pos + 5 >= device.size()) {
        return -1;
    }
    const std::string digits = device.substr(pos + 5);
    for (unsigned char c : digits) {
        if (!std::isdigit(c)) {
            return -1;
        }
    }
    try {
        const unsigned long val = std::stoul(digits);
        if (val > static_cast<unsigned long>(INT_MAX)) {
            return -1;
        }
        return static_cast<int>(val);
    } catch (...) {
        return -1;
    }
}

struct IspMppPlaneCheck {
    const void* mem = nullptr;
    size_t size = 0;
};

/// Verify that an NV12M buffer exposes at least two mapped planes sized for
/// the negotiated even frame dimensions.
inline bool validate_isp_mpp_buffer_planes(uint32_t nplanes,
                                           const void* planes_ptr,
                                           const IspMppPlaneCheck* p0,
                                           const IspMppPlaneCheck* p1,
                                           uint32_t width,
                                           uint32_t height) {
    if (width == 0 || height == 0 || (width & 1u) != 0 || (height & 1u) != 0) {
        return false;
    }
    if (!planes_ptr || nplanes < 2 || !p0 || !p1 || !p0->mem || !p1->mem) {
        return false;
    }
    const size_t y_min = static_cast<size_t>(width) * height;
    const size_t c_min = y_min / 2;
    return p0->size >= y_min && p1->size >= c_min;
}

/// Validate cedar-mpp output geometry and framerate before computing buffer
/// allocation sizes (avoids uint32_t stride*alloc_height overflow).
inline bool validate_cedar_mpp_geometry(uint32_t width,
                                        uint32_t height,
                                        uint32_t fps,
                                        std::string* err) {
    if (width == 0 || height == 0 || width > 16384u || height > 16384u) {
        if (err) *err = "cedar-mpp: width/height must be in 2..=16384";
        return false;
    }
    if ((width & 1u) != 0 || (height & 1u) != 0) {
        if (err) *err = "cedar-mpp requires even width and height";
        return false;
    }
    if (fps == 0) {
        if (err) *err = "cedar-mpp requires non-zero fps";
        return false;
    }
    return true;
}

/// Validate an incoming NV12 CPU frame before copying rows into a cedar-mpp
/// input buffer.
inline bool validate_cedar_mpp_nv12_frame(const RawFrame& frame,
                                          uint32_t width,
                                          uint32_t height,
                                          std::string* err) {
    if (frame.format != RawPixelFormat::Nv12 || frame.plane_count < 2
        || !frame.planes[0].data || !frame.planes[1].data) {
        if (err) *err = "cedar-mpp: expected a 2-plane NV12 frame";
        return false;
    }
    if (width == 0 || height == 0 || (width & 1u) != 0 || (height & 1u) != 0) {
        if (err) *err = "cedar-mpp requires non-zero even width and height";
        return false;
    }
    if (frame.width != width || frame.height != height) {
        if (err) *err = "cedar-mpp: frame dimensions do not match encoder config";
        return false;
    }
    const uint32_t y_stride = frame.planes[0].stride ? frame.planes[0].stride : width;
    const uint32_t c_stride = frame.planes[1].stride ? frame.planes[1].stride : width;
    if (y_stride < width || c_stride < width) {
        if (err) *err = "cedar-mpp: plane stride smaller than frame width";
        return false;
    }
    const size_t y_needed = static_cast<size_t>(y_stride) * (height - 1u) + width;
    const size_t c_needed = static_cast<size_t>(c_stride) * (height / 2u - 1u) + width;
    if ((frame.planes[0].bytes != 0 && frame.planes[0].bytes < y_needed)
        || (frame.planes[1].bytes != 0 && frame.planes[1].bytes < c_needed)) {
        if (err) *err = "cedar-mpp: plane byte length smaller than frame geometry";
        return false;
    }
    return true;
}
