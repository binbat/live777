use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Detect the C++ standard library name preferred by the active C++ compiler.
///
/// On most Linux targets the default compiler is g++ which links libstdc++.
/// On clang-based toolchains or macOS the preferred name is `c++` (libc++ on
/// Apple platforms, often still libstdc++ on Linux clang).  This avoids the
/// previous hard-coded `stdc++` which fails on libc++-only systems.
/// Result of probing a pkg-config library in a specific environment.
struct ProbedLibrary {
    include_paths: Vec<PathBuf>,
    link_paths: Vec<PathBuf>,
    libs: Vec<String>,
}

fn read_needed_libraries(lib_path: &Path, triplet: &str) -> Vec<String> {
    for readelf in [format!("{triplet}-readelf"), "readelf".to_string()] {
        let Ok(output) = Command::new(&readelf).args(["-d"]).arg(lib_path).output() else {
            continue;
        };

        if !output.status.success() {
            continue;
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        return stdout
            .lines()
            .filter(|line| line.contains("(NEEDED)"))
            .filter_map(|line| {
                let start = line.find('[')? + 1;
                let end = line[start..].find(']')? + start;
                Some(line[start..end].to_string())
            })
            .collect();
    }

    Vec::new()
}

fn linked_library_path(search_dirs: &[PathBuf], lib_name: &str) -> Option<PathBuf> {
    search_dirs
        .iter()
        .map(|dir| dir.join(format!("lib{lib_name}.so")))
        .find(|path| path.exists())
}

fn needed_library_path(search_dirs: &[PathBuf], needed: &str) -> Option<PathBuf> {
    search_dirs
        .iter()
        .map(|dir| dir.join(needed))
        .find(|path| path.exists())
}

fn should_link_needed_library(name: &str) -> bool {
    ![
        "ld-linux-",
        "libc.so.",
        "libcamera-base.so.",
        "libdl.so.",
        "libgcc_s.so.",
        "libm.so.",
        "libpthread.so.",
        "librt.so.",
        "libstdc++.so.",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
}

fn emit_sysroot_needed_libraries(search_dirs: &[PathBuf], roots: &[String], triplet: &str) {
    let mut pending: Vec<PathBuf> = roots
        .iter()
        .filter_map(|root| linked_library_path(search_dirs, root))
        .collect();
    let mut visited = Vec::new();
    let mut emitted = Vec::new();

    while let Some(lib_path) = pending.pop() {
        if visited.contains(&lib_path) {
            continue;
        }
        visited.push(lib_path.clone());

        for needed in read_needed_libraries(&lib_path, triplet) {
            let Some(needed_path) = needed_library_path(search_dirs, &needed) else {
                continue;
            };

            if !should_link_needed_library(&needed) || emitted.contains(&needed) {
                if !visited.contains(&needed_path) {
                    pending.push(needed_path);
                }
                continue;
            }

            println!("cargo:rustc-link-lib=dylib:+verbatim={needed}");
            emitted.push(needed);
            pending.push(needed_path);
        }
    }
}

/// Probe `libcamera` via pkg-config inside the given sysroot without mutating
/// the current process environment.
fn probe_libcamera_in_sysroot(sysroot: &Path, triplet: &str) -> Option<ProbedLibrary> {
    let pkg_config_path = sysroot.join(format!("usr/lib/{triplet}/pkgconfig"));

    let output = Command::new("pkg-config")
        .env("PKG_CONFIG_SYSROOT_DIR", sysroot.as_os_str())
        .env("PKG_CONFIG_PATH", pkg_config_path.as_os_str())
        .env("PKG_CONFIG_ALLOW_CROSS", "1")
        .args(["--cflags", "--libs", "libcamera"])
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut result = ProbedLibrary {
        include_paths: Vec::new(),
        link_paths: Vec::new(),
        libs: Vec::new(),
    };

    for token in stdout.split_whitespace() {
        if let Some(path) = token.strip_prefix("-I") {
            result.include_paths.push(PathBuf::from(path));
        } else if let Some(path) = token.strip_prefix("-L") {
            result.link_paths.push(PathBuf::from(path));
        } else if let Some(lib) = token.strip_prefix("-l") {
            result.libs.push(lib.to_string());
        }
    }

    Some(result)
}

fn detect_cpp_stdlib(target_os: &str) -> String {
    // Allow explicit override for cross-compilation environments.
    if let Ok(name) = env::var("LIVEHAL_CXX_STDLIB") {
        return name;
    }

    let compiler = cc::Build::new().cpp(true).get_compiler();
    let path = compiler.path().to_string_lossy().to_lowercase();

    if path.contains("clang") {
        // On Apple platforms clang links libc++ via the `c++` surrogate.
        // On Linux, clang typically defaults to libstdc++ unless
        // `-stdlib=libc++` is explicitly passed.  Use the Cargo target OS
        // rather than the build host OS so cross-compilation picks the right
        // library.
        if target_os == "macos" {
            "c++".to_string()
        } else {
            "stdc++".to_string()
        }
    } else {
        // g++ and most other Linux toolchains default to libstdc++.
        "stdc++".to_string()
    }
}

/// Derive the C++ compiler sitting next to a cross gcc linker
/// (`...-<triplet>-gcc` -> `...-<triplet>-g++`).  Returns None when the
/// linker name is not a recognizable gcc driver or the g++ does not exist.
fn derive_cross_cxx(linker: &str) -> Option<PathBuf> {
    let path = Path::new(linker);
    let name = path.file_name()?.to_str()?;
    let cxx_name = match name.strip_suffix("-gcc") {
        Some(base) => format!("{base}-g++"),
        None => format!("{}-c++", name.strip_suffix("-cc")?),
    };
    let cxx = path.with_file_name(cxx_name);
    cxx.exists().then_some(cxx)
}

fn main() {
    // Rebuild when environment variables that affect sysroot/linker selection
    // change.
    println!("cargo:rerun-if-env-changed=RPI_SYSROOT");
    println!("cargo:rerun-if-env-changed=RDK_SYSROOT");
    println!("cargo:rerun-if-env-changed=RKMPP_SYSROOT");
    println!("cargo:rerun-if-env-changed=SUNXI_SYSROOT");
    println!("cargo:rerun-if-env-changed=LIVEHAL_CXX_STDLIB");
    println!("cargo:rerun-if-env-changed=LIVEHAL_RDK_ALLOW_UNDEFINED");

    shim_musl_unwind();

    // The stub and the C++ library define the same source_pipeline_*
    // symbols — compile the stub only when the CMake build did not run,
    // otherwise the linker would see a double definition.
    if !build_native_pipeline() {
        build_stub_pipeline();
    }
}

/// riscv32 musl cross builds (e.g. Allwinner V861 with a Xuantie toolchain):
/// rustc's musl std links `-lunwind`, but the toolchain ships no libunwind —
/// its `libgcc_eh.a` provides the same `_Unwind_*` Itanium ABI.  Copy it as
/// `libunwind.a` into an OUT_DIR shim and add that dir to the link search
/// path.  No-op outside riscv32-musl cross builds or when no cross linker is
/// configured.
fn shim_musl_unwind() {
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target = env::var("TARGET").unwrap_or_default();
    let host = env::var("HOST").unwrap_or_default();
    if target_arch != "riscv32" || target_env != "musl" || target == host {
        return;
    }
    let linker_var = format!(
        "CARGO_TARGET_{}_LINKER",
        target.replace('-', "_").to_uppercase()
    );
    println!("cargo:rerun-if-env-changed={linker_var}");
    let Ok(linker) = env::var(&linker_var) else {
        return;
    };
    let Ok(output) = Command::new(&linker)
        .arg("-print-file-name=libgcc_eh.a")
        .output()
    else {
        return;
    };
    let libgcc_eh = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim().to_string());
    // -print-file-name echoes the bare name when the file does not exist.
    if !output.status.success() || !libgcc_eh.is_absolute() || !libgcc_eh.exists() {
        return;
    }
    let shim = PathBuf::from(env::var("OUT_DIR").unwrap()).join("unwind-shim");
    std::fs::create_dir_all(&shim).unwrap();
    std::fs::copy(&libgcc_eh, shim.join("libunwind.a")).unwrap();
    println!("cargo:rustc-link-search=native={}", shim.display());
}

/// Compile the stub source_pipeline_* symbols
/// (native-pipeline/stub_pipeline.c) so Rust-only feature combos (e.g.
/// `encoder-opus` alone) still link: src/native_ffi.rs declares the externs
/// unconditionally, but the C++ library that defines them is only built when
/// a C++ capture/encoder backend is enabled on Linux.
fn build_stub_pipeline() {
    println!("cargo:rerun-if-changed=native-pipeline/stub_pipeline.c");
    cc::Build::new()
        .file("native-pipeline/stub_pipeline.c")
        .compile("native-pipeline-stub");
}

/// Build the C++ native-pipeline library when a C++ capture/encoder backend
/// is enabled on Linux.  Returns whether the CMake build ran.
fn build_native_pipeline() -> bool {
    let has_capture_libcamera = env::var("CARGO_FEATURE_CAPTURE_LIBCAMERA").is_ok();
    let has_capture_v4l2 = env::var("CARGO_FEATURE_CAPTURE_V4L2").is_ok();
    let has_capture_mock = env::var("CARGO_FEATURE_CAPTURE_MOCK").is_ok();
    let has_capture_v861 = env::var("CARGO_FEATURE_CAPTURE_V861").is_ok();
    let has_encoder_v4l2_m2m = env::var("CARGO_FEATURE_ENCODER_V4L2_M2M").is_ok();
    let has_encoder_rdk = env::var("CARGO_FEATURE_ENCODER_RDK").is_ok();
    let has_encoder_rkmpp = env::var("CARGO_FEATURE_ENCODER_RKMPP").is_ok();
    let has_encoder_cedar = env::var("CARGO_FEATURE_ENCODER_CEDAR").is_ok();

    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    // Native C++ backends (V4L2, libcamera, encoder) require Linux
    // kernel headers.  On non-Linux hosts (macOS, Windows), skip CMake
    // entirely to avoid compiling kernel-dependent code.
    if target_os != "linux" {
        if has_capture_libcamera
            || has_capture_v4l2
            || has_capture_mock
            || has_capture_v861
            || has_encoder_v4l2_m2m
            || has_encoder_rdk
            || has_encoder_rkmpp
            || has_encoder_cedar
        {
            println!(
                "cargo:warning=native backend requires Linux (current: {target_os}); \
                 CMake build skipped. Use a Linux target or omit native features."
            );
        }
        return false;
    }

    // RDK X5 backend requires aarch64 Linux (ARM NEON + Horizon SDK).
    // On x86_64 Linux (e.g. CI all-features), RDK is disabled but
    // host-safe backends (v4l2, v4l2-m2m) still compile.
    let rdk_available = has_encoder_rdk && target_arch == "aarch64";
    if has_encoder_rdk && !rdk_available {
        println!(
            "cargo:warning=encoder-rdk requires aarch64 (current: {target_arch}); \
             falling back to generic-v4l2."
        );
    }

    // Rockchip MPP encoder also requires aarch64 Linux (RK35xx, RV11xx SoCs).
    let rkmpp_available = has_encoder_rkmpp && target_arch == "aarch64";
    if has_encoder_rkmpp && !rkmpp_available {
        println!(
            "cargo:warning=encoder-rkmpp requires aarch64 (current: {target_arch}); \
             falling back to generic-v4l2."
        );
    }

    // Allwinner cedar VE userspace SDK: aarch64 (A733 / sun60iw2, v1 shared-
    // library API) and riscv32 (V861 / sun252iw1, v2 queue API — the merged
    // static archive is produced by CMake; see native-pipeline/CMakeLists.txt).
    let cedar_available =
        has_encoder_cedar && (target_arch == "aarch64" || target_arch == "riscv32");
    if has_encoder_cedar && !cedar_available {
        println!(
            "cargo:warning=encoder-cedar requires aarch64 or riscv32 (current: {target_arch}); \
             falling back to generic-v4l2."
        );
    }

    // Allwinner V861 libisp capture: riscv32-only backend on the Tina SDK
    // libisp (static musl archives in SUNXI_SYSROOT, merged by CMake).
    let v861_capture_available = has_capture_v861 && target_arch == "riscv32";
    if has_capture_v861 && !v861_capture_available {
        println!(
            "cargo:warning=capture-v861 requires riscv32 (current: {target_arch}); \
             the v861 backend will not be built."
        );
    }

    // Target triplet for sysroot pkg-config paths.
    let target_triplet = match target_arch.as_str() {
        "aarch64" => "aarch64-linux-gnu",
        "arm" => "arm-linux-gnueabihf",
        "riscv32" => "riscv32-unknown-linux-musl",
        "x86_64" => "x86_64-linux-gnu",
        other => {
            println!(
                "cargo:warning=unknown target architecture '{other}', \
                 defaulting triplet to x86_64-linux-gnu"
            );
            "x86_64-linux-gnu"
        }
    };

    // Encoder-only without capture: warn and skip CMake.
    // The SourcePipeline requires a capture backend — encoder-only builds
    // have no standalone pipeline.  Use a native-* preset or enable a
    // capture-* feature alongside the encoder.
    if !has_capture_libcamera && !has_capture_v4l2 && !has_capture_mock && !v861_capture_available {
        if has_encoder_v4l2_m2m || has_encoder_rdk || has_encoder_rkmpp || has_encoder_cedar {
            println!(
                "cargo:warning=encoder feature(s) enabled without any capture-* feature; \
                 CMake build skipped."
            );
            println!(
                "cargo:warning=Use a native-* preset (e.g. native-rdk, native-rkmpp) or enable \
                 capture-v4l2 / capture-libcamera / capture-mock / capture-v861 alongside the encoder."
            );
        }
        return false;
    }

    // Native backend selection — inferred from enabled capture/encoder features.
    // libcamera is Pi-specific; rdk-x5 is aarch64-specific; rkmpp uses Rockchip
    // MPP on aarch64; otherwise generic-v4l2.  The mock capture is
    // platform-neutral: it pairs with whichever encoder branch is selected.
    // capture-libcamera and encoder-rdk are mutually exclusive presets; if both
    // are enabled (e.g. `cargo --all-features`), prefer the libcamera backend and
    // ignore encoder-rdk instead of panicking.
    let native_backend = if has_capture_libcamera {
        if has_encoder_rdk {
            println!(
                "cargo:warning=capture-libcamera and encoder-rdk are incompatible; \
                 encoder-rdk will be ignored for this build"
            );
        }
        if has_encoder_rkmpp {
            println!(
                "cargo:warning=capture-libcamera and encoder-rkmpp are incompatible; \
                 encoder-rkmpp will be ignored for this build"
            );
        }
        if has_encoder_cedar {
            println!(
                "cargo:warning=capture-libcamera and encoder-cedar are incompatible; \
                 encoder-cedar will be ignored for this build"
            );
        }
        "rpi".to_string()
    } else if has_encoder_rdk && rdk_available {
        "rdk-x5".to_string()
    } else if has_encoder_rkmpp && rkmpp_available {
        "rkmpp".to_string()
    } else if (has_encoder_cedar && cedar_available) || v861_capture_available {
        "sunxi".to_string()
    } else if has_capture_v4l2 || has_encoder_v4l2_m2m || has_capture_mock {
        "generic-v4l2".to_string()
    } else {
        return false;
    };

    // Rerun-if-changed — all source files that affect the native build
    println!("cargo:rerun-if-changed=native-pipeline/CMakeLists.txt");

    // Core pipeline files
    println!("cargo:rerun-if-changed=native-pipeline/src/pipeline/source_pipeline.cpp");
    println!("cargo:rerun-if-changed=native-pipeline/src/pipeline/backend_factory.cpp");
    println!("cargo:rerun-if-changed=native-pipeline/include/source_pipeline_ffi.h");
    println!("cargo:rerun-if-changed=native-pipeline/include/capture_backend.h");
    println!("cargo:rerun-if-changed=native-pipeline/include/encoder_backend.h");
    println!("cargo:rerun-if-changed=native-pipeline/include/media_types.h");
    println!("cargo:rerun-if-changed=native-pipeline/include/v4l2_m2m_format.h");

    if rdk_available {
        println!("cargo:rerun-if-changed=native-pipeline/encoder_rdk.cpp");
    }
    if has_encoder_rkmpp {
        println!("cargo:rerun-if-changed=native-pipeline/encoder_rkmpp.cpp");
    }
    if has_encoder_cedar {
        println!("cargo:rerun-if-changed=native-pipeline/encoder_cedar.cpp");
        println!("cargo:rerun-if-changed=native-pipeline/encoder_cedar_v2.cpp");
        println!("cargo:rerun-if-changed=native-pipeline/cedarc_log_stub.c");
        println!("cargo:rerun-if-changed=native-pipeline/sunxi_isp.cpp");
        println!("cargo:rerun-if-changed=native-pipeline/include/sunxi_isp.h");
    }
    if has_capture_v861 {
        println!("cargo:rerun-if-changed=native-pipeline/v861_capture.cpp");
    }
    if native_backend == "sunxi"
        && let Ok(sysroot) = env::var("SUNXI_SYSROOT")
    {
        let sysroot = PathBuf::from(sysroot);
        for rel in [
            "include/vencoder.h",
            "lib/libvencoder.a",
            "lib/libisp_v861.a",
        ] {
            let p = sysroot.join(rel);
            if p.exists() {
                println!("cargo:rerun-if-changed={}", p.display());
            }
        }
    }
    if has_capture_v4l2 && rdk_available {
        println!("cargo:rerun-if-changed=native-pipeline/v4l2_capture_rdk.cpp");
    }
    if has_capture_libcamera {
        println!("cargo:rerun-if-changed=native-pipeline/camera.cpp");
    }
    if has_encoder_v4l2_m2m {
        println!("cargo:rerun-if-changed=native-pipeline/encoder.cpp");
    }
    if has_capture_v4l2 && !rdk_available {
        println!("cargo:rerun-if-changed=native-pipeline/v4l2_capture.cpp");
    }
    if has_capture_mock {
        println!("cargo:rerun-if-changed=native-pipeline/mock_capture.cpp");
    }

    // Track whether libcamera link flags were already emitted via pkg-config.
    let mut libcamera_linked = false;

    // Setup sysroot paths
    if native_backend == "rdk-x5" {
        if let Ok(sysroot) = env::var("RDK_SYSROOT") {
            let sysroot = PathBuf::from(sysroot);
            println!(
                "cargo:rustc-link-search=native={}",
                sysroot.join("usr/lib").display()
            );
            println!(
                "cargo:rustc-link-search=native={}",
                sysroot.join("lib").display()
            );
        }
    } else if native_backend == "rkmpp" {
        // Rockchip MPP: link from a clean directory (no libc) to avoid
        // pulling in the sysroot's older libc instead of the toolchain's.
        if let Ok(sysroot) = env::var("RKMPP_SYSROOT") {
            let sysroot = PathBuf::from(sysroot);
            println!(
                "cargo:rustc-link-search=native={}",
                sysroot.join("mpp-lib").display()
            );
        }
    } else if native_backend == "rpi" {
        if let Ok(sysroot) = env::var("RPI_SYSROOT") {
            let sysroot = PathBuf::from(sysroot);
            let sysroot_lib_dirs = [
                sysroot.join(format!("usr/lib/{target_triplet}")),
                sysroot.join(format!("lib/{target_triplet}")),
            ];

            for dir in &sysroot_lib_dirs {
                println!("cargo:rustc-link-search=native={}", dir.display());
            }

            // Find libcamera via pkg-config inside the sysroot without
            // mutating the global process environment.
            if let Some(lib) = probe_libcamera_in_sysroot(&sysroot, target_triplet) {
                for path in lib.include_paths {
                    println!("cargo:include={}", path.display());
                }
                for path in lib.link_paths {
                    println!("cargo:rustc-link-search=native={}", path.display());
                }
                for lib_name in &lib.libs {
                    println!("cargo:rustc-link-lib=dylib={}", lib_name);
                }
                emit_sysroot_needed_libraries(&sysroot_lib_dirs, &lib.libs, target_triplet);
                libcamera_linked = true;
            }
        } else {
            // No sysroot: fall back to host pkg-config and link against it.
            let mut config = pkg_config::Config::new();
            config.atleast_version("0.1");
            if let Ok(lib) = config.probe("libcamera") {
                for path in lib.include_paths {
                    println!("cargo:include={}", path.display());
                }
                for path in lib.link_paths {
                    println!("cargo:rustc-link-search=native={}", path.display());
                }
                for lib_name in lib.libs {
                    println!("cargo:rustc-link-lib=dylib={}", lib_name);
                }
                libcamera_linked = true;
            }
        }
    } else if native_backend == "sunxi" {
        // Allwinner cedar VE + AWIspApi sysroot is a flat directory:
        //   {SUNXI_SYSROOT}/include  (AWIspApi.h, vencoder.h, ...)
        //   {SUNXI_SYSROOT}/lib      (libvencoder.so, libVE.so, libAWIspApi.so, ...)
        if let Ok(sysroot) = env::var("SUNXI_SYSROOT") {
            let sysroot = PathBuf::from(sysroot);
            println!(
                "cargo:rustc-link-search=native={}",
                sysroot.join("lib").display()
            );
        } else if Path::new("/usr/include/vencoder.h").exists() {
            // Native on-device build: the cedar SDK is installed system-wide
            // (headers in /usr/include, libraries in the multiarch lib dir).
            println!("cargo:rustc-link-search=native=/usr/lib/{target_triplet}");
        }
    }

    // Build the C++ bridge library using CMake
    let mut cmake_config = cmake::Config::new("native-pipeline");
    cmake_config.define("CMAKE_POSITION_INDEPENDENT_CODE", "ON");
    if native_backend == "rpi"
        && let Ok(sysroot) = env::var("RPI_SYSROOT")
    {
        let sysroot = PathBuf::from(sysroot);
        cmake_config.env("PKG_CONFIG_SYSROOT_DIR", sysroot.as_os_str());
        cmake_config.env(
            "PKG_CONFIG_PATH",
            sysroot
                .join(format!("usr/lib/{target_triplet}/pkgconfig"))
                .as_os_str(),
        );
        cmake_config.env("PKG_CONFIG_ALLOW_CROSS", "1");
    }
    if native_backend == "rdk-x5"
        && let Ok(sysroot) = env::var("RDK_SYSROOT")
    {
        cmake_config.define("RDK_SYSROOT", sysroot);
    }
    if native_backend == "rkmpp"
        && let Ok(sysroot) = env::var("RKMPP_SYSROOT")
    {
        cmake_config.define("RKMPP_SYSROOT", sysroot);
    }
    if native_backend == "sunxi"
        && let Ok(sysroot) = env::var("SUNXI_SYSROOT")
    {
        cmake_config.define("SUNXI_SYSROOT", sysroot);
    }

    // Cross-compiling: the cmake crate detects compilers through cc-rs, which
    // honors CC_<target>/CXX_<target>.  When those are unset, derive the
    // gcc/g++ pair from cargo's linker for this target
    // (CARGO_TARGET_<TRIPLE>_LINKER): pointing cargo at a cross gcc is then
    // enough for the C++ side too.  Explicit CC_/CXX_ env always wins; host
    // builds (target == host) are untouched.
    let target = env::var("TARGET").unwrap_or_default();
    let host = env::var("HOST").unwrap_or_default();
    if target != host {
        let target_u = target.replace('-', "_");
        let linker_var = format!("CARGO_TARGET_{}_LINKER", target_u.to_uppercase());
        if let Ok(linker) = env::var(&linker_var) {
            if env::var_os(format!("CC_{target_u}")).is_none()
                && env::var_os("TARGET_CC").is_none()
                && Path::new(&linker).exists()
            {
                cmake_config.define("CMAKE_C_COMPILER", &linker);
            }
            if env::var_os(format!("CXX_{target_u}")).is_none()
                && env::var_os("TARGET_CXX").is_none()
                && let Some(cxx) = derive_cross_cxx(&linker)
            {
                cmake_config.define("CMAKE_CXX_COMPILER", cxx);
            }
        }
    }

    let cedar_v2 = env::var("SUNXI_SYSROOT")
        .ok()
        .and_then(|s| std::fs::read_to_string(Path::new(&s).join("include/vencoder.h")).ok())
        .is_some_and(|header| header.contains("VencCreate("));

    match native_backend.as_str() {
        "rpi" => {
            cmake_config.define("ENABLE_BACKEND_PI", "ON");
            cmake_config.define("ENABLE_BACKEND_RDK_X5", "OFF");
            cmake_config.define(
                "ENABLE_CAPTURE_LIBCAMERA",
                if has_capture_libcamera { "ON" } else { "OFF" },
            );
            cmake_config.define(
                "ENABLE_CAPTURE_V4L2",
                if has_capture_v4l2 { "ON" } else { "OFF" },
            );
            cmake_config.define(
                "ENABLE_CAPTURE_MOCK",
                if has_capture_mock { "ON" } else { "OFF" },
            );
            cmake_config.define("ENABLE_CAPTURE_V861", "OFF");
            cmake_config.define(
                "ENABLE_ENCODER_V4L2_M2M",
                if has_encoder_v4l2_m2m { "ON" } else { "OFF" },
            );
            cmake_config.define("ENABLE_ENCODER_RDK_X5", "OFF");
            cmake_config.define("ENABLE_ENCODER_RKMPP", "OFF");
            cmake_config.define("ENABLE_ENCODER_CEDAR", "OFF");
            cmake_config.define("ENABLE_BACKEND_SUNXI", "OFF");
        }
        "rdk-x5" => {
            cmake_config.define("ENABLE_BACKEND_PI", "OFF");
            cmake_config.define(
                "ENABLE_BACKEND_RDK_X5",
                if rdk_available { "ON" } else { "OFF" },
            );
            cmake_config.define("ENABLE_CAPTURE_LIBCAMERA", "OFF");
            cmake_config.define(
                "ENABLE_CAPTURE_V4L2",
                if has_capture_v4l2 { "ON" } else { "OFF" },
            );
            cmake_config.define(
                "ENABLE_CAPTURE_MOCK",
                if has_capture_mock { "ON" } else { "OFF" },
            );
            cmake_config.define("ENABLE_CAPTURE_V861", "OFF");
            cmake_config.define(
                "ENABLE_ENCODER_V4L2_M2M",
                if has_encoder_v4l2_m2m { "ON" } else { "OFF" },
            );
            cmake_config.define(
                "ENABLE_ENCODER_RDK_X5",
                if rdk_available { "ON" } else { "OFF" },
            );
            cmake_config.define("ENABLE_ENCODER_RKMPP", "OFF");
            cmake_config.define("ENABLE_ENCODER_CEDAR", "OFF");
            cmake_config.define("ENABLE_BACKEND_SUNXI", "OFF");
        }
        "generic-v4l2" => {
            cmake_config.define("ENABLE_BACKEND_PI", "OFF");
            cmake_config.define("ENABLE_BACKEND_RDK_X5", "OFF");
            cmake_config.define("ENABLE_CAPTURE_LIBCAMERA", "OFF");
            cmake_config.define(
                "ENABLE_CAPTURE_V4L2",
                if has_capture_v4l2 { "ON" } else { "OFF" },
            );
            cmake_config.define(
                "ENABLE_CAPTURE_MOCK",
                if has_capture_mock { "ON" } else { "OFF" },
            );
            cmake_config.define("ENABLE_CAPTURE_V861", "OFF");
            cmake_config.define(
                "ENABLE_ENCODER_V4L2_M2M",
                if has_encoder_v4l2_m2m { "ON" } else { "OFF" },
            );
            cmake_config.define("ENABLE_ENCODER_RDK_X5", "OFF");
            cmake_config.define("ENABLE_ENCODER_RKMPP", "OFF");
            cmake_config.define("ENABLE_ENCODER_CEDAR", "OFF");
            cmake_config.define("ENABLE_BACKEND_SUNXI", "OFF");
        }
        "rkmpp" => {
            cmake_config.define("ENABLE_BACKEND_PI", "OFF");
            cmake_config.define("ENABLE_BACKEND_RDK_X5", "OFF");
            cmake_config.define("ENABLE_CAPTURE_LIBCAMERA", "OFF");
            cmake_config.define(
                "ENABLE_CAPTURE_V4L2",
                if has_capture_v4l2 { "ON" } else { "OFF" },
            );
            cmake_config.define(
                "ENABLE_CAPTURE_MOCK",
                if has_capture_mock { "ON" } else { "OFF" },
            );
            cmake_config.define("ENABLE_CAPTURE_V861", "OFF");
            cmake_config.define("ENABLE_ENCODER_V4L2_M2M", "OFF");
            cmake_config.define("ENABLE_ENCODER_RDK_X5", "OFF");
            cmake_config.define("ENABLE_ENCODER_RKMPP", "ON");
            cmake_config.define("ENABLE_ENCODER_CEDAR", "OFF");
            cmake_config.define("ENABLE_BACKEND_SUNXI", "OFF");
        }
        "sunxi" => {
            let use_cedar_encoder = has_encoder_cedar && cedar_available;
            let use_v4l2_m2m_encoder = !use_cedar_encoder && has_encoder_v4l2_m2m;
            // A733 V4L2 capture uses dlopen'd AWIspApi hooks via sunxi_isp.cpp;
            // V861 riscv32 musl links static libisp via capture-v861 instead.
            let use_sunxi_isp_hooks = target_arch == "aarch64" && has_capture_v4l2;
            cmake_config.define("ENABLE_BACKEND_PI", "OFF");
            cmake_config.define("ENABLE_BACKEND_RDK_X5", "OFF");
            cmake_config.define(
                "ENABLE_BACKEND_SUNXI",
                if use_sunxi_isp_hooks { "ON" } else { "OFF" },
            );
            cmake_config.define("ENABLE_CAPTURE_LIBCAMERA", "OFF");
            cmake_config.define(
                "ENABLE_CAPTURE_V4L2",
                if has_capture_v4l2 { "ON" } else { "OFF" },
            );
            cmake_config.define(
                "ENABLE_CAPTURE_MOCK",
                if has_capture_mock { "ON" } else { "OFF" },
            );
            cmake_config.define(
                "ENABLE_CAPTURE_V861",
                if v861_capture_available { "ON" } else { "OFF" },
            );
            cmake_config.define(
                "ENABLE_ENCODER_V4L2_M2M",
                if use_v4l2_m2m_encoder { "ON" } else { "OFF" },
            );
            cmake_config.define("ENABLE_ENCODER_RDK_X5", "OFF");
            cmake_config.define("ENABLE_ENCODER_RKMPP", "OFF");
            cmake_config.define(
                "ENABLE_ENCODER_CEDAR",
                if use_cedar_encoder { "ON" } else { "OFF" },
            );
        }
        other => panic!(
            "unsupported native backend '{other}'. \
             Expected 'rpi', 'rdk-x5', 'rkmpp', 'sunxi', or 'generic-v4l2'"
        ),
    }

    let dst = cmake_config.build();
    let cmake_ran = true;

    println!("cargo:rustc-link-search=native={}/lib", dst.display());
    println!("cargo:rustc-link-lib=static=native-pipeline");

    // Link C++ standard library.  Prefer the compiler's default (g++ ->
    // libstdc++, clang++ -> libc++ / libstdc++ depending on platform) rather
    // than hard-coding libstdc++.  Under crt-static (e.g. the riscv32 musl
    // V861 build) request the static archive: a dylib request would make the
    // final binary dynamically linked despite crt-static.
    let cpp_stdlib = detect_cpp_stdlib(&target_os);
    let crt_static = env::var("CARGO_CFG_TARGET_FEATURE")
        .unwrap_or_default()
        .split(',')
        .any(|f| f == "crt-static");
    if crt_static {
        // rustc resolves static= libraries itself, without consulting the
        // gcc driver's search dirs — point it at the toolchain's copy.
        let target = env::var("TARGET").unwrap_or_default();
        let linker_var = format!(
            "CARGO_TARGET_{}_LINKER",
            target.replace('-', "_").to_uppercase()
        );
        if let Ok(linker) = env::var(&linker_var)
            && let Ok(output) = Command::new(&linker)
                .arg(format!("-print-file-name=lib{cpp_stdlib}.a"))
                .output()
            && output.status.success()
        {
            let lib = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim().to_string());
            if lib.is_absolute()
                && lib.exists()
                && let Some(dir) = lib.parent()
            {
                println!("cargo:rustc-link-search=native={}", dir.display());
            }
        }
    }
    let link_kind = if crt_static { "static" } else { "dylib" };
    println!("cargo:rustc-link-lib={link_kind}={cpp_stdlib}");

    // Platform-specific native libraries
    if native_backend == "rdk-x5" {
        let rdk_sysroot = env::var("RDK_SYSROOT").unwrap_or_else(|_| {
            panic!(
                "RDK_SYSROOT must be set for RDK X5 builds. \
                 Point it to the Horizon SDK sysroot."
            );
        });
        let rdk_sysroot = PathBuf::from(rdk_sysroot);
        println!(
            "cargo:rustc-link-search=native={}",
            rdk_sysroot.join("usr/hobot/lib").display()
        );
        println!(
            "cargo:rustc-link-search=native={}",
            rdk_sysroot.join("usr/lib").display()
        );
        println!(
            "cargo:rustc-link-search=native={}",
            rdk_sysroot.join("lib").display()
        );
        println!("cargo:rustc-link-lib=dylib=multimedia");
        println!("cargo:rustc-link-lib=dylib=hbmem");
        println!("cargo:rustc-link-lib=dylib=vpf");

        // By default we want link-time errors to surface missing symbols.
        // In cross-compilation scenarios where the sysroot is incomplete,
        // allow relaxed linking via LIVEHAL_RDK_ALLOW_UNDEFINED=1.
        if env::var("LIVEHAL_RDK_ALLOW_UNDEFINED").is_ok() {
            println!("cargo:rustc-link-arg=-Wl,--allow-shlib-undefined");
            println!("cargo:rustc-link-arg=-Wl,--unresolved-symbols=ignore-in-shared-libs");
        }
    } else if native_backend == "rkmpp" {
        // Rockchip MPP: prefer RKMPP_SYSROOT for cross-compilation,
        // otherwise assumes system-installed rockchip_mpp (e.g. Orange Pi).
        println!("cargo:rustc-link-lib=dylib=rockchip_mpp");
    } else if native_backend == "sunxi" {
        // cedar VE userspace libraries for the real cedar backend (only
        // compiled when the SDK headers are available, see CMake).
        // AWIspApi is intentionally NOT linked: sunxi_isp.cpp dlopen()s it at
        // runtime. Link when a sysroot is present (cross builds) or when the
        // SDK is installed system-wide (native on-device builds), so a no-SDK
        // stub build still links cleanly.
        let use_cedar_v2 = has_encoder_cedar && cedar_available && cedar_v2;
        if use_cedar_v2 || v861_capture_available {
            // V861 / sun252iw1 (riscv32): the SDK ships prebuilt static
            // archives with circular cross-references; CMake merged them into
            // libcedar_v861_merged.a / libisp_v861_merged.a in the cmake build
            // dir (intra-archive circularity resolves via the archive index,
            // so no --start-group is needed — cargo cannot emit one from a
            // dependency build script). pthread/dl/m come from the musl
            // toolchain via the gcc linker driver.
            println!("cargo:rustc-link-search=native={}/build", dst.display());
        }
        if use_cedar_v2 {
            println!("cargo:rustc-link-lib=static=cedar_v861_merged");
        } else if has_encoder_cedar && cedar_available {
            let system_sdk =
                env::var("SUNXI_SYSROOT").is_err() && Path::new("/usr/include/vencoder.h").exists();
            if env::var("SUNXI_SYSROOT").is_ok() || system_sdk {
                for lib in [
                    "vencoder",
                    "VE",
                    "venc_codec",
                    "cdc_base",
                    "venc_base",
                    "MemAdapter",
                ] {
                    println!("cargo:rustc-link-lib=dylib={lib}");
                }
            }
        }
        if v861_capture_available {
            println!("cargo:rustc-link-lib=static=isp_v861_merged");
        }
    } else if has_capture_libcamera && !libcamera_linked {
        println!("cargo:rustc-link-lib=dylib=camera");
        println!("cargo:rustc-link-lib=dylib=camera-base");
        println!("cargo:rustc-link-lib=dylib=event");
    }

    cmake_ran
}
