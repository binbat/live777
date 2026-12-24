//! Axera MSP MIPI VIN zero-copy capture backend (AX620Q / AX620E; Scheme B).
//!
//! Bypasses `IVPS` entirely (`AX_IVPS_*` / `TDP` / `GDC` / `grp_in` queue are
//! never initialized) and hands VIN-owned CMM NV12 blocks straight to
//! `encoder-axera` via `RawFrame::native_frame`:
//!   SC200AI (MIPI_RAW) -> VIN(0,0, low_mem, depth=1, FRAME_MODE_OFF)
//!     -> AX_VIN_GetYuvFrame -> AX_VENC_SendFrame (zero CPU copy)
//!     -> AX_VIN_ReleaseYuvFrame
//!
//! Select `dev_mode` via `capture.device`:
//!   - `""` or `"sc200ai"`        -> SC200AI, `AX_VIN_DEV_ONLINE` (default, lower CMM use)
//!   - `"sc200ai:offline"`        -> SC200AI, `AX_VIN_DEV_OFFLINE` (slightly lower median G2G)
//!   - `"/path/libsns.so:symbol"` -> custom sensor shared object (`AX_VIN_DEV_ONLINE`)
//!
//! Pair with `encoder.backend = "axera"` and `prefer_dmabuf = true` on both
//! sides so `encoder-axera` skips allocating an unused user CMM input pool.
//!
//! Compiled with the real MSP implementation when `AXERA_HAS_CAPTURE_SDK` is
//! defined by CMake; otherwise compiles a host-safe stub.

#include "include/axera_runtime.h"
#include "include/capture_backend.h"

#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <mutex>
#include <string>
#include <thread>

#if defined(AXERA_HAS_CAPTURE_SDK)
#include <dlfcn.h>
#include <fcntl.h>
#include <linux/i2c-dev.h>
#include <sys/ioctl.h>
#include <unistd.h>

extern "C" {
#include "ax_global_type.h"
#include "ax_isp_3a_api.h"
#include "ax_isp_api.h"
#include "ax_mipi_rx_api.h"
#include "ax_pool_type.h"
#include "ax_sensor_struct.h"
#include "ax_sys_api.h"
#include "ax_vin_api.h"
}
#endif

namespace {

#if defined(AXERA_HAS_CAPTURE_SDK)

struct SensorPreset {
    std::string lib_path = "/opt/lib/libsns_sc200ai.so";
    std::string obj_symbol = "gSnssc200aiObj";
    AX_U8 i2c_dev = 6;
    AX_U8 i2c_addr = 0x30;
    AX_U32 reset_gpio = 97;
    AX_U32 data_rate_mbps = 800;
    AX_U32 setting_index = 10;
    bool is_sc200ai = true;
    bool dev_offline = false;
};

SensorPreset parse_sensor_preset(const std::string& device) {
    SensorPreset p;
    if (device.empty() || device == "sc200ai") {
        return p;
    }
    if (device == "sc200ai:offline") {
        p.dev_offline = true;
        return p;
    }
    const auto colon = device.find(':');
    if (colon != std::string::npos) {
        p.lib_path = device.substr(0, colon);
        p.obj_symbol = device.substr(colon + 1);
        p.is_sc200ai = (p.lib_path.find("sc200ai") != std::string::npos);
    } else if (device.find(".so") != std::string::npos) {
        p.lib_path = device;
        p.is_sc200ai = (p.lib_path.find("sc200ai") != std::string::npos);
    }
    return p;
}

// Write an SC200AI 16-bit register via /dev/i2c-N with I2C_SLAVE_FORCE so the
// settle thread uses the kernel I2C adapter lock instead of mutating
// libsns_sc200ai.so's internal state concurrently with the ISP AE thread.
static bool i2c_write_reg16(uint8_t bus, uint8_t addr, uint16_t reg, uint8_t val) {
    char dev[32];
    std::snprintf(dev, sizeof(dev), "/dev/i2c-%u", static_cast<unsigned>(bus));
    const int fd = ::open(dev, O_RDWR);
    if (fd < 0) {
        return false;
    }
    bool ok = false;
    if (::ioctl(fd, I2C_SLAVE_FORCE, addr) >= 0) {
        uint8_t buf[3] = {
            static_cast<uint8_t>((reg >> 8) & 0xff),
            static_cast<uint8_t>(reg & 0xff),
            val,
        };
        ok = (::write(fd, buf, sizeof(buf)) == static_cast<ssize_t>(sizeof(buf)));
    }
    ::close(fd);
    return ok;
}

class AxeraCapture : public CaptureBackend {
public:
    ~AxeraCapture() override { stop(); }

    bool init(const CaptureConfig& cfg, std::string* err) override {
        std::lock_guard<std::mutex> lock(api_mutex_);
        if (initialised_) {
            if (err) *err = "axera-capture: already initialised";
            return false;
        }
        if (cfg.pixel_format != RawPixelFormat::Nv12) {
            if (err) *err = "axera-capture: NV12 output only";
            return false;
        }
        if (cfg.ve_online) {
            if (err) {
                *err = "axera-capture: ve_online is not used on axera; "
                       "use ve_online = false with prefer_dmabuf = true "
                       "(zero-copy no-IVPS VIN->VENC path)";
            }
            return false;
        }
        if (cfg.width == 0 || cfg.height == 0 || (cfg.width & 1) != 0 || (cfg.height & 1) != 0
            || cfg.fps == 0) {
            if (err) *err = "axera-capture: width/height must be positive even integers and fps > 0";
            return false;
        }

        width_ = cfg.width;
        height_ = cfg.height;
        fps_ = cfg.fps;
        preset_ = parse_sensor_preset(cfg.device);

        if (!axera_rt::sys_acquire(err)) {
            return false;
        }
        sys_acquired_ = true;

        // 1. Initialize VIN (low-mem mode required for 120fps without IVPS) and MIPI RX.
        if (auto r = AX_VIN_Init(); r != AX_SUCCESS) {
            fail(err, "AX_VIN_Init", r);
            cleanup_locked();
            return false;
        }
        vin_inited_ = true;
        AX_VIN_SetLowMemMode(AX_VIN_LOW_MEM_ENABLE);

        if (auto r = AX_MIPI_RX_Init(); r != AX_SUCCESS) {
            fail(err, "AX_MIPI_RX_Init", r);
            cleanup_locked();
            return false;
        }
        mipi_inited_ = true;

        // 2. Configure compact CMM common pools + required private VIN pool.
        const bool is_hd_tall = (height_ > 540u);
        const bool use_offline = preset_.dev_offline;
        AX_POOL_FLOORPLAN_T fp{};
        fp.CommPool[0].MetaSize = 4096;
        fp.CommPool[0].BlkSize = is_hd_tall ? 2764800u : 1382400u;
        fp.CommPool[0].BlkCnt = use_offline ? 4 : 2;
        fp.CommPool[0].CacheMode = AX_POOL_CACHE_MODE_NONCACHE;
        std::snprintf(reinterpret_cast<char*>(fp.CommPool[0].PartitionName),
                      sizeof(fp.CommPool[0].PartitionName), "anonymous");

        fp.CommPool[1].MetaSize = 4096;
        fp.CommPool[1].BlkSize = is_hd_tall ? 3317760u : 1658880u;
        fp.CommPool[1].BlkCnt = 3;
        fp.CommPool[1].CacheMode = AX_POOL_CACHE_MODE_NONCACHE;
        std::snprintf(reinterpret_cast<char*>(fp.CommPool[1].PartitionName),
                      sizeof(fp.CommPool[1].PartitionName), "anonymous");

        if (auto r = AX_POOL_SetConfig(&fp); r != AX_SUCCESS) {
            fail(err, "AX_POOL_SetConfig", r);
            cleanup_locked();
            return false;
        }
        if (auto r = AX_POOL_Init(); r != AX_SUCCESS) {
            fail(err, "AX_POOL_Init", r);
            cleanup_locked();
            return false;
        }
        pool_inited_ = true;

        // Private VIN pool required in AX_VIN_LOW_MEM_ENABLE mode.
        AX_POOL_FLOORPLAN_T vin_fp{};
        vin_fp.CommPool[0].MetaSize = 4096;
        vin_fp.CommPool[0].BlkSize = is_hd_tall ? 2764832u : 1382432u;
        vin_fp.CommPool[0].BlkCnt = 4;
        vin_fp.CommPool[0].CacheMode = AX_POOL_CACHE_MODE_NONCACHE;
        std::snprintf(reinterpret_cast<char*>(vin_fp.CommPool[0].PartitionName),
                      sizeof(vin_fp.CommPool[0].PartitionName), "anonymous");
        if (auto r = AX_VIN_SetPoolAttr(&vin_fp); r != AX_SUCCESS) {
            fail(err, "AX_VIN_SetPoolAttr", r);
            cleanup_locked();
            return false;
        }

        // 3. Load sensor shared object via dlopen.
        sns_dl_ = dlopen(preset_.lib_path.c_str(), RTLD_LAZY);
        if (!sns_dl_) {
            if (err) {
                *err = "axera-capture: dlopen(" + preset_.lib_path + ") failed: " + dlerror();
            }
            cleanup_locked();
            return false;
        }
        sns_ = reinterpret_cast<AX_SENSOR_REGISTER_FUNC_T*>(
            dlsym(sns_dl_, preset_.obj_symbol.c_str()));
        if (!sns_) {
            if (err) {
                *err = "axera-capture: dlsym(" + preset_.obj_symbol + ") failed: " + dlerror();
            }
            cleanup_locked();
            return false;
        }

        // 4. Open sensor clock, reset, and configure MIPI RX (2-lane DPHY 800 Mbps).
        if (auto r = AX_ISP_OpenSnsClk(kClkId, AX_SNS_CLK_24M); r != AX_SUCCESS) {
            fail(err, "AX_ISP_OpenSnsClk", r);
            cleanup_locked();
            return false;
        }
        sns_clk_open_ = true;

        if (sns_->pfn_sensor_reset) {
            sns_->pfn_sensor_reset(kPipeId, preset_.reset_gpio);
        }

        if (auto r = AX_MIPI_RX_SetLaneCombo(AX_LANE_COMBO_MODE_1); r != AX_SUCCESS) {
            fail(err, "AX_MIPI_RX_SetLaneCombo", r);
            cleanup_locked();
            return false;
        }
        AX_MIPI_RX_DEV_T mipi{};
        mipi.eInputMode = AX_INPUT_MODE_MIPI;
        mipi.tMipiAttr.ePhyMode = AX_MIPI_PHY_TYPE_DPHY;
        mipi.tMipiAttr.eLaneNum = AX_MIPI_DATA_LANE_2;
        mipi.tMipiAttr.nDataRate = preset_.data_rate_mbps;
        mipi.tMipiAttr.nDataLaneMap[0] = 0;
        mipi.tMipiAttr.nDataLaneMap[1] = 1;
        mipi.tMipiAttr.nDataLaneMap[2] = 3;
        mipi.tMipiAttr.nDataLaneMap[3] = 4;
        mipi.tMipiAttr.nClkLane[0] = 2;
        mipi.tMipiAttr.nClkLane[1] = 5;
        if (auto r = AX_MIPI_RX_SetAttr(kMipiId, &mipi); r != AX_SUCCESS) {
            fail(err, "AX_MIPI_RX_SetAttr", r);
            cleanup_locked();
            return false;
        }
        if (auto r = AX_MIPI_RX_Reset(kMipiId); r != AX_SUCCESS) {
            fail(err, "AX_MIPI_RX_Reset", r);
            cleanup_locked();
            return false;
        }
        if (auto r = AX_MIPI_RX_Start(kMipiId); r != AX_SUCCESS) {
            fail(err, "AX_MIPI_RX_Start", r);
            cleanup_locked();
            return false;
        }
        mipi_started_ = true;

        // 5. Create VIN device & pipe (verified against AX620Q FRTDemo).
        AX_VIN_DEV_ATTR_T dev{};
        dev.eDevMode = use_offline ? AX_VIN_DEV_OFFLINE : AX_VIN_DEV_ONLINE;
        dev.eDevWorkMode = AX_VIN_DEV_WORK_MODE_1MULTIPLEX;
        dev.bImgDataEnable = AX_TRUE;
        dev.bNonImgDataEnable = AX_FALSE;
        dev.eSnsIntfType = AX_SNS_INTF_TYPE_MIPI_RAW;
        dev.eSnsMode = AX_SNS_LINEAR_MODE;
        dev.eBayerPattern = AX_BP_RGGB;
        dev.ePixelFmt = AX_FORMAT_BAYER_RAW_10BPP_PACKED;
        dev.tDevImgRgn[0] = {0, 0, width_, height_};
        dev.nWidthStride[0] = use_offline ? width_ : 0;
        dev.eSnsOutputMode = AX_SNS_NORMAL;
        dev.tFrameRateCtrl = {0.0f, 0.0f};
        dev.tCompressInfo = use_offline ? AX_FRAME_COMPRESS_INFO_T{AX_COMPRESS_MODE_LOSSY, 4}
                                        : AX_FRAME_COMPRESS_INFO_T{AX_COMPRESS_MODE_NONE, 0};
        dev.tMipiIntfAttr.szImgVc[0] = 0;
        dev.tMipiIntfAttr.szImgDt[0] = 0x2b;
        dev.tMipiIntfAttr.szInfoVc[0] = 0x1f;
        dev.tMipiIntfAttr.szInfoDt[0] = 0x3f;
        if (auto r = AX_VIN_CreateDev(kDevId, &dev); r != AX_SUCCESS) {
            fail(err, "AX_VIN_CreateDev", r);
            cleanup_locked();
            return false;
        }
        vin_dev_created_ = true;
        if (auto r = AX_VIN_SetDevAttr(kDevId, &dev); r != AX_SUCCESS) {
            fail(err, "AX_VIN_SetDevAttr", r);
            cleanup_locked();
            return false;
        }
        AX_VIN_DEV_BIND_PIPE_T bp{};
        bp.nNum = 1;
        bp.nPipeId[0] = kPipeId;
        bp.nHDRSel[0] = 1;
        if (auto r = AX_VIN_SetDevBindPipe(kDevId, &bp); r != AX_SUCCESS) {
            fail(err, "AX_VIN_SetDevBindPipe", r);
            cleanup_locked();
            return false;
        }

        AX_VIN_PIPE_ATTR_T pipe_attr{};
        pipe_attr.ePipeWorkMode = AX_VIN_PIPE_NORMAL_MODE1;
        pipe_attr.tPipeImgRgn = {0, 0, width_, height_};
        pipe_attr.nWidthStride = width_;
        pipe_attr.eBayerPattern = AX_BP_RGGB;
        pipe_attr.ePixelFmt = AX_FORMAT_BAYER_RAW_10BPP_PACKED;
        pipe_attr.eSnsMode = AX_SNS_LINEAR_MODE;
        pipe_attr.eFusionMode = AX_VIN_FUSION_NONE;
        pipe_attr.bAiIspEnable = AX_FALSE;
        pipe_attr.tCompressInfo = {AX_COMPRESS_MODE_LOSSY, 4};
        pipe_attr.tNrAttr.t3DnrAttr.tCompressInfo = {AX_COMPRESS_MODE_LOSSLESS, 0};
        pipe_attr.tNrAttr.tAinrAttr.tCompressInfo = {AX_COMPRESS_MODE_LOSSLESS, 0};
        pipe_attr.eCombMode = AX_VIN_COMB_MODE_NONE;
        pipe_attr.tFrameRateCtrl = {static_cast<AX_F32>(fps_), static_cast<AX_F32>(fps_)};
        if (auto r = AX_VIN_CreatePipe(kPipeId, &pipe_attr); r != AX_SUCCESS) {
            fail(err, "AX_VIN_CreatePipe", r);
            cleanup_locked();
            return false;
        }
        vin_pipe_created_ = true;
        if (auto r = AX_VIN_SetPipeAttr(kPipeId, &pipe_attr); r != AX_SUCCESS) {
            fail(err, "AX_VIN_SetPipeAttr", r);
            cleanup_locked();
            return false;
        }
        if (auto r = AX_VIN_SetPipeFrameSource(kPipeId, AX_VIN_FRAME_SOURCE_ID_IFE,
                                               AX_VIN_FRAME_SOURCE_TYPE_DEV);
            r != AX_SUCCESS) {
            fail(err, "AX_VIN_SetPipeFrameSource(IFE)", r);
            cleanup_locked();
            return false;
        }
        if (use_offline) {
            AX_VIN_SetPipeFrameSource(kPipeId, AX_VIN_FRAME_SOURCE_ID_ITP,
                                      AX_VIN_FRAME_SOURCE_TYPE_DEV);
            AX_VIN_SetPipeFrameSource(kPipeId, AX_VIN_FRAME_SOURCE_ID_YUV,
                                      AX_VIN_FRAME_SOURCE_TYPE_DEV);
        }

        // 6. Register sensor, set mode (1920x1080@fps idx=10) BEFORE AX_ISP_Create,
        //    then register AE/AWB and open ISP.
        if (auto r = AX_ISP_RegisterSensor(kPipeId, sns_); r != AX_SUCCESS) {
            fail(err, "AX_ISP_RegisterSensor", r);
            cleanup_locked();
            return false;
        }
        sns_registered_ = true;

        AX_SNS_COMMBUS_T bus{};
        bus.I2cDev = static_cast<AX_S8>(preset_.i2c_dev);
        bus.busType = ISP_SNS_CONNECT_I2C_TYPE;
        if (sns_->pfn_sensor_set_bus_info) {
            sns_->pfn_sensor_set_bus_info(kPipeId, bus);
        }
        if (sns_->pfn_sensor_set_slaveaddr) {
            sns_->pfn_sensor_set_slaveaddr(kPipeId, preset_.i2c_addr);
        }

        AX_SNS_ATTR_T sattr{};
        sattr.nWidth = 1920;
        sattr.nHeight = 1080;
        sattr.fFrameRate = static_cast<AX_F32>(fps_);
        sattr.eSnsMode = AX_SNS_LINEAR_MODE;
        sattr.eRawType = AX_RT_RAW10;
        sattr.eBayerPattern = AX_BP_RGGB;
        sattr.bTestPatternEnable = AX_FALSE;
        sattr.eMasterSlaveSel = AX_SNS_MASTER;
        sattr.nSettingIndex = preset_.setting_index;
        sattr.eSnsOutputMode = AX_SNS_NORMAL;
        if (auto r = AX_ISP_SetSnsAttr(kPipeId, &sattr); r != AX_SUCCESS) {
            fail(err, "AX_ISP_SetSnsAttr", r);
            cleanup_locked();
            return false;
        }

        if (auto r = AX_ISP_Create(kPipeId); r != AX_SUCCESS) {
            fail(err, "AX_ISP_Create", r);
            cleanup_locked();
            return false;
        }
        isp_created_ = true;
        // Re-apply I2C bus because AX_ISP_Create resets sensor tComBus to 0.
        if (sns_->pfn_sensor_set_bus_info) {
            sns_->pfn_sensor_set_bus_info(kPipeId, bus);
        }

        AX_ISP_AE_REGFUNCS_T ae{};
        ae.pfnAe_Init = AX_ISP_ALG_AeInit;
        ae.pfnAe_Run = AX_ISP_ALG_AeRun;
        ae.pfnAe_Ctrl = AX_ISP_ALG_AeCtrl;
        ae.pfnAe_Exit = AX_ISP_ALG_AeDeInit;
        if (auto r = AX_ISP_RegisterAeLibCallback(kPipeId, &ae); r != AX_SUCCESS) {
            fail(err, "AX_ISP_RegisterAeLibCallback", r);
            cleanup_locked();
            return false;
        }
        ae_registered_ = true;
        AX_ISP_ALG_AeRegisterSensor(kPipeId, sns_);

        AX_ISP_AWB_REGFUNCS_T awb{};
        awb.pfnAwb_Init = AX_ISP_ALG_AwbInit;
        awb.pfnAwb_Run = AX_ISP_ALG_AwbRun;
        awb.pfnAwb_Ctrl = nullptr;  // matches stock FRTDemo on AX620Q
        awb.pfnAwb_Exit = AX_ISP_ALG_AwbDeInit;
        if (auto r = AX_ISP_RegisterAwbLibCallback(kPipeId, &awb); r != AX_SUCCESS) {
            fail(err, "AX_ISP_RegisterAwbLibCallback", r);
            cleanup_locked();
            return false;
        }
        awb_registered_ = true;
        AX_ISP_ALG_AwbRegisterSensor(kPipeId, sns_);

        if (auto r = AX_ISP_Open(kPipeId); r != AX_SUCCESS) {
            fail(err, "AX_ISP_Open", r);
            cleanup_locked();
            return false;
        }
        isp_opened_ = true;

        // 7. Configure VIN channel 0 AFTER AX_ISP_Open for direct GetYuvFrame
        //    (depth=1 + FRAME_MODE_OFF bypasses IVPS with lowest latency).
        AX_VIN_CHN_ATTR_T cattr{};
        cattr.nWidth = width_;
        cattr.nHeight = height_;
        cattr.nWidthStride = width_;
        cattr.eImgFormat = AX_FORMAT_YUV420_SEMIPLANAR;
        cattr.nDepth = 1;
        cattr.tCompressInfo = {AX_COMPRESS_MODE_LOSSY, 4};
        cattr.tFrameRateCtrl = {static_cast<AX_F32>(fps_), static_cast<AX_F32>(fps_)};
        if (auto r = AX_VIN_SetChnAttr(kPipeId, AX_VIN_CHN_ID_MAIN, &cattr); r != AX_SUCCESS) {
            fail(err, "AX_VIN_SetChnAttr", r);
            cleanup_locked();
            return false;
        }
        if (auto r = AX_VIN_SetChnFrameMode(kPipeId, AX_VIN_CHN_ID_MAIN, AX_VIN_FRAME_MODE_OFF);
            r != AX_SUCCESS) {
            fail(err, "AX_VIN_SetChnFrameMode", r);
            cleanup_locked();
            return false;
        }

        initialised_ = true;
        std::fprintf(stderr,
                     "[AxeraCapture] initialised %ux%u@%ufps (no-IVPS %s VIN->VENC zero-copy)\n",
                     width_, height_, fps_, use_offline ? "OFFLINE" : "ONLINE");
        return true;
    }

    bool start(CaptureFrameCallback cb, std::string* err) override {
        std::lock_guard<std::mutex> lock(api_mutex_);
        if (!initialised_) {
            if (err) *err = "axera-capture: not initialised";
            return false;
        }
        if (running_.load()) {
            return true;
        }
        frame_cb_ = std::move(cb);

        if (auto r = AX_VIN_EnableChn(kPipeId, AX_VIN_CHN_ID_MAIN); r != AX_SUCCESS) {
            fail(err, "AX_VIN_EnableChn", r);
            return false;
        }
        vin_chn_enabled_ = true;

        if (auto r = AX_VIN_StartPipe(kPipeId); r != AX_SUCCESS) {
            fail(err, "AX_VIN_StartPipe", r);
            return false;
        }
        vin_pipe_started_ = true;

        if (auto r = AX_ISP_Start(kPipeId); r != AX_SUCCESS) {
            fail(err, "AX_ISP_Start", r);
            return false;
        }
        isp_started_ = true;

        if (auto r = AX_VIN_EnableDev(kDevId); r != AX_SUCCESS) {
            fail(err, "AX_VIN_EnableDev", r);
            return false;
        }
        vin_dev_enabled_ = true;

        if (auto r = AX_ISP_StreamOn(kPipeId); r != AX_SUCCESS) {
            fail(err, "AX_ISP_StreamOn", r);
            return false;
        }
        isp_streaming_ = true;

        running_.store(true);
        capture_thread_ = std::thread(&AxeraCapture::capture_loop, this);

        // Apply SC200AI ROI / VTS register overrides via /dev/i2c-N.
        if (preset_.is_sc200ai) {
            const uint8_t bus = preset_.i2c_dev;
            const uint8_t addr = preset_.i2c_addr;
            if (height_ == 540u && fps_ >= 100u) {
                const uint16_t roi_regs[][2] = {
                    {0x3200, 0x00}, {0x3201, 0x00}, {0x3202, 0x01}, {0x3203, 0x0e},
                    {0x3204, 0x07}, {0x3205, 0x87}, {0x3206, 0x03}, {0x3207, 0x31},
                    {0x3208, 0x07}, {0x3209, 0x80}, {0x320a, 0x02}, {0x320b, 0x1c},
                    {0x320c, 0x04}, {0x320d, 0x4c}, {0x320e, 0x02}, {0x320f, 0x58},
                };
                for (const auto& reg : roi_regs) {
                    i2c_write_reg16(bus, addr, reg[0], static_cast<uint8_t>(reg[1]));
                }
                // Briefly cap exposure below VTS=600 so ISP AE settles at 120fps.
                settle_stop_.store(false);
                settle_thread_ = std::thread([bus, addr, this]() {
                    const auto end = std::chrono::steady_clock::now() + std::chrono::seconds(3);
                    while (!settle_stop_.load() && std::chrono::steady_clock::now() < end) {
                        i2c_write_reg16(bus, addr, 0x3e00, 0x00);
                        i2c_write_reg16(bus, addr, 0x3e01, 0x2d);
                        i2c_write_reg16(bus, addr, 0x3e02, 0x00);
                        i2c_write_reg16(bus, addr, 0x320e, 0x02);
                        i2c_write_reg16(bus, addr, 0x320f, 0x58);
                        std::this_thread::sleep_for(std::chrono::milliseconds(10));
                    }
                });
                std::fprintf(stderr, "[AxeraCapture] SC200AI 1920x540@120fps ROI applied\n");
            } else if (height_ == 1080u && fps_ == 60u) {
                i2c_write_reg16(bus, addr, 0x320e, 0x04);
                i2c_write_reg16(bus, addr, 0x320f, 0xb0);
                std::fprintf(stderr, "[AxeraCapture] SC200AI 1920x1080@60fps VTS=1200 applied\n");
            }
        }

        return true;
    }

    void stop() override {
        settle_stop_.store(true);
        running_.store(false);
        if (capture_thread_.joinable()) {
            capture_thread_.join();
        }
        if (settle_thread_.joinable()) {
            settle_thread_.join();
        }
        std::lock_guard<std::mutex> lock(api_mutex_);
        frame_cb_ = nullptr;
        cleanup_locked();
    }

    bool isRunning() const override { return running_.load(); }
    RawPixelFormat outputFormat() const override { return RawPixelFormat::Nv12; }
    std::pair<uint32_t, uint32_t> negotiatedSize() const override { return {width_, height_}; }
    bool emitsDmabufFrames() const override { return true; }

private:
    static constexpr AX_U8 kDevId = 0;
    static constexpr AX_U8 kPipeId = 0;
    static constexpr AX_U8 kClkId = 0;
    static constexpr AX_U8 kMipiId = 0;

    static void fail(std::string* err, const char* op, AX_S32 rc) {
        if (err) {
            char buf[128];
            std::snprintf(buf, sizeof(buf), "axera-capture: %s failed (0x%x)", op,
                          static_cast<unsigned>(rc));
            *err = buf;
        }
    }

    void capture_loop() {
        uint64_t seq = 0;
        while (running_.load()) {
            AX_IMG_INFO_T img{};
            const AX_S32 rc = AX_VIN_GetYuvFrame(kPipeId, AX_VIN_CHN_ID_MAIN, &img, 200);
            if (rc != AX_SUCCESS) {
                continue;
            }
            if (running_.load() && frame_cb_) {
                const auto& vf = img.tFrameInfo.stVFrame;
                RawFrame rf{};
                rf.kind = BufferKind::DmaBuf;
                rf.format = RawPixelFormat::Nv12;
                rf.width = vf.u32Width;
                rf.height = vf.u32Height;
                rf.pts_us = vf.u64PTS;
                rf.seq = ++seq;
                rf.plane_count = 2;
                rf.planes[0].stride = vf.u32PicStride[0];
                rf.planes[0].dma_fd = -1;
                rf.planes[1].stride = vf.u32PicStride[1];
                rf.planes[1].dma_fd = -1;
                rf.native_frame = &img.tFrameInfo;
                frame_cb_(rf);
            }
            AX_VIN_ReleaseYuvFrame(kPipeId, AX_VIN_CHN_ID_MAIN, &img);
        }
    }

    void cleanup_locked() {
        if (isp_streaming_) {
            AX_ISP_StreamOff(kPipeId);
            isp_streaming_ = false;
        }
        if (vin_dev_enabled_) {
            AX_VIN_DisableDev(kDevId);
            vin_dev_enabled_ = false;
        }
        if (isp_started_) {
            AX_ISP_Stop(kPipeId);
            isp_started_ = false;
        }
        if (vin_pipe_started_) {
            AX_VIN_StopPipe(kPipeId);
            vin_pipe_started_ = false;
        }
        if (vin_chn_enabled_) {
            AX_VIN_DisableChn(kPipeId, AX_VIN_CHN_ID_MAIN);
            vin_chn_enabled_ = false;
        }
        if (isp_opened_) {
            AX_ISP_Close(kPipeId);
            isp_opened_ = false;
        }
        if (awb_registered_) {
            AX_ISP_ALG_AwbUnRegisterSensor(kPipeId);
            AX_ISP_UnRegisterAwbLibCallback(kPipeId);
            awb_registered_ = false;
        }
        if (ae_registered_) {
            AX_ISP_ALG_AeUnRegisterSensor(kPipeId);
            AX_ISP_UnRegisterAeLibCallback(kPipeId);
            ae_registered_ = false;
        }
        if (isp_created_) {
            AX_ISP_Destroy(kPipeId);
            isp_created_ = false;
        }
        if (sns_registered_) {
            AX_ISP_UnRegisterSensor(kPipeId);
            sns_registered_ = false;
        }
        if (vin_pipe_created_) {
            AX_VIN_DestroyPipe(kPipeId);
            vin_pipe_created_ = false;
        }
        if (vin_dev_created_) {
            AX_VIN_DestroyDev(kDevId);
            vin_dev_created_ = false;
        }
        if (mipi_started_) {
            AX_MIPI_RX_Stop(kMipiId);
            mipi_started_ = false;
        }
        if (sns_clk_open_) {
            AX_ISP_CloseSnsClk(kClkId);
            sns_clk_open_ = false;
        }
        if (mipi_inited_) {
            AX_MIPI_RX_DeInit();
            mipi_inited_ = false;
        }
        if (vin_inited_) {
            AX_VIN_Deinit();
            vin_inited_ = false;
        }
        if (pool_inited_) {
            AX_POOL_Exit();
            pool_inited_ = false;
        }
        if (sns_dl_) {
            dlclose(sns_dl_);
            sns_dl_ = nullptr;
            sns_ = nullptr;
        }
        if (sys_acquired_) {
            axera_rt::sys_release();
            sys_acquired_ = false;
        }
        initialised_ = false;
    }

    std::mutex api_mutex_;
    std::atomic<bool> running_{false};
    std::atomic<bool> settle_stop_{false};
    std::thread capture_thread_;
    std::thread settle_thread_;
    CaptureFrameCallback frame_cb_;

    uint32_t width_ = 0;
    uint32_t height_ = 0;
    uint32_t fps_ = 0;
    SensorPreset preset_;

    void* sns_dl_ = nullptr;
    AX_SENSOR_REGISTER_FUNC_T* sns_ = nullptr;

    bool initialised_ = false;
    bool sys_acquired_ = false;
    bool vin_inited_ = false;
    bool mipi_inited_ = false;
    bool pool_inited_ = false;
    bool sns_clk_open_ = false;
    bool mipi_started_ = false;
    bool vin_dev_created_ = false;
    bool vin_pipe_created_ = false;
    bool sns_registered_ = false;
    bool isp_created_ = false;
    bool ae_registered_ = false;
    bool awb_registered_ = false;
    bool isp_opened_ = false;
    bool vin_chn_enabled_ = false;
    bool vin_pipe_started_ = false;
    bool isp_started_ = false;
    bool vin_dev_enabled_ = false;
    bool isp_streaming_ = false;
};

#else
// Stub (no AXERA_SYSROOT capture headers/libs): keeps host/CI builds compilable.
class AxeraCapture : public CaptureBackend {
public:
    bool init(const CaptureConfig& cfg, std::string* err) override {
        (void)cfg;
        if (err) {
            *err = "axera capture backend: SDK headers/libraries not available at "
                   "build time (AXERA_HAS_CAPTURE_SDK not defined); rebuild with "
                   "AXERA_SYSROOT pointing at an Axera MSP sysroot";
        }
        return false;
    }

    bool start(CaptureFrameCallback cb, std::string* err) override {
        (void)cb;
        if (err) *err = "axera capture backend is not available (stub build)";
        return false;
    }

    void stop() override {}
    bool isRunning() const override { return false; }
    RawPixelFormat outputFormat() const override { return RawPixelFormat::Nv12; }
};
#endif

}  // namespace

std::shared_ptr<CaptureBackend> create_axera_capture_backend(const CaptureConfig& cfg) {
    (void)cfg;
    return std::make_shared<AxeraCapture>();
}
