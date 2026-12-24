//! Allwinner V861 (sun252iw1) capture backend — libAWIspApi / libisp.
//!
//! Unlike the A733 sunxi path (bare V4L2 + dlopen'd AWIspApi around
//! STREAMON), the V861 VIN pipeline rejects a plain S_FMT + STREAMON: the
//! video node needs the vendor setup sequence (S_INPUT, VIDIOC_SET_VE_ONLINE,
//! VIDIOC_VIN_SET_BUF_SHARE, S_PARM with capturemode, VIDIOC_S_FMT, ...)
//! and the userspace ISP610 (3A statistics loop) running.  Both live in the
//! Tina SDK libisp, statically linked here (musl rv64 has no prebuilt .so):
//!
//!   init():  CreateAWIspApi -> ispApiInit -> ispGetIspId(video id)
//!            -> isp_md_open("/dev/media0") -> isp_video_open
//!            -> video_set_fmt (NV12M, use_current_win=0 so the driver picks
//!               the matching sensor mode)
//!            -> buffers_pool_new -> video_req_buffers (mmap BEFORE the
//!               cedar encoder init runs: doing the ion/CMA-heavy buffer
//!               setup after VencInit crashed the process during bring-up —
//!               the generic v4l2 backend REQBUFS in init() for the same
//!               reason)
//!   start(): queue all -> video_stream_on -> ispStart(isp_id)  (ISP 3A
//!            thread starts AFTER STREAMON, mirroring the awTuningApp
//!            start_video flow)
//!            -> capture thread: video_wait_buffer -> video_dequeue_buffer
//!               -> VIDIOC_VIN_INVALID_CACHE -> RawFrame -> requeue
//!   stop():  thread join -> video_stream_off -> ispStop -> ispWaitToExit
//!            -> free buffers -> isp_video_close -> isp_md_close
//!            -> ispApiUnInit -> DestroyAWIspApi
//!
//! Online channel mode (cfg.ve_online): the VI output is bound to the cedar
//! VE online channel instead of delivering CPU frames.  init() passes
//! ve_online_en=1 + dma_buf_num through video_set_fmt's vendor sequence
//! (VIDIOC_SET_VE_ONLINE, ordered by libisp after S_INPUT and before S_PARM);
//! the VIN driver clamps REQBUFS to exactly that many buffers
//! (BK_ONE_BUFFER -> 1, BK_TWO_BUFFER -> 2).  Online mode queues the
//! buffers and runs STREAMON already in init() — BEFORE the cedar encoder
//! init binds to the channel — so the CSI BK write-back DMA is live when
//! the VE starts polling the hist registers (no dmabuf hand-off, no
//! DQBUF/QBUF cycle needed).  start() only runs ispStart (3A still runs off
//! the H3A stat events): no capture thread, no RawFrames.  The cedar
//! encoder's online_channel mode drains the bitstream.
//!
//! Frame layout: NV12M, always tightly packed by width (Y stride == UV stride
//! == width).  The driver's G_FMT plane_fmt is stale state from earlier
//! captures (it can report a larger stride from a previous resolution or
//! zero on first use), so the stride is derived from the negotiated width
//! and validated against the QUERYBUF plane sizes instead.  Plane heights
//! are 16-row aligned by the driver (1080p delivers 1088 rows); only the
//! visible rows are exposed to the encoder.
//!
//! CPU-copy frames only: the cedar_mpp encoder input is CPU-copy by design
//! (the async API invalidates the libcedarc zero-copy release contract), so no
//! dma-buf export is attempted even though the VIN buffers carry dma_fds.
//!
//! ISP tuning: at ispStart the library first looks for
//! /tmp/isp_test/color/isp_param_config.bin (deploy the iq30 tuning bin
//! there) and falls back to the compiled-in ov13850_mipi_isp610 header
//! config otherwise.

#include "include/capture_backend.h"
#include "include/sunxi_mpp_validate.h"

#include <memory>
#include <string>

#if defined(SUNXI_HAS_ISP_MPP_SDK)
#include <atomic>
#include <cerrno>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <mutex>
#include <thread>
#include <utility>

#if defined(__linux__)
#include <pthread.h>
#include <sys/ioctl.h>
#endif

#define USE_STD_LOG 1
#define TINA_PLATFORM 1
extern "C" {
#include "libisp/include/device/isp_dev.h"
#include "libisp/include/device/video.h"
#include "AWIspApi.h"
}

// The libisp userspace header predates this V861 kernel ioctl.  Argument 0
// selects TDM_1_5_LBC (1.5:1 compression); enum tdm_lbc_mode has int width in
// the kernel UAPI.
#ifndef VIDIOC_SET_TDMLBCRATIO
#define VIDIOC_SET_TDMLBCRATIO _IOWR('V', BASE_VIDIOC_PRIVATE + 52, int)
#endif

namespace {

#if defined(__linux__)
void set_thread_name(const char* name) {
    pthread_setname_np(pthread_self(), name);
}
#else
void set_thread_name(const char*) {}
#endif

constexpr int kWaitBufferTimeoutMs = 2000;

} // namespace

struct IspMppCaptureImpl : public CaptureBackend {
    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t fps = 0;
    int video_id = -1;
    int isp_id = -1;

    AWIspApi* api = nullptr;
    bool api_initialized = false;  // ispApiInit() succeeded
    hw_isp_media_dev* mdev = nullptr;
    isp_video_device* video = nullptr;
    buffers_pool* pool = nullptr;
    bool streaming = false;
    bool isp_started = false;
    // ve_online: VI output feeds the cedar VE online channel directly
    // (VIDIOC_SET_VE_ONLINE); no capture thread, no CPU frames.
    bool ve_online = false;
    uint32_t ve_online_share_buf_num = 1;

    std::atomic<bool> running{false};
    std::atomic<bool> thread_alive{false};
    CaptureFrameCallback capture_cb_;
    std::thread capture_thread;
    uint64_t seq_ = 0;
    // Guarded by release_mutex: set once streaming is on; the capture thread
    // is the only requeue path (CPU frames carry no release contract).
    std::mutex release_mutex;

    ~IspMppCaptureImpl() override { stop(); }

    bool init(const CaptureConfig& cfg, std::string* err) override;
    bool start(CaptureFrameCallback cb, std::string* err) override;
    void stop() override;
    bool isRunning() const override {
        // Online mode runs no capture thread: streaming state alone counts.
        return running.load() && (ve_online || thread_alive.load());
    }
    RawPixelFormat outputFormat() const override { return RawPixelFormat::Nv12; }
    std::pair<uint32_t, uint32_t> negotiatedSize() const override {
        return {width, height};
    }
    // CPU-copy frames only (cedar_mpp input is CPU by design).
    bool emitsDmabufFrames() const override { return false; }

    void capture_loop();
    void release_resources();
};

bool IspMppCaptureImpl::init(const CaptureConfig& cfg, std::string* err) {
    if (cfg.pixel_format != RawPixelFormat::Nv12) {
        if (err) *err = "isp-mpp capture supports NV12 only";
        return false;
    }
    video_id = parse_isp_mpp_video_id(cfg.device);
    if (video_id < 0) {
        if (err) *err = "isp-mpp: cannot parse video id from '" + cfg.device + "'";
        return false;
    }
    width = cfg.width;
    height = cfg.height;
    fps = cfg.fps;
    ve_online = cfg.ve_online;
    ve_online_share_buf_num = cfg.ve_online_share_buf_num;
    if (ve_online && ve_online_share_buf_num != 1 && ve_online_share_buf_num != 2) {
        if (err) {
            *err = "isp-mpp: ve_online_share_buf_num must be 1 or 2, got "
                   + std::to_string(ve_online_share_buf_num);
        }
        return false;
    }

    api = CreateAWIspApi();
    if (!api) {
        if (err) *err = "isp-mpp: CreateAWIspApi() returned null";
        return false;
    }
    if (api->ispApiInit() < 0) {
        if (err) *err = "isp-mpp: ispApiInit() failed";
        release_resources();
        return false;
    }
    api_initialized = true;

    isp_id = api->ispGetIspId(video_id);
    if (isp_id < 0) {
        if (err) {
            *err = "isp-mpp: ispGetIspId(video" + std::to_string(video_id)
                   + ") failed (no ISP for this device?)";
        }
        release_resources();
        return false;
    }

    mdev = isp_md_open("/dev/media0");
    if (!mdev) {
        if (err) *err = "isp-mpp: isp_md_open(/dev/media0) failed";
        release_resources();
        return false;
    }
    constexpr size_t kMaxVideoDevs =
        sizeof(mdev->video_dev) / sizeof(mdev->video_dev[0]);
    if (static_cast<size_t>(video_id) >= kMaxVideoDevs) {
        if (err) {
            *err = "isp-mpp: video id " + std::to_string(video_id) + " out of range";
        }
        release_resources();
        return false;
    }
    if (isp_video_open(mdev, static_cast<unsigned>(video_id)) < 0) {
        if (err) {
            *err = "isp-mpp: isp_video_open(video" + std::to_string(video_id)
                   + ") failed (device busy?)";
        }
        release_resources();
        return false;
    }
    video = mdev->video_dev[video_id];
    if (!video || !video->entity) {
        if (err) {
            *err = "isp-mpp: video" + std::to_string(video_id)
                   + " handle missing after isp_video_open";
        }
        release_resources();
        return false;
    }

    // Vendor video-node setup (video.c: S_INPUT, SET_VE_ONLINE, BUF_SHARE,
    // S_PARM, SENSOR_ISP_CFG, S_FMT, COLOR_SPACE, TDM_SPEEDDN).  NV12M
    // mplane, mmap buffers; use_current_win=0 lets the driver switch the
    // sensor to the mode that best matches width/height/fps (mirrors the
    // tuning server's set_sensor_input).
    video_fmt vfmt;
    std::memset(&vfmt, 0, sizeof(vfmt));
    vfmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
    vfmt.memtype = V4L2_MEMORY_MMAP;
    vfmt.format.pixelformat = V4L2_PIX_FMT_NV12M;
    vfmt.format.field = V4L2_FIELD_NONE;
    vfmt.format.width = width;
    vfmt.format.height = height;
    vfmt.nbufs = 4;
    vfmt.nplanes = 2;
    vfmt.capturemode = V4L2_MODE_VIDEO;
    vfmt.fps = fps;
    vfmt.wdr_mode = 0;
    vfmt.use_current_win = 0;
    vfmt.index = 0;
    vfmt.pixel_num = MIPI_ONE_PIXEL;
    vfmt.tdm_speed_down_en = 0;
    // Online channel: VIDIOC_SET_VE_ONLINE with BK_ONE/BK_TWO_BUFFER.  libisp
    // emits the ioctl inside video_set_fmt (after S_INPUT, before S_PARM).
    if (ve_online) {
        vfmt.ve_online_en = 1;
        vfmt.dma_buf_num = ve_online_share_buf_num == 2 ? BK_TWO_BUFFER
                                                        : BK_ONE_BUFFER;
    }
    if (video_set_fmt(video, &vfmt) < 0) {
        if (err) *err = "isp-mpp: video_set_fmt failed (unsupported size?)";
        release_resources();
        return false;
    }
    // Use 1.5:1 TDM LBC compression (TDM_1_5_LBC, cmp_ratio=683) instead of
    // the kernel's 2.6:1 or 2.0:1 defaults, which overflow on high-contrast
    // QR patterns at 720p120 with tdm0 rx0 lbc error storms.
    int tdm_lbc_mode = 0;
    if (ioctl(video->entity->fd, VIDIOC_SET_TDMLBCRATIO, &tdm_lbc_mode) < 0) {
        if (err) *err = "isp-mpp: VIDIOC_SET_TDMLBCRATIO(1.5) failed";
        release_resources();
        return false;
    }
    width = video->format.width;
    height = video->format.height;
    if (width == 0 || height == 0 || (width & 1u) != 0 || (height & 1u) != 0) {
        if (err) {
            *err = "isp-mpp: invalid negotiated dimensions "
                   + std::to_string(width) + "x" + std::to_string(height);
        }
        release_resources();
        return false;
    }
    if (video->nplanes != 2) {
        if (err) *err = "isp-mpp: expected 2 NV12M planes, got "
                        + std::to_string(video->nplanes);
        release_resources();
        return false;
    }

    // Allocate + map the capture buffers in init() (mirrors the generic
    // v4l2 backend, which REQBUFS before the encoder initialises: the cedar
    // VE init touches the same ion/CMA allocator, so doing this first keeps
    // the two SDKs from interleaving).
    pool = buffers_pool_new(video);
    if (!pool) {
        if (err) *err = "isp-mpp: buffers_pool_new failed";
        release_resources();
        return false;
    }
    if (video_req_buffers(video, pool) < 0) {
        if (err) *err = "isp-mpp: REQBUFS/mmap failed";
        release_resources();
        return false;
    }
    // Tightly-packed NV12M sanity check: Y plane holds at least the visible
    // image, UV at least half (plane heights may be 16-row aligned up).
    if (video->nbufs == 0 || !pool->buffers || pool->nbufs < video->nbufs) {
        if (err) *err = "isp-mpp: driver allocated zero or mismatched capture buffers";
        release_resources();
        return false;
    }
    for (unsigned i = 0; i < video->nbufs; ++i) {
        const video_buffer& vbuf = pool->buffers[i];
        const bool has_planes = vbuf.planes != nullptr && vbuf.nplanes >= 2;
        const IspMppPlaneCheck p0 =
            has_planes ? IspMppPlaneCheck{vbuf.planes[0].mem, vbuf.planes[0].size}
                       : IspMppPlaneCheck{};
        const IspMppPlaneCheck p1 =
            has_planes ? IspMppPlaneCheck{vbuf.planes[1].mem, vbuf.planes[1].size}
                       : IspMppPlaneCheck{};
        if (!validate_isp_mpp_buffer_planes(vbuf.nplanes, vbuf.planes, &p0, &p1, width, height)) {
            if (err) {
                *err = "isp-mpp: capture buffer planes unmapped or smaller than negotiated image";
            }
            release_resources();
            return false;
        }
    }

    if (ve_online) {
        // Online channel: queue the shared buffer(s) and start streaming
        // already in init(), BEFORE the cedar encoder init runs — the
        // encoder's VencStart and its bitstream drain expect the CSI online
        // channel live when they bind to it.
        for (unsigned i = 0; i < video->nbufs; ++i) {
            if (video_queue_buffer(video, i) < 0) {
                if (err) *err = "isp-mpp: QBUF failed";
                release_resources();
                return false;
            }
        }
        if (video_stream_on(video) < 0) {
            if (err) *err = "isp-mpp: STREAMON failed";
            release_resources();
            return false;
        }
        {
            std::lock_guard<std::mutex> lock(release_mutex);
            streaming = true;
        }
        // ispStart also runs here in online mode: VencStart (encoder init)
        // starts the online encode immediately, and isp_init racing the
        // encoder's per-frame ion allocation segfaulted in musl calloc —
        // bring the ISP up BEFORE the encoder exists (smartIPC ordering).
        // The ISP 3A statistics thread subscribes to the H3A stat events
        // the streaming pipeline now emits (awTuningApp's start_video ->
        // select_isp ordering).  ispStart = isp_init + isp_run.
        if (api->ispStart(isp_id) < 0) {
            if (err) *err = "isp-mpp: ispStart() failed";
            release_resources();
            return false;
        }
        isp_started = true;
    }

    fprintf(stderr,
            "[IspMppCapture] video%d --> isp%d, negotiated %ux%u@%u NV12M%s\n",
            video_id, isp_id, width, height, fps,
            ve_online ? " (VE online channel)" : "");
    return true;
}

bool IspMppCaptureImpl::start(CaptureFrameCallback cb, std::string* err) {
    if (!video) {
        if (err) *err = "isp-mpp: capture backend is not initialised";
        return false;
    }
    if (running.load() || capture_thread.joinable()) {
        if (err) *err = "isp-mpp: capture already running";
        return false;
    }
    capture_cb_ = std::move(cb);
    seq_ = 0;

    if (!pool) {
        if (err) *err = "isp-mpp: capture backend is not initialised";
        return false;
    }

    if (!ve_online) {
        // Offline (CPU-frame) mode: queue all buffers and STREAMON here.
        // Online mode already did this in init() — see the comment there.
        for (unsigned i = 0; i < video->nbufs; ++i) {
            if (video_queue_buffer(video, i) < 0) {
                if (err) *err = "isp-mpp: QBUF failed";
                release_resources();
                return false;
            }
        }
        if (video_stream_on(video) < 0) {
            if (err) *err = "isp-mpp: STREAMON failed";
            release_resources();
            return false;
        }
        {
            std::lock_guard<std::mutex> lock(release_mutex);
            streaming = true;
        }

        // The ISP 3A statistics thread starts AFTER STREAMON (awTuningApp's
        // start_video -> select_isp ordering): it subscribes to the H3A stat
        // events the streaming pipeline now emits.  ispStart = isp_init +
        // isp_run.  Online mode ran this already in init().
        if (api->ispStart(isp_id) < 0) {
            if (err) *err = "isp-mpp: ispStart() failed";
            release_resources();
            return false;
        }
        isp_started = true;
    }

    running.store(true);
    if (ve_online) {
        // Online channel: the CSIC BK DMA rewrites the shared buffer(s) and
        // the VE pulls frames via the CSI hist registers — there is nothing
        // for a capture thread to do.  Keep running() true so isRunning()
        // reflects the streaming state; no RawFrames are emitted.
        fprintf(stderr,
                "[IspMppCapture] VE online channel active (%u shared buffer%s): "
                "VI feeds the encoder in hardware, no CPU frames\n",
                ve_online_share_buf_num,
                ve_online_share_buf_num == 1 ? "" : "s");
        return true;
    }
    capture_thread = std::thread(&IspMppCaptureImpl::capture_loop, this);
    return true;
}

void IspMppCaptureImpl::capture_loop() {
    set_thread_name("isp-mpp-cap");
    fprintf(stderr, "[IspMppCapture] capture thread started\n");
    thread_alive.store(true);

    constexpr int kMaxConsecutiveErrors = 8;
    int consecutive_errors = 0;
    while (running.load()) {
        errno = 0;
        if (video_wait_buffer(video, kWaitBufferTimeoutMs) < 0) {
            const int err_no = errno;
            if (!running.load()) break;
            if (err_no == 0 || err_no == EINTR || err_no == EAGAIN || err_no == ETIMEDOUT) {
                consecutive_errors = 0;
                continue;  // timeout or transient signal: re-check running
            }
            fprintf(stderr,
                    "[IspMppCapture] video_wait_buffer failed: errno=%d (%s)\n",
                    err_no, std::strerror(err_no));
            if (err_no == ENODEV || err_no == EBADF || err_no == EIO
                || ++consecutive_errors >= kMaxConsecutiveErrors) {
                break;
            }
            continue;
        }
        video_buffer buf;
        std::memset(&buf, 0, sizeof(buf));
        errno = 0;
        if (video_dequeue_buffer(video, &buf) < 0) {
            const int err_no = errno;
            if (!running.load()) break;
            if (err_no == EINTR || err_no == EAGAIN) {
                continue;
            }
            fprintf(stderr,
                    "[IspMppCapture] video_dequeue_buffer failed: errno=%d (%s)\n",
                    err_no, std::strerror(err_no));
            if (err_no == ENODEV || err_no == EBADF || err_no == EIO
                || ++consecutive_errors >= kMaxConsecutiveErrors) {
                break;
            }
            continue;
        }
        consecutive_errors = 0;
        if (!running.load()) {
            // Stop raced the dequeue: hand the buffer straight back.
            video_queue_buffer(video, buf.index);
            break;
        }
        const bool has_planes = buf.planes != nullptr && buf.nplanes >= 2;
        const IspMppPlaneCheck p0 =
            has_planes ? IspMppPlaneCheck{buf.planes[0].mem, buf.planes[0].size}
                       : IspMppPlaneCheck{};
        const IspMppPlaneCheck p1 =
            has_planes ? IspMppPlaneCheck{buf.planes[1].mem, buf.planes[1].size}
                       : IspMppPlaneCheck{};
        if (!validate_isp_mpp_buffer_planes(buf.nplanes, buf.planes, &p0, &p1, width, height)) {
            fprintf(stderr,
                    "[IspMppCapture] dequeued buffer %u with invalid/null plane, stopping\n",
                    buf.index);
            video_queue_buffer(video, buf.index);
            break;
        }

        // The VIN DMA writes through the CPU cache; invalidate before
        // reading the planes (vendor bk_sync_cfg mechanism).
        bk_sync_cfg sync;
        sync.buf_index = static_cast<int>(buf.index);
        sync.dir = BK_SYNC_DIR_INVALID_CACHE;
        video_invalid_cache(video, sync);

        // NV12M, tightly packed by width (the G_FMT plane_fmt reporting is
        // unreliable on this driver — see the file header).  Only the
        // visible rows are exposed; 16-row alignment padding stays unread.
        RawFrame frame{};
        frame.kind = BufferKind::Cpu;
        frame.format = RawPixelFormat::Nv12;
        frame.width = width;
        frame.height = height;
        const uint64_t sec = buf.timestamp.tv_sec > 0
                                 ? static_cast<uint64_t>(buf.timestamp.tv_sec)
                                 : 0;
        const uint64_t usec = buf.timestamp.tv_usec > 0
                                  ? static_cast<uint64_t>(buf.timestamp.tv_usec)
                                  : 0;
        frame.pts_us = sec * 1000000ULL + usec;
        frame.seq = ++seq_;
        frame.plane_count = 2;
        frame.planes[0] = {
            static_cast<const uint8_t*>(buf.planes[0].mem),
            width, width * height, -1, 0};
        frame.planes[1] = {
            static_cast<const uint8_t*>(buf.planes[1].mem),
            width, width * height / 2, -1, 0};

        if (capture_cb_) capture_cb_(frame);

        if (video_queue_buffer(video, buf.index) < 0) {
            fprintf(stderr, "[IspMppCapture] requeue failed, stopping\n");
            break;
        }
    }

    running.store(false);
    thread_alive.store(false);
    fprintf(stderr, "[IspMppCapture] capture thread stopped\n");
}

void IspMppCaptureImpl::release_resources() {
    {
        std::lock_guard<std::mutex> lock(release_mutex);
        if (video && streaming) {
            video_stream_off(video);
            streaming = false;
        }
    }
    // ISP teardown AFTER STREAMOFF (the A733 path uses the same ordering).
    // ispStop = isp_stop + join + isp_exit; ispWaitToExit is then a no-op.
    if (api && isp_started) {
        api->ispStop(isp_id);
        api->ispWaitToExit(isp_id);
        isp_started = false;
    }
    if (video && pool) {
        video_free_buffers(video);
    }
    if (pool) {
        buffers_pool_delete(video);
        pool = nullptr;
    }
    if (mdev) {
        if (video) {
            isp_video_close(mdev, static_cast<unsigned>(video_id));
            video = nullptr;
        }
        isp_md_close(mdev);
        mdev = nullptr;
    }
    if (api) {
        if (api_initialized) {
            api->ispApiUnInit();
            api_initialized = false;
        }
        DestroyAWIspApi(api);
        api = nullptr;
    }
    isp_id = -1;
}

void IspMppCaptureImpl::stop() {
    running.store(false);
    if (capture_thread.joinable()) capture_thread.join();
    release_resources();
}
#else
// ---------------------------------------------------------------------------
// Stub (no SUNXI_SYSROOT isp-mpp headers/archives): keeps host/CI builds
// compilable without the Allwinner SDK.
// ---------------------------------------------------------------------------
struct IspMppCaptureImpl : public CaptureBackend {
    bool init(const CaptureConfig& cfg, std::string* err) override {
        (void)cfg;
        if (err) {
            *err = "isp-mpp capture backend: SDK headers/archives not available at "
                   "build time (SUNXI_HAS_ISP_MPP_SDK not defined); rebuild with "
                   "SUNXI_SYSROOT pointing at an Allwinner isp-mpp sysroot";
        }
        return false;
    }
    bool start(CaptureFrameCallback cb, std::string* err) override {
        (void)cb;
        if (err) *err = "isp-mpp capture backend is not available (stub build)";
        return false;
    }
    void stop() override {}
    bool isRunning() const override { return false; }
    RawPixelFormat outputFormat() const override { return RawPixelFormat::Nv12; }
};
#endif

std::shared_ptr<CaptureBackend> create_isp_mpp_capture_backend(const CaptureConfig& cfg) {
    (void)cfg;
    return std::make_shared<IspMppCaptureImpl>();
}
