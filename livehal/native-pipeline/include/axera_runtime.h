//! Ref-counted process-global Axera MSP `AX_SYS_Init` / `AX_SYS_Deinit` guard.
//!
//! Shared between `axera_capture.cpp` and `encoder_axera.cpp` so both backends
//! can initialize and tear down in any order (including online-channel pipelines
//! where capture and encoder share the same process-global MSP runtime) without
//! double-initializing or prematurely tearing down `AX_SYS`.

#pragma once

#if defined(AXERA_HAS_VENC_SDK) || defined(AXERA_HAS_CAPTURE_SDK)

#include <cstdio>
#include <mutex>
#include <string>

extern "C" {
#include "ax_global_type.h"
#include "ax_sys_api.h"
}

namespace axera_rt {

struct SysGuardState {
    std::mutex mu;
    int ref_count = 0;
};

inline SysGuardState& sys_state() {
    static SysGuardState state;
    return state;
}

inline bool sys_acquire(std::string* err) {
    auto& s = sys_state();
    std::lock_guard<std::mutex> lock(s.mu);
    if (s.ref_count == 0) {
        AX_S32 ret = AX_SYS_Init();
        if (ret != AX_SUCCESS) {
            if (err) {
                char buf[96];
                std::snprintf(buf, sizeof(buf), "axera: AX_SYS_Init failed (0x%x)",
                              static_cast<unsigned>(ret));
                *err = buf;
            }
            return false;
        }
    }
    ++s.ref_count;
    return true;
}

inline void sys_release() {
    auto& s = sys_state();
    std::lock_guard<std::mutex> lock(s.mu);
    if (s.ref_count > 0) {
        --s.ref_count;
        if (s.ref_count == 0) {
            AX_SYS_Deinit();
        }
    }
}

}  // namespace axera_rt

#endif
