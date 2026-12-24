//! Build the vendored llama.cpp and generate raw FFI bindings.
//!
//! The llama.cpp checkout is pinned at `third_party/llama.cpp` (v1.2.0, see
//! `docs/`). When missing, the build script clones it there automatically
//! (shallow clone). Override the location with `BICYCLE_LLAMA_CPP_DIR`; that
//! path is never auto-populated — a missing explicit checkout is an error.
//!
//! Environment knobs:
//! - `BICYCLE_LLAMA_VULKAN=1`: enable the Vulkan backend (Android/desktop).
//! - `BICYCLE_LLAMA_METAL=0`: disable Metal on macOS (enabled by default on
//!   `*-apple-darwin` targets, with the Metal shader library embedded).
//! - `BICYCLE_LLAMA_OPENMP=1`: enable OpenMP in ggml (off by default).
//! - `BICYCLE_LLAMA_PROFILE`: CMake build type (default `Release`).
//! - `CMAKE` / `PATH`: locate cmake; the Android SDK and Visual Studio
//!   installations are searched automatically.

use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

/// Upstream release pinned by this crate; cloned on demand when the checkout
/// is missing. Keep in sync with `docs/llama-cpp.md`.
const LLAMA_CPP_TAG: &str = "v1.2.0";

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let explicit_dir = env::var_os("BICYCLE_LLAMA_CPP_DIR").is_some();
    let llama_dir = env::var_os("BICYCLE_LLAMA_CPP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest_dir.join("../../third_party/llama.cpp"));
    let llama_dir = normalize_path(llama_dir);
    ensure_llama_cpp(&llama_dir, explicit_dir);
    let header = llama_dir.join("include/llama.h");
    println!("cargo:rerun-if-changed={}", header.display());
    println!("cargo:rerun-if-env-changed=BICYCLE_LLAMA_CPP_DIR");
    println!("cargo:rerun-if-env-changed=BICYCLE_LLAMA_VULKAN");
    println!("cargo:rerun-if-env-changed=BICYCLE_LLAMA_METAL");
    println!("cargo:rerun-if-env-changed=BICYCLE_HOST_CC");
    println!("cargo:rerun-if-env-changed=BICYCLE_HOST_CXX");
    println!("cargo:rerun-if-env-changed=BICYCLE_GLSLC");
    println!("cargo:rerun-if-env-changed=BICYCLE_VULKAN_INCLUDE");
    println!("cargo:rerun-if-env-changed=BICYCLE_LLAMA_OPENMP");

    let target = env::var("TARGET").expect("target");
    let is_android = target.contains("android");
    ensure_build_tools(is_android);

    let ndk = is_android.then(find_ndk).flatten();
    if is_android && ndk.is_none() {
        panic!("Android NDK not found (set ANDROID_NDK_HOME or ANDROID_HOME)");
    }

    let lib_dir = build_llama_cpp(&llama_dir, &target, ndk.as_deref());
    emit_links(&lib_dir, &target, ndk.as_deref());

    let bindings = generate_bindings(&llama_dir, &target, ndk.as_deref());
    let out = PathBuf::from(env::var("OUT_DIR").expect("out dir"));
    bindings
        .write_to_file(out.join("bindings.rs"))
        .expect("write bindings");
}

// ============================================================================
// llama.cpp build
// ============================================================================

/// Clone the pinned llama.cpp release into the workspace `third_party` dir
/// when the checkout is missing, so a fresh clone of this repo builds
/// without a manual step. An explicitly configured directory is the user's
/// responsibility: report it as an error instead of writing into it.
fn ensure_llama_cpp(llama_dir: &Path, explicit_dir: bool) {
    if llama_dir.join("include/llama.h").is_file() {
        return;
    }
    if explicit_dir {
        panic!(
            "llama.cpp sources not found at {} (BICYCLE_LLAMA_CPP_DIR).\n\
             Clone https://github.com/ggml-org/llama.cpp at tag {LLAMA_CPP_TAG} there first.",
            llama_dir.display()
        );
    }
    let Some(parent) = llama_dir.parent() else {
        panic!("invalid llama.cpp dir {}", llama_dir.display());
    };
    std::fs::create_dir_all(parent).expect("create third_party dir");
    println!(
        "cargo:warning=llama.cpp not found; cloning tag {LLAMA_CPP_TAG} into {}",
        llama_dir.display()
    );
    let status = Command::new("git")
        .args([
            "clone",
            "--depth",
            "1",
            "--branch",
            LLAMA_CPP_TAG,
            "https://github.com/ggml-org/llama.cpp",
        ])
        .arg(llama_dir)
        .status();
    // A leftover partial clone (e.g. an interrupted earlier build) makes
    // `git clone` fail on a non-empty directory; clean it up so the next
    // build starts fresh.
    if !matches!(status, Ok(s) if s.success()) {
        let _ = std::fs::remove_dir_all(llama_dir);
        panic!(
            "failed to clone llama.cpp tag {LLAMA_CPP_TAG} into {} \
             (git exited with {status:?})",
            llama_dir.display()
        );
    }
    println!(
        "cargo:warning=cloned llama.cpp {LLAMA_CPP_TAG} into {};\
         remove the directory and rebuild to re-fetch",
        llama_dir.display()
    );
}

/// Resolve Metal compilation: default ON on macOS targets, overridable with
/// `BICYCLE_LLAMA_METAL=1/0`. Never enabled on non-Apple targets.
fn metal_enabled(target: &str) -> bool {
    if !target.contains("apple-darwin") {
        return false;
    }
    match env::var("BICYCLE_LLAMA_METAL") {
        Ok(value) => matches!(value.as_str(), "1" | "ON" | "on" | "true"),
        Err(_) => true,
    }
}

fn build_llama_cpp(llama_dir: &Path, target: &str, ndk: Option<&Path>) -> PathBuf {
    let mut cfg = cmake::Config::new(llama_dir);
    let profile = env::var("BICYCLE_LLAMA_PROFILE").unwrap_or_else(|_| "Release".into());
    cfg.profile(&profile)
        .define("BUILD_SHARED_LIBS", "OFF")
        .define("LLAMA_BUILD_TESTS", "OFF")
        .define("LLAMA_BUILD_EXAMPLES", "OFF")
        .define("LLAMA_BUILD_SERVER", "OFF")
        .define("LLAMA_BUILD_TOOLS", "OFF")
        .define("LLAMA_BUILD_COMMON", "OFF")
        .define("LLAMA_BUILD_APP", "OFF")
        .define("LLAMA_BUILD_MTMD", "OFF")
        .define("GGML_BUILD_TESTS", "OFF")
        .define("GGML_BUILD_EXAMPLES", "OFF")
        .define("GGML_CCACHE", "OFF")
        .define(
            "GGML_OPENMP",
            if flag("BICYCLE_LLAMA_OPENMP") {
                "ON"
            } else {
                "OFF"
            },
        )
        .define(
            "GGML_VULKAN",
            if flag("BICYCLE_LLAMA_VULKAN") {
                "ON"
            } else {
                "OFF"
            },
        );

    // Metal acceleration is on by default for Mac PC builds (Apple Silicon
    // and Intel Macs). Embedding the shader library makes the static binary
    // self-contained at runtime (no external .metallib lookup).
    let metal = metal_enabled(target);
    cfg.define("GGML_METAL", if metal { "ON" } else { "OFF" })
        .define("GGML_METAL_EMBED_LIBRARY", if metal { "ON" } else { "OFF" });

    // Vulkan cross-builds need a HOST-side shader generator. Without an
    // explicit host compiler, CMake finds the NDK clang on
    // CMAKE_PROGRAM_PATH and links a Windows exe against Android libs.
    if flag("BICYCLE_LLAMA_VULKAN") {
        if let Some(cc) = env::var_os("BICYCLE_HOST_CC").filter(|v| !v.is_empty()) {
            cfg.define("HOST_C_COMPILER", &cc);
        }
        if let Some(cxx) = env::var_os("BICYCLE_HOST_CXX").filter(|v| !v.is_empty()) {
            cfg.define("HOST_CXX_COMPILER", &cxx);
        }
        if let Some(glslc) = env::var_os("BICYCLE_GLSLC").filter(|v| !v.is_empty()) {
            cfg.define("Vulkan_GLSLC_EXECUTABLE", &glslc);
        }
    }

    if target.contains("android") {
        let ndk = ndk.expect("ndk");
        let host = ndk.join("toolchains/llvm/prebuilt").join(host_tag());
        // The NDK clang wrapper carries the API level; expose it as CC/CXX so
        // the cmake crate's compiler probe uses it too.
        let api = 24;
        let (clang, clangxx) = match target {
            "aarch64-linux-android" => (
                format!("aarch64-linux-android{api}-clang"),
                format!("aarch64-linux-android{api}-clang++"),
            ),
            "armv7-linux-androideabi" => (
                format!("armv7a-linux-androideabi{api}-clang"),
                format!("armv7a-linux-androideabi{api}-clang++"),
            ),
            "x86_64-linux-android" => (
                format!("x86_64-linux-android{api}-clang"),
                format!("x86_64-linux-android{api}-clang++"),
            ),
            _ => (
                format!("i686-linux-android{api}-clang"),
                format!("i686-linux-android{api}-clang++"),
            ),
        };
        // SAFETY: build scripts run on a single thread.
        unsafe {
            env::set_var("CC", host.join("bin").join(format!("{clang}.cmd")));
            env::set_var("CXX", host.join("bin").join(format!("{clangxx}.cmd")));
            env::set_var("AR", host.join("bin/llvm-ar.exe"));
        }
        // The NDK ships vulkan.h but not the C++ wrapper (vulkan.hpp); point
        // the build at a Vulkan-Headers/SDK include dir when given.
        let cxx_flags = env::var_os("BICYCLE_VULKAN_INCLUDE")
            .filter(|value| !value.is_empty())
            .map(|dir| format!("-isystem {}", Path::new(&dir).display()))
            .unwrap_or_default();
        cfg.generator("Ninja")
            .define(
                "CMAKE_TOOLCHAIN_FILE",
                ndk.join("build/cmake/android.toolchain.cmake"),
            )
            .define("ANDROID_ABI", android_abi(target))
            .define("ANDROID_PLATFORM", "android-24")
            .define("ANDROID_STL", "c++_static")
            // The NDK toolchain sets the target triple; override the flag
            // variables so the cmake crate does not inject a bare
            // `--target=<triple>` (which loses the API level).
            .define("CMAKE_C_FLAGS", "")
            .define("CMAKE_CXX_FLAGS", cxx_flags)
            .define("CMAKE_ASM_FLAGS", "")
            // Cross builds cannot tune for the host CPU.
            .define("GGML_NATIVE", "OFF");
    }

    let dst = cfg.build();
    // The install tree is stable across generators; fall back to the build
    // tree when a CMake version skips installing the static libs.
    let install_lib = dst.join("lib");
    if has_libs(&install_lib) {
        return install_lib;
    }
    let build_lib = dst.join("build");
    find_lib_dir(&build_lib).unwrap_or(install_lib)
}

fn has_libs(dir: &Path) -> bool {
    dir.is_dir()
        && std::fs::read_dir(dir).is_ok_and(|mut entries| {
            entries.any(|entry| entry.ok().is_some_and(|e| is_llama_lib(&e.path())))
        })
}

fn find_lib_dir(root: &Path) -> Option<PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if is_llama_lib(&path) {
                    return path.parent().map(Path::to_path_buf);
                }
            }
        }
    }
    None
}

fn is_llama_lib(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    (name == "llama.lib" || name == "libllama.a")
        || ((name.starts_with("ggml") && name.ends_with(".lib"))
            || (name.starts_with("libggml") && name.ends_with(".a")))
}

fn emit_links(lib_dir: &Path, target: &str, ndk: Option<&Path>) {
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    for lib in ["llama", "ggml", "ggml-base", "ggml-cpu"] {
        println!("cargo:rustc-link-lib=static={lib}");
    }
    if flag("BICYCLE_LLAMA_VULKAN") {
        // The backend and its shaderc wrapper are separate static archives.
        println!("cargo:rustc-link-lib=static=ggml-vulkan");
        println!("cargo:rustc-link-lib=static=ggml-vulkan-shaderc-combined");
        println!("cargo:rustc-link-lib=dylib=vulkan");
    }

    if target.contains("windows-msvc") {
        // llama.cpp is C++ and built against the dynamic MSVC runtime.
        println!("cargo:rustc-link-lib=dylib=msvcprt");
        // ggml's CPU backend reads the registry to detect the host CPU.
        println!("cargo:rustc-link-lib=dylib=advapi32");
    } else if target.contains("android") {
        let ndk = ndk.expect("ndk");
        let host = ndk.join("toolchains/llvm/prebuilt").join(host_tag());
        let sysroot_lib = host.join("sysroot/usr/lib").join(arch_include_dir(target));
        // crt objects and the libc stubs live in the API-level subdir;
        // libc++ and friends live in the arch dir. The API dir must come
        // first: the arch dir also contains static libc.a, and a later `-lc`
        // would otherwise resolve to it instead of the libc.so stub, pulling
        // bionic's uninitialized globals into the Rust library.
        println!(
            "cargo:rustc-link-search=native={}",
            sysroot_lib.join("24").display()
        );
        println!("cargo:rustc-link-search=native={}", sysroot_lib.display());
        // libunwind.a ships with the clang resource directory.
        if let Some(dir) = clang_unwind_dir(&host, target) {
            println!("cargo:rustc-link-search=native={}", dir.display());
        }
        // ANDROID_STL=c++_static: NDK ships libc++ and libc++abi.
        println!("cargo:rustc-link-lib=static=c++_static");
        println!("cargo:rustc-link-lib=static=c++abi");
        println!("cargo:rustc-link-lib=static=unwind");
    } else if target.contains("apple") {
        println!("cargo:rustc-link-lib=dylib=c++");
        // The prebuilt llama.cpp enables Accelerate (vDSP), BLAS and Metal on
        // Apple; the backend archives must be linked with their frameworks.
        println!("cargo:rustc-link-lib=framework=Accelerate");
        if lib_dir.join("libggml-blas.a").exists() {
            println!("cargo:rustc-link-lib=static=ggml-blas");
        }
        if lib_dir.join("libggml-metal.a").exists() {
            println!("cargo:rustc-link-lib=static=ggml-metal");
            println!("cargo:rustc-link-lib=framework=Metal");
            println!("cargo:rustc-link-lib=framework=MetalKit");
            println!("cargo:rustc-link-lib=framework=Foundation");
        }
    } else {
        println!("cargo:rustc-link-lib=dylib=stdc++");
    }
}

/// `<ndk>/toolchains/llvm/prebuilt/<host>/lib/clang/<ver>/lib/linux/<arch>`
/// when it contains `libunwind.a`.
fn clang_unwind_dir(host: &Path, target: &str) -> Option<PathBuf> {
    let arch = match target {
        "aarch64-linux-android" => "aarch64",
        "armv7-linux-androideabi" => "arm",
        "x86_64-linux-android" => "x86_64",
        _ => "i386",
    };
    let clang = host.join("lib/clang");
    for version in subdirs(&clang) {
        let dir = version.join("lib/linux").join(arch);
        if dir.join("libunwind.a").is_file() {
            return Some(dir);
        }
    }
    None
}

// ============================================================================
// Bindings
// ============================================================================

fn generate_bindings(llama_dir: &Path, target: &str, ndk: Option<&Path>) -> bindgen::Bindings {
    let header = llama_dir.join("include/llama.h");
    let mut builder = bindgen::Builder::default()
        .header(header.to_string_lossy())
        .clang_arg(format!("-I{}", llama_dir.join("include").display()))
        .clang_arg(format!("-I{}", llama_dir.join("ggml/include").display()))
        .allowlist_function("llama_.*")
        .allowlist_type("llama_.*")
        // GGUF inspection: the same C API the gguf-split/tokenize tools use.
        // Needed to validate a synced model without loading its weights.
        .allowlist_function("gguf_.*")
        .allowlist_type("gguf_.*")
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()));

    if target.contains("android") {
        let ndk = ndk.expect("ndk");
        let sysroot = ndk
            .join("toolchains/llvm/prebuilt")
            .join(host_tag())
            .join("sysroot");
        let triple = clang_triple(target);
        builder = builder
            .clang_arg(format!("--target={triple}24"))
            .clang_arg(format!("-isystem{}", sysroot.join("usr/include").display()))
            .clang_arg(format!(
                "-isystem{}",
                sysroot
                    .join("usr/include")
                    .join(arch_include_dir(target))
                    .display()
            ));
    } else if target.contains("windows-msvc") {
        builder = builder.clang_arg("--target=x86_64-pc-windows-msvc");
        if let Some(include) = msvc_include_dir() {
            builder = builder.clang_arg(format!("-isystem{}", include.display()));
        }
        if let Some(include) = windows_sdk_ucrt_dir() {
            builder = builder.clang_arg(format!("-isystem{}", include.display()));
        }
    }

    builder.generate().expect("generate llama.cpp bindings")
}

fn clang_triple(target: &str) -> &'static str {
    match target {
        "aarch64-linux-android" => "aarch64-linux-android",
        "armv7-linux-androideabi" => "armv7a-linux-androideabi",
        "x86_64-linux-android" => "x86_64-linux-android",
        "i686-linux-android" => "i686-linux-android",
        _ => "aarch64-linux-android",
    }
}

fn arch_include_dir(target: &str) -> &'static str {
    match target {
        "aarch64-linux-android" => "aarch64-linux-android",
        "armv7-linux-androideabi" => "arm-linux-androideabi",
        "x86_64-linux-android" => "x86_64-linux-android",
        "i686-linux-android" => "i686-linux-android",
        _ => "aarch64-linux-android",
    }
}

fn android_abi(target: &str) -> &'static str {
    match target {
        "aarch64-linux-android" => "arm64-v8a",
        "armv7-linux-androideabi" => "armeabi-v7a",
        "x86_64-linux-android" => "x86_64",
        "i686-linux-android" => "x86",
        _ => "arm64-v8a",
    }
}

fn host_tag() -> &'static str {
    if cfg!(windows) {
        "windows-x86_64"
    } else if cfg!(target_os = "macos") {
        "darwin-x86_64"
    } else {
        "linux-x86_64"
    }
}

// ============================================================================
// Toolchain discovery
// ============================================================================

fn flag(name: &str) -> bool {
    env::var(name).is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "on" | "yes"))
}

/// Absolute path without the Windows verbatim prefix: MSVC's `cl.exe` cannot
/// open `\\?\D:\...` paths that CMake would otherwise bake into vcxproj files.
fn normalize_path(path: PathBuf) -> PathBuf {
    let canonical = path.canonicalize().unwrap_or(path);
    if cfg!(windows)
        && let Some(stripped) = canonical.to_string_lossy().strip_prefix(r"\\?\")
    {
        return PathBuf::from(stripped);
    }
    canonical
}

/// Prepend cmake/ninja (Android SDK or Visual Studio) to `PATH` when missing.
fn ensure_build_tools(android: bool) {
    let mut dirs = Vec::new();
    if which("cmake").is_none()
        && let Some(cmake) = find_cmake(android)
        && let Some(bin) = cmake.parent()
    {
        dirs.push(bin.to_path_buf());
    }
    if which("ninja").is_none()
        && let Some(ninja) = find_ninja()
        && let Some(bin) = ninja.parent()
    {
        dirs.push(bin.to_path_buf());
    }
    for dir in dirs.into_iter().rev() {
        prepend_path(&dir);
    }
    // Help clang-sys locate libclang when it is not in a default spot.
    if env::var_os("LIBCLANG_PATH").is_none()
        && let Some(dir) = find_libclang_dir()
    {
        // SAFETY: build scripts run on a single thread.
        unsafe { env::set_var("LIBCLANG_PATH", dir) };
    }
}

fn which(tool: &str) -> Option<PathBuf> {
    let name = if cfg!(windows) {
        format!("{tool}.exe")
    } else {
        tool.to_owned()
    };
    env::var_os("PATH").and_then(|paths| {
        env::split_paths(&paths).find_map(|dir| {
            let candidate = dir.join(&name);
            candidate.is_file().then_some(candidate)
        })
    })
}

fn prepend_path(dir: &Path) {
    let mut paths = vec![dir.to_path_buf()];
    paths.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
    if let Ok(joined) = env::join_paths(paths) {
        // SAFETY: build scripts run on a single thread.
        unsafe { env::set_var("PATH", joined) };
    }
}

fn find_cmake(android: bool) -> Option<PathBuf> {
    if android
        && let Some(sdk) = android_sdk()
        && let Some(dir) = newest_subdir(&sdk.join("cmake"))
    {
        let cmake = dir.join("bin/cmake.exe");
        if cmake.is_file() {
            return Some(cmake);
        }
    }
    for dir in path_dirs() {
        let cmake = dir.join("cmake.exe");
        if cmake.is_file() {
            return Some(cmake);
        }
    }
    // Visual Studio bundle.
    let vs_root = PathBuf::from(env::var("ProgramFiles").ok()?).join("Microsoft Visual Studio");
    let year = newest_subdir(&vs_root)?;
    for edition in subdirs(&year) {
        let cmake =
            edition.join("Common7/IDE/CommonExtensions/Microsoft/CMake/CMake/bin/cmake.exe");
        if cmake.is_file() {
            return Some(cmake);
        }
    }
    None
}

fn find_ninja() -> Option<PathBuf> {
    if let Some(sdk) = android_sdk()
        && let Some(dir) = newest_subdir(&sdk.join("cmake"))
    {
        let ninja = dir.join("bin/ninja.exe");
        if ninja.is_file() {
            return Some(ninja);
        }
    }
    if let Some(dir) = path_dirs()
        .into_iter()
        .find(|d| d.join("ninja.exe").is_file())
    {
        return Some(dir.join("ninja.exe"));
    }
    let vs_root = PathBuf::from(env::var("ProgramFiles").ok()?).join("Microsoft Visual Studio");
    for year in subdirs(&vs_root) {
        for edition in subdirs(&year) {
            let ninja =
                edition.join("Common7/IDE/CommonExtensions/Microsoft/CMake/Ninja/ninja.exe");
            if ninja.is_file() {
                return Some(ninja);
            }
        }
    }
    None
}

fn find_libclang_dir() -> Option<PathBuf> {
    // Already on PATH?
    if let Some(dir) = path_dirs()
        .into_iter()
        .find(|d| d.join("libclang.dll").is_file())
    {
        return Some(dir);
    }
    let llvm = PathBuf::from(env::var("ProgramFiles").ok()?).join("LLVM/bin");
    llvm.join("libclang.dll").is_file().then_some(llvm)
}

fn find_ndk() -> Option<PathBuf> {
    for var in ["ANDROID_NDK_HOME", "ANDROID_NDK_ROOT"] {
        if let Some(dir) = env::var_os(var) {
            let dir = PathBuf::from(dir);
            if dir.join("build/cmake/android.toolchain.cmake").is_file() {
                return Some(dir);
            }
        }
    }
    let sdk = android_sdk()?;
    let ndk = newest_subdir(&sdk.join("ndk"))?;
    ndk.join("build/cmake/android.toolchain.cmake")
        .is_file()
        .then_some(ndk)
}

fn android_sdk() -> Option<PathBuf> {
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(dir) = env::var_os(var) {
            return Some(PathBuf::from(dir));
        }
    }
    None
}

fn path_dirs() -> Vec<PathBuf> {
    env::var_os("PATH")
        .map(|paths| env::split_paths(&paths).collect())
        .unwrap_or_default()
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect()
}

fn newest_subdir(dir: &Path) -> Option<PathBuf> {
    subdirs(dir).into_iter().max()
}

fn msvc_include_dir() -> Option<PathBuf> {
    let program_files = env::var("ProgramFiles").ok()?;
    let vs_root = PathBuf::from(program_files).join("Microsoft Visual Studio");
    for year in subdirs(&vs_root) {
        for edition in subdirs(&year) {
            let msvc = edition.join("VC/Tools/MSVC");
            if let Some(version) = newest_subdir(&msvc) {
                let include = version.join("include");
                if include.is_dir() {
                    return Some(include);
                }
            }
        }
    }
    None
}

fn windows_sdk_ucrt_dir() -> Option<PathBuf> {
    let program_files = env::var("ProgramFiles(x86)")
        .or_else(|_| env::var("ProgramFiles"))
        .ok()?;
    let kits = PathBuf::from(program_files).join("Windows Kits/10/Include");
    let version = newest_subdir(&kits)?;
    let ucrt = version.join("ucrt");
    ucrt.is_dir().then_some(ucrt)
}
