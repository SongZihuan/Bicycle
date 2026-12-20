//! Build the llama.cpp server core and generate bindings for the C shim.
//!
//! The server has no public C API, so `shim/shim.cpp` wraps the small surface
//! Bicycle needs (server context, routes, response streaming) in a C ABI.
//! `bindgen` then only sees that shim, never the C++ internals.
//!
//! Like `llama-sys`, the vendored checkout lives at `third_party/llama.cpp`
//! (override with `BICYCLE_LLAMA_CPP_DIR`). Extra environment knobs:
//! - `BICYCLE_LLAMA_VULKAN=1`: enable the Vulkan backend.
//! - `BICYCLE_LLAMA_OPENMP=1`: enable OpenMP in ggml.
//! - `BICYCLE_LLAMA_PROFILE`: CMake build type (default `Release`).

use std::{
    env,
    path::{Path, PathBuf},
};

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let llama_dir = env::var_os("BICYCLE_LLAMA_CPP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest_dir.join("../../third_party/llama.cpp"));
    let llama_dir = normalize_path(llama_dir);
    let header = llama_dir.join("include/llama.h");
    if !header.is_file() {
        panic!(
            "llama.cpp sources not found at {}.\n\
             Clone https://github.com/ggml-org/llama.cpp at tag v1.2.0 into third_party/llama.cpp \
             or set BICYCLE_LLAMA_CPP_DIR.",
            llama_dir.display()
        );
    }
    println!("cargo:rerun-if-changed={}", header.display());
    println!("cargo:rerun-if-changed=shim/shim.cpp");
    println!("cargo:rerun-if-changed=shim/shim.h");
    println!("cargo:rerun-if-env-changed=BICYCLE_LLAMA_CPP_DIR");
    println!("cargo:rerun-if-env-changed=BICYCLE_LLAMA_VULKAN");
    println!("cargo:rerun-if-env-changed=BICYCLE_LLAMA_OPENMP");

    let target = env::var("TARGET").expect("target");
    let is_android = target.contains("android");
    ensure_build_tools(is_android);

    let ndk = is_android.then(find_ndk).flatten();
    if is_android && ndk.is_none() {
        panic!("Android NDK not found (set ANDROID_NDK_HOME or ANDROID_HOME)");
    }

    let build_dir = build_llama_cpp(&llama_dir, &target, ndk.as_deref());
    compile_shim(&llama_dir, &target, ndk.as_deref());
    emit_links(&build_dir, &target, ndk.as_deref());

    let bindings = generate_bindings(&manifest_dir, &target, ndk.as_deref());
    let out = PathBuf::from(env::var("OUT_DIR").expect("out dir"));
    bindings
        .write_to_file(out.join("bindings.rs"))
        .expect("write bindings");
}

// ============================================================================
// llama.cpp build
// ============================================================================

fn build_llama_cpp(llama_dir: &Path, target: &str, ndk: Option<&Path>) -> PathBuf {
    let mut cfg = cmake::Config::new(llama_dir);
    let profile = env::var("BICYCLE_LLAMA_PROFILE").unwrap_or_else(|_| "Release".into());
    cfg.profile(&profile)
        .define("BUILD_SHARED_LIBS", "OFF")
        .define("LLAMA_BUILD_TESTS", "OFF")
        .define("LLAMA_BUILD_EXAMPLES", "OFF")
        .define("LLAMA_BUILD_SERVER", "ON")
        .define("LLAMA_BUILD_TOOLS", "ON")
        .define("LLAMA_BUILD_COMMON", "ON")
        .define("LLAMA_BUILD_APP", "OFF")
        .define("LLAMA_BUILD_UI", "OFF")
        .define("LLAMA_USE_PREBUILT_UI", "OFF")
        .define("LLAMA_OPENSSL", "OFF")
        .define("GGML_BUILD_TESTS", "OFF")
        .define("GGML_BUILD_EXAMPLES", "OFF")
        .define("GGML_CCACHE", "OFF")
        .define(
            "GGML_OPENMP",
            flag("BICYCLE_LLAMA_OPENMP")
                .then_some("ON")
                .unwrap_or("OFF"),
        )
        .define(
            "GGML_VULKAN",
            flag("BICYCLE_LLAMA_VULKAN")
                .then_some("ON")
                .unwrap_or("OFF"),
        )
        // Builds the server core and the HTTP app entry point. The UI target
        // is linked in but stays empty (LLAMA_BUILD_UI and the prebuilt UI
        // download are off).
        .build_target("llama-server-impl");

    if target.contains("android") {
        let ndk = ndk.expect("ndk");
        let host = ndk.join("toolchains/llvm/prebuilt").join(host_tag());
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
        cfg.generator("Ninja")
            .define(
                "CMAKE_TOOLCHAIN_FILE",
                ndk.join("build/cmake/android.toolchain.cmake"),
            )
            .define("ANDROID_ABI", android_abi(target))
            .define("ANDROID_PLATFORM", "android-24")
            .define("ANDROID_STL", "c++_static")
            .define("CMAKE_C_FLAGS", "")
            .define("CMAKE_CXX_FLAGS", "")
            .define("CMAKE_ASM_FLAGS", "")
            .define("GGML_NATIVE", "OFF");
    }

    cfg.build()
}

// ============================================================================
// C shim
// ============================================================================

fn compile_shim(llama_dir: &Path, target: &str, ndk: Option<&Path>) {
    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++17")
        .file("shim/shim.cpp")
        .include(llama_dir.join("tools/server"))
        .include(llama_dir.join("common"))
        .include(llama_dir.join("include"))
        .include(llama_dir.join("ggml/include"))
        .include(llama_dir.join("tools/mtmd"))
        .include(llama_dir.join("vendor"))
        .define("NDEBUG", None)
        .warnings(false);

    if target.contains("windows-msvc") {
        build
            // llama.cpp sources contain UTF-8 literals; without /utf-8 MSVC
            // reads them in the local codepage and fails on the string.
            .flag_if_supported("/utf-8")
            .flag_if_supported("/EHsc")
            .flag_if_supported("/bigobj")
            .define("NOMINMAX", None)
            .define("WIN32_LEAN_AND_MEAN", None);
    }
    // On Android the NDK clang wrapper (CC/CXX set above) already carries the
    // target, sysroot and libc++ search order; adding them again breaks it.
    let _ = ndk;

    build.compile("bicycle_llama_server_shim");
}

// ============================================================================
// Linking
// ============================================================================

fn emit_links(build_dir: &Path, target: &str, ndk: Option<&Path>) {
    // CMake puts every archive in its own directory; collect them all.
    let libs = [
        "llama-server-impl",
        "server-context",
        "llama-ui",
        "llama-common",
        "llama-common-base",
        "mtmd",
        "cpp-httplib",
        "vendor-hash",
        "vendor-wuffs",
        "llama",
        "ggml",
        "ggml-base",
        "ggml-cpu",
    ];
    let mut dirs: Vec<PathBuf> = Vec::new();
    for lib in libs {
        for dir in find_lib_dirs(build_dir, lib) {
            if !dirs.contains(&dir) {
                println!("cargo:rustc-link-search=native={}", dir.display());
                dirs.push(dir);
            }
        }
    }

    for lib in libs {
        println!("cargo:rustc-link-lib=static={lib}");
    }

    if target.contains("windows-msvc") {
        println!("cargo:rustc-link-lib=dylib=msvcprt");
        // ggml's CPU backend reads the registry; httplib needs winsock.
        println!("cargo:rustc-link-lib=dylib=advapi32");
        println!("cargo:rustc-link-lib=dylib=ws2_32");
    } else if target.contains("android") {
        let ndk = ndk.expect("ndk");
        let host = ndk.join("toolchains/llvm/prebuilt").join(host_tag());
        let sysroot_lib = host.join("sysroot/usr/lib").join(arch_include_dir(target));
        println!("cargo:rustc-link-search=native={}", sysroot_lib.display());
        println!(
            "cargo:rustc-link-search=native={}",
            sysroot_lib.join("24").display()
        );
        if let Some(dir) = clang_unwind_dir(&host, target) {
            println!("cargo:rustc-link-search=native={}", dir.display());
        }
        println!("cargo:rustc-link-lib=static=c++_static");
        println!("cargo:rustc-link-lib=static=c++abi");
        println!("cargo:rustc-link-lib=static=unwind");
        println!("cargo:rustc-link-lib=dylib=log");
    } else if target.contains("apple") {
        println!("cargo:rustc-link-lib=dylib=c++");
    } else {
        println!("cargo:rustc-link-lib=dylib=stdc++");
    }
}

/// Directories under `root` holding a static archive named `lib`.
fn find_lib_dirs(root: &Path, lib: &str) -> Vec<PathBuf> {
    let names = [
        format!("{lib}.lib"),
        format!("lib{lib}.a"),
    ];
    let mut dirs = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| names.iter().any(|n| n == name))
            {
                let parent = path.parent().expect("file has a parent").to_path_buf();
                if !dirs.contains(&parent) {
                    dirs.push(parent);
                }
            }
        }
    }
    dirs
}

// ============================================================================
// Bindings
// ============================================================================

fn generate_bindings(manifest_dir: &Path, target: &str, ndk: Option<&Path>) -> bindgen::Bindings {
    let header = manifest_dir.join("shim/shim.h");
    let mut builder = bindgen::Builder::default()
        .header(header.to_string_lossy())
        .clang_arg(format!("-I{}", manifest_dir.join("shim").display()))
        .allowlist_function("bicycle_.*")
        .allowlist_type("bicycle_.*")
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()));

    if target.contains("android") {
        let ndk = ndk.expect("ndk");
        let sysroot = ndk
            .join("toolchains/llvm/prebuilt")
            .join(host_tag())
            .join("sysroot");
        builder = builder
            .clang_arg(format!("--target={}24", clang_triple(target)))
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

    builder.generate().expect("generate llama-server bindings")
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
    if which("cmake").is_none() {
        if let Some(cmake) = find_cmake(android)
            && let Some(bin) = cmake.parent()
        {
            dirs.push(bin.to_path_buf());
        }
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
