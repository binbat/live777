#include "include/axera_venc_validate.h"

#include <cstdint>
#include <cstdio>
#include <string>
#include <vector>

#define CHECK(condition)                                                        \
    do {                                                                        \
        if (!(condition)) {                                                     \
            std::fprintf(stderr, "check failed at line %d: %s\n", __LINE__,     \
                         #condition);                                           \
            return 1;                                                           \
        }                                                                       \
    } while (false)

int main() {
    using namespace axera_venc;

    // --- aligned_stride / aligned_height / nv12_block_size -----------------
    CHECK(aligned_stride(1280) == 1280);
    CHECK(aligned_stride(1920) == 1920);
    CHECK(aligned_stride(1922) == 1936);
    CHECK(aligned_height(1080) == 1088);
    CHECK(aligned_height(720) == 720);
    CHECK(nv12_block_size(1280, 720) == 1280ull * 720ull * 3ull / 2ull);
    CHECK(nv12_block_size(1920, 1080) == 1920ull * 1088ull * 3ull / 2ull);
    CHECK(nv12_block_size(3840, 2160) == 3840ull * 2160ull * 3ull / 2ull);

    // --- bps_to_kbps & clamp_gop -------------------------------------------
    CHECK(bps_to_kbps(0) == kMinBitrateKbps);
    CHECK(bps_to_kbps(2000) == kMinBitrateKbps);
    CHECK(bps_to_kbps(2000000) == 2000);
    CHECK(bps_to_kbps(2500600) == 2501);
    CHECK(bps_to_kbps(500000000) == kMaxBitrateKbps);
    CHECK(clamp_gop(0) == 1);
    CHECK(clamp_gop(60) == 60);
    CHECK(clamp_gop(100000) == kMaxGop);

    // --- validate_geometry -------------------------------------------------
    std::string err;
    CHECK(validate_geometry(VideoCodec::H264, 1920, 1080, 60, &err));
    CHECK(validate_geometry(VideoCodec::H264, 144, 144, 30, &err));
    CHECK(validate_geometry(VideoCodec::H265, 136, 136, 30, &err));
    CHECK(validate_geometry(VideoCodec::H265, 3840, 2160, 30, &err));
    CHECK(validate_geometry(VideoCodec::H264, 1280, 720, 240, &err));

    CHECK(!validate_geometry(VideoCodec::Vp8, 1280, 720, 30, &err));
    CHECK(!validate_geometry(VideoCodec::H264, 136, 144, 30, &err));
    CHECK(!validate_geometry(VideoCodec::H265, 134, 136, 30, &err));
    CHECK(!validate_geometry(VideoCodec::H264, 5122, 1080, 30, &err));
    CHECK(!validate_geometry(VideoCodec::H264, 1281, 720, 30, &err));
    CHECK(!validate_geometry(VideoCodec::H264, 1280, 721, 30, &err));
    CHECK(!validate_geometry(VideoCodec::H264, 1280, 720, 0, &err));
    CHECK(!validate_geometry(VideoCodec::H264, 1280, 720, 241, &err));

    // --- validate_nv12_frame -----------------------------------------------
    uint8_t dummy_y = 0;
    uint8_t dummy_uv = 0;
    RawFrame f{};
    f.format = RawPixelFormat::Nv12;
    f.width = 1280;
    f.height = 720;
    f.plane_count = 2;
    f.planes[0] = {&dummy_y, 1280, 1280u * 720u, -1, 0};
    f.planes[1] = {&dummy_uv, 1280, 1280u * 360u, -1, 0};
    CHECK(validate_nv12_frame(f, 1280, 720, &err));

    RawFrame padded = f;
    padded.planes[0] = {&dummy_y, 1344, 1344u * 719u + 1280u, -1, 0};
    padded.planes[1] = {&dummy_uv, 1344, 1344u * 359u + 1280u, -1, 0};
    CHECK(validate_nv12_frame(padded, 1280, 720, &err));

    RawFrame bad = f;
    bad.format = RawPixelFormat::Yuv420p;
    CHECK(!validate_nv12_frame(bad, 1280, 720, &err));

    bad = f;
    bad.plane_count = 1;
    CHECK(!validate_nv12_frame(bad, 1280, 720, &err));

    bad = f;
    bad.planes[1].data = nullptr;
    CHECK(!validate_nv12_frame(bad, 1280, 720, &err));

    bad = f;
    bad.width = 1282;
    CHECK(!validate_nv12_frame(bad, 1280, 720, &err));

    bad = f;
    bad.planes[0].stride = 1279;
    CHECK(!validate_nv12_frame(bad, 1280, 720, &err));

    bad = f;
    bad.planes[0].bytes = 1280u * 719u + 1279u;
    CHECK(!validate_nv12_frame(bad, 1280, 720, &err));

    bad = f;
    bad.planes[1].bytes = 1280u * 359u + 1279u;
    CHECK(!validate_nv12_frame(bad, 1280, 720, &err));

    RawFrame zero_bytes = f;
    zero_bytes.planes[0].bytes = 0;
    zero_bytes.planes[1].bytes = 0;
    CHECK(validate_nv12_frame(zero_bytes, 1280, 720, &err));

    // --- H.264 Annex-B flag detection & SPS/PPS extraction -----------------
    const std::vector<uint8_t> h264_idr = {
        0, 0, 0, 1, 0x67, 0x4D, 0x00, 0x28,  // SPS (type 7)
        0, 0, 0, 1, 0x68, 0xEE, 0x3C,        // PPS (type 8)
        0, 0, 0, 1, 0x65, 0x88, 0x84, 0x01,  // IDR (type 5)
    };
    const uint32_t h264_flags = detect_h264_flags(h264_idr.data(), h264_idr.size());
    CHECK((h264_flags & EncodedKeyframe) != 0);
    CHECK((h264_flags & EncodedConfig) != 0);

    const auto h264_ps = extract_param_sets(VideoCodec::H264, h264_idr.data(), h264_idr.size());
    CHECK(h264_ps.size() == 15);
    CHECK(h264_ps[4] == 0x67 && h264_ps[12] == 0x68);

    const std::vector<uint8_t> h264_p = {0, 0, 1, 0x41, 0x9A, 0x01};
    CHECK(detect_h264_flags(h264_p.data(), h264_p.size()) == 0);
    CHECK(extract_param_sets(VideoCodec::H264, h264_p.data(), h264_p.size()).empty());

    // --- H.265 Annex-B flag detection & VPS/SPS/PPS extraction -------------
    const std::vector<uint8_t> h265_idr = {
        0, 0, 0, 1, 0x40, 0x01, 0xAA,        // VPS (type 32: 0x40 >> 1 == 32)
        0, 0, 0, 1, 0x42, 0x01, 0xBB,        // SPS (type 33)
        0, 0, 0, 1, 0x44, 0x01, 0xCC,        // PPS (type 34)
        0, 0, 0, 1, 0x26, 0x01, 0xDD, 0xEE,  // IDR_W_RADL (type 19: 0x26 >> 1 == 19)
    };
    const uint32_t h265_flags = detect_h265_flags(h265_idr.data(), h265_idr.size());
    CHECK((h265_flags & EncodedKeyframe) != 0);
    CHECK((h265_flags & EncodedConfig) != 0);

    const auto h265_ps = extract_param_sets(VideoCodec::H265, h265_idr.data(), h265_idr.size());
    CHECK(h265_ps.size() == 21);
    CHECK(h265_ps[4] == 0x40 && h265_ps[11] == 0x42 && h265_ps[18] == 0x44);

    const std::vector<uint8_t> h265_trail = {0, 0, 0, 1, 0x02, 0x01, 0xFF};
    CHECK(detect_h265_flags(h265_trail.data(), h265_trail.size()) == 0);

    std::fprintf(stderr, "axera-venc-test: all checks passed\n");
    return 0;
}
