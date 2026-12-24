#include "include/sunxi_mpp_validate.h"

#include <cstdint>
#include <cstdio>
#include <string>

#define CHECK(condition)                                                        \
    do {                                                                        \
        if (!(condition)) {                                                     \
            std::fprintf(stderr, "check failed at line %d: %s\n", __LINE__,   \
                         #condition);                                           \
            return 1;                                                           \
        }                                                                       \
    } while (false)

int main() {
    // --- parse_isp_mpp_video_id --------------------------------------------
    CHECK(parse_isp_mpp_video_id("/dev/video0") == 0);
    CHECK(parse_isp_mpp_video_id("/dev/video12") == 12);
    CHECK(parse_isp_mpp_video_id("video3") == 3);
    CHECK(parse_isp_mpp_video_id("") == -1);
    CHECK(parse_isp_mpp_video_id("0") == -1);
    CHECK(parse_isp_mpp_video_id("/dev/video") == -1);
    CHECK(parse_isp_mpp_video_id("/dev/video0x") == -1);
    CHECK(parse_isp_mpp_video_id("/dev/media0") == -1);
    CHECK(parse_isp_mpp_video_id("video99999999999999999999") == -1);

    // --- validate_isp_mpp_buffer_planes ------------------------------------
    uint8_t dummy_y = 0;
    uint8_t dummy_c = 0;
    IspMppPlaneCheck ok_y{&dummy_y, 1920u * 1088u};
    IspMppPlaneCheck ok_c{&dummy_c, 1920u * 1088u / 2u};
    IspMppPlaneCheck null_p{nullptr, 1920u * 1088u};
    IspMppPlaneCheck small_y{&dummy_y, 1920u * 1080u - 1u};
    IspMppPlaneCheck small_c{&dummy_c, 1920u * 1080u / 2u - 1u};
    CHECK(validate_isp_mpp_buffer_planes(2, &ok_y, &ok_y, &ok_c, 1920, 1080));
    CHECK(!validate_isp_mpp_buffer_planes(2, nullptr, &ok_y, &ok_c, 1920, 1080));
    CHECK(!validate_isp_mpp_buffer_planes(1, &ok_y, &ok_y, &ok_c, 1920, 1080));
    CHECK(!validate_isp_mpp_buffer_planes(2, &ok_y, &null_p, &ok_c, 1920, 1080));
    CHECK(!validate_isp_mpp_buffer_planes(2, &ok_y, &ok_y, &null_p, 1920, 1080));
    CHECK(!validate_isp_mpp_buffer_planes(2, &ok_y, &small_y, &ok_c, 1920, 1080));
    CHECK(!validate_isp_mpp_buffer_planes(2, &ok_y, &ok_y, &small_c, 1920, 1080));
    CHECK(!validate_isp_mpp_buffer_planes(2, &ok_y, &ok_y, &ok_c, 1921, 1080));
    CHECK(!validate_isp_mpp_buffer_planes(2, &ok_y, &ok_y, &ok_c, 0, 1080));

    // --- validate_cedar_mpp_geometry ---------------------------------------
    std::string err;
    CHECK(validate_cedar_mpp_geometry(1280, 720, 60, &err));
    CHECK(validate_cedar_mpp_geometry(1920, 1080, 30, &err));
    CHECK(!validate_cedar_mpp_geometry(0, 720, 30, &err));
    CHECK(!validate_cedar_mpp_geometry(1280, 0, 30, &err));
    CHECK(!validate_cedar_mpp_geometry(1281, 720, 30, &err));
    CHECK(!validate_cedar_mpp_geometry(1280, 721, 30, &err));
    CHECK(!validate_cedar_mpp_geometry(65536, 720, 30, &err));
    CHECK(!validate_cedar_mpp_geometry(1280, 65536, 30, &err));
    CHECK(!validate_cedar_mpp_geometry(1280, 720, 0, &err));

    // --- validate_cedar_mpp_nv12_frame -------------------------------------
    RawFrame f{};
    f.format = RawPixelFormat::Nv12;
    f.width = 640;
    f.height = 480;
    f.plane_count = 2;
    f.planes[0] = {&dummy_y, 640, 640u * 480u, -1, 0};
    f.planes[1] = {&dummy_c, 640, 640u * 240u, -1, 0};
    CHECK(validate_cedar_mpp_nv12_frame(f, 640, 480, &err));

    // Padded stride with exact minimum bytes.
    RawFrame padded = f;
    padded.planes[0] = {&dummy_y, 704, 704u * 479u + 640u, -1, 0};
    padded.planes[1] = {&dummy_c, 704, 704u * 239u + 640u, -1, 0};
    CHECK(validate_cedar_mpp_nv12_frame(padded, 640, 480, &err));

    // Invalid format / count / null ptr / dimensions / stride / truncation.
    RawFrame bad = f;
    bad.format = RawPixelFormat::Yuv420p;
    CHECK(!validate_cedar_mpp_nv12_frame(bad, 640, 480, &err));

    bad = f;
    bad.plane_count = 1;
    CHECK(!validate_cedar_mpp_nv12_frame(bad, 640, 480, &err));

    bad = f;
    bad.planes[1].data = nullptr;
    CHECK(!validate_cedar_mpp_nv12_frame(bad, 640, 480, &err));

    bad = f;
    bad.width = 642;
    CHECK(!validate_cedar_mpp_nv12_frame(bad, 640, 480, &err));

    bad = f;
    bad.planes[0].stride = 639;
    CHECK(!validate_cedar_mpp_nv12_frame(bad, 640, 480, &err));

    bad = f;
    bad.planes[0].bytes = 640u * 479u + 639u;
    CHECK(!validate_cedar_mpp_nv12_frame(bad, 640, 480, &err));

    bad = f;
    bad.planes[1].bytes = 640u * 239u + 639u;
    CHECK(!validate_cedar_mpp_nv12_frame(bad, 640, 480, &err));

    // Zero bytes field allowed when caller omits plane length.
    RawFrame zero_bytes = f;
    zero_bytes.planes[0].bytes = 0;
    zero_bytes.planes[1].bytes = 0;
    CHECK(validate_cedar_mpp_nv12_frame(zero_bytes, 640, 480, &err));

    std::fprintf(stderr, "sunxi-mpp-test: all checks passed\n");
    return 0;
}
