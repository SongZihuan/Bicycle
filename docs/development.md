# 研发技术指南：开发环境搭建

> 适用项目：Bicycle（PC 路由端 / Tauri 控制台 / Android Worker）
> 目标：在一台干净的开发机上装好 Node 22 + pnpm、Rust、Tauri CLI 与 Android Studio，
> 并完成三端的最小可运行构建。

## 1. 工具链总览

Bicycle 由三个可以独立开发的子项目组成：

| 子项目 | 代码位置 | 技术栈 | 主要工具 |
|---|---|---|---|
| PC 路由端 | `crates/router` | Rust 2024 · axum · tonic · llama.cpp | Rust ≥ 1.94.1、CMake、C/C++ 编译器、libclang |
| PC 控制台 | `apps/desktop` | Tauri 2 · React 19 · Vite 7 · TypeScript 5.9 | Node 22、pnpm、Tauri CLI |
| Android Worker | `apps/android/` + `crates/worker-android` | Kotlin/Compose · Rust JNI · llama.cpp | Android Studio、JDK 17+、Android SDK 36、NDK 28.2.13676358 |

> `bicycle-router` 依赖 `worker-llama` → `llama-sys`，因此**第一次 Rust 构建**会编译
> llama.cpp：需要 CMake、C++ 工具链和 libclang（bindgen 使用），耗时较长，属于正常现象。

### 1.1 仓库锁定的版本

| 组件 | 版本 / 约束 | 来源 |
|---|---|---|
| Rust | ≥ 1.94.1，edition 2024 | `Cargo.toml` |
| Node.js | 22 LTS（Vite 7 要求 ≥ 22.12） | 本项目约定 |
| pnpm | 建议 10.x（锁文件 `lockfileVersion: 9.0`） | `apps/desktop/pnpm-lock.yaml` |
| Tauri | 2.x | `apps/desktop/src-tauri/tauri.conf.json` |
| Gradle | 9.9.3 | `apps/android/gradle/wrapper/gradle-wrapper.properties` |
| Android Gradle Plugin | 9.5.3 | `apps/android/gradle/libs.versions.toml` |
| Kotlin | 2.2.21 | `apps/android/gradle/libs.versions.toml` |
| compileSdk / targetSdk / minSdk | 36 / 36 / 26 | `apps/android/app/build.gradle.kts` |
| NDK | 28.2.13676358 | `apps/android/app/build.gradle.kts` |

### 1.2 平台说明

- PC 端（router / Tauri）支持 Windows、Linux、macOS。
- Android 构建可在 Windows、Linux、macOS 上进行。
- 下文命令以 macOS / Linux 为主；Windows 的差异在对应小节用 PowerShell 给出。

## 2. 获取代码

```bash
git --version
git clone <repo-url> Bicycle
cd Bicycle
```

Windows 建议开启长路径支持，避免深层依赖目录构建失败：

```powershell
git config --global core.longpaths true
```

## 3. Node 22 + pnpm

### 3.1 安装 Node 22

任一版本管理器均可，推荐 nvm / fnm / Volta，或直接从 nodejs.org 安装 22 LTS。

macOS / Linux（nvm）：

```bash
nvm install 22
nvm use 22
node -v          # 期望 v22.x（建议 ≥ 22.12）
```

macOS / Linux（fnm）：

```bash
fnm install 22
fnm use 22
fnm default 22
```

Windows（nvm-windows / fnm）同样执行 `nvm install 22` 或 `fnm install 22`。

> Vite 7 要求 Node ≥ 20.19 或 ≥ 22.12；本项目统一使用 Node 22 LTS，避免不同机器行为不一致。

### 3.2 安装 pnpm

Node 22 自带 Corepack，推荐用 Corepack 管理 pnpm 版本：

```bash
corepack enable
corepack prepare pnpm@latest --activate
pnpm -v
```

如果 `corepack` 不可用（例如管理员权限受限的环境），改用 npm 全局安装：

```bash
npm install -g pnpm
```

国内网络可按需配置镜像：

```bash
pnpm config set registry https://registry.npmmirror.com
```

### 3.3 安装前端依赖

```bash
cd apps/desktop
pnpm install
```

说明：

- 依赖以 `apps/desktop/pnpm-lock.yaml` 为准；目录里虽然还留着 `package-lock.json`，
  但 Tauri 配置（`tauri.conf.json` 的 `beforeDevCommand`）使用的是 pnpm，**不要混用 npm / pnpm**。
- `pnpm-workspace.yaml` 与 `package.json` 已声明构建脚本许可。若 pnpm 提示有被忽略的构建脚本
  （如 esbuild），执行 `pnpm approve-builds` 后重新 `pnpm install`。
- 常用脚本：

| 命令 | 作用 |
|---|---|
| `pnpm dev` | 只启动 Vite，浏览器访问 `http://localhost:1420` |
| `pnpm build` | 类型检查并打包前端到 `dist/` |
| `pnpm tauri dev` | 启动 Tauri 窗口 + Vite HMR |
| `pnpm tauri build` | 打包桌面安装程序 |
| `pnpm tauri info` | 检查 Tauri 相关依赖与版本 |

## 4. Rust

### 4.1 安装 rustup 与稳定工具链

macOS / Linux：

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
rustup toolchain install stable
rustup default stable
rustup component add rustfmt clippy
rustc --version
cargo --version
```

Windows 使用 [rustup-init.exe](https://rustup.rs/)，并选择 **MSVC** 工具链（需要先装好 Visual Studio C++ 生成工具）：

```powershell
winget install Rustlang.Rustup
rustup default stable-msvc
```

工作区使用 `edition = "2024"`，最低支持 Rust 1.94.1。若 `cargo` 报 manifest 解析错误，
先 `rustup update stable`。

### 4.2 平台 C/C++ 构建依赖

`llama-sys` 用 CMake 编译 llama.cpp，用 bindgen 生成绑定，因此需要：

- CMake（推荐同时安装 Ninja）
- C/C++ 编译器
- libclang（bindgen 运行时依赖）

macOS：

```bash
xcode-select --install
brew install cmake ninja
```

Windows：

- 安装 Visual Studio 2022，勾选「使用 C++ 的桌面开发」（含 MSVC、CMake、Ninja）。
- 安装 LLVM（提供 libclang）。若 bindgen 找不到，设置
  `LIBCLANG_PATH=C:\Program Files\LLVM\bin`。

Debian / Ubuntu：

```bash
sudo apt update
sudo apt install -y build-essential cmake ninja-build clang libclang-dev \
  pkg-config libssl-dev
```

### 4.3 安装 Android 交叉编译目标

```bash
rustup target add aarch64-linux-android x86_64-linux-android armv7-linux-androideabi
rustup target list --installed
```

Gradle 构建时会把 NDK 的 clang / llvm-ar 通过 `CC_*`、`AR_*`、`CARGO_TARGET_*_LINKER`
传给 cargo，**不需要**安装 `cargo-ndk`（见 `apps/android/app/build.gradle.kts`）。

### 4.4 llama.cpp 源码

`third_party/llama.cpp` 未提交到仓库。`llama-sys/build.rs` 在首次编译发现
`third_party/llama.cpp/include/llama.h` 缺失时，会自动 shallow clone 固定版本
（tag `v1.2.0`）。因此第一次构建需要网络。

也可以手动获取：

```bash
git clone --depth 1 --branch v1.2.0 https://github.com/ggml-org/llama.cpp third_party/llama.cpp
```

- 用 `BICYCLE_LLAMA_CPP_DIR` 可指定已有源码目录；显式指定但目录缺失时**不会**自动克隆。
- `BICYCLE_LLAMA_VULKAN=1`、`BICYCLE_LLAMA_OPENMP=1`、`BICYCLE_LLAMA_PROFILE` 等开关见
  [docs/llama-cpp.md](llama-cpp.md)。

## 5. Tauri CLI

### 5.1 推荐：使用项目内的 CLI

`@tauri-apps/cli` 已经是 `apps/desktop` 的 devDependency，直接在 `apps/desktop` 下用：

```bash
pnpm tauri --version
pnpm tauri info
pnpm tauri dev
```

不需要全局安装 Tauri CLI。

### 5.2 可选：全局安装

需要在别的目录使用 `cargo tauri` 时：

```bash
cargo install tauri-cli --version "^2" --locked
cargo tauri --version
```

在 `apps/desktop` 下可运行 `cargo tauri dev`；项目内的 `tauri.conf.json` 仍会通过 pnpm 启动前端，
所以 pnpm 依然要装好。

### 5.3 Tauri 的平台系统依赖

除 Rust 外，Tauri 还需要系统 WebView 与相关库：

| 平台 | 依赖 |
|---|---|
| macOS | Xcode Command Line Tools（`xcode-select --install`） |
| Windows | WebView2 Runtime（Windows 10 1803+ / 11 通常自带；否则装 Evergreen Runtime）、MSVC 生成工具 |
| Linux | WebKitGTK 4.1、GTK3、AppIndicator、librsvg、OpenSSL 等 |

Debian / Ubuntu：

```bash
sudo apt install -y libwebkit2gtk-4.1-dev build-essential curl wget file \
  libxdo-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev
```

Arch / Fedora 等发行版的包名见 [Tauri 官方前置条件](https://v2.tauri.app/start/prerequisites/)。

## 6. Android Studio 与 Android SDK

### 6.1 安装 Android Studio

安装最新稳定版 Android Studio，然后在 **SDK Manager** 中安装：

| 类别 | 需要安装 |
|---|---|
| SDK Platforms | Android SDK Platform 36 |
| SDK Tools | Android SDK Build-Tools、Android SDK Platform-Tools（adb） |
| SDK Tools | NDK (Side by side) **28.2.13676358** |
| SDK Tools | CMake（构建原生代码时提示缺失则安装） |
| 可选 | Android Emulator + 系统镜像 |

> NDK 版本必须与 `apps/android/app/build.gradle.kts` 中的 `ndkVersionUsed = "28.2.13676358"` 一致，
> 否则 Gradle 会直接报找不到 NDK。

### 6.2 JDK

- Android 代码的编译目标是 **Java 17**（`compileOptions` / `jvmTarget`），README 要求 JDK 17+。
- 推荐直接使用 Android Studio 自带的 JBR：
  **Settings → Build, Execution, Deployment → Build Tools → Gradle → Gradle JDK**。
- 注意：`apps/android/gradle/gradle-daemon-jvm.properties` 指定 Gradle 守护进程使用 **JDK 25**
  （`toolchainVersion=25`），Gradle 会按需自动下载。离线环境请预装 JDK 25，
  或把该文件改成已安装的版本。

验证：

```bash
java -version
```

### 6.3 SDK 环境变量

macOS：

```bash
export ANDROID_HOME="$HOME/Library/Android/sdk"
export PATH="$ANDROID_HOME/platform-tools:$PATH"
```

Linux 通常为 `$HOME/Android/Sdk`；Windows PowerShell：

```powershell
$env:ANDROID_HOME = "$env:LOCALAPPDATA\Android\Sdk"
$env:Path = "$env:ANDROID_HOME\platform-tools;$env:Path"
```

Android Studio 会在 `apps/android/local.properties`（已 gitignore）中写入 `sdk.dir`；
Gradle 优先读取 `ANDROID_HOME` / `ANDROID_SDK_ROOT`，两者保持一致即可。

验证：

```bash
adb version
ls "$ANDROID_HOME/ndk"     # 应看到 28.2.13676358
```

### 6.4 构建 Android App

```bash
cd apps/android

# 1) 只编译 Kotlin/Compose（不构建 Rust .so，UI 迭代最快）
./gradlew :app:assembleDebug -PskipRust=true

# 2) 完整 APK（默认 arm64-v8a + Rust）
./gradlew :app:assembleDebug

# 3) 指定 ABI（可逗号分隔；模拟器按镜像架构选择）
./gradlew :app:assembleDebug -PrustAbis=x86_64
./gradlew :app:assembleDebug -PrustAbis=arm64-v8a,armeabi-v7a
```

Windows 用 `gradlew.bat` 代替 `./gradlew`。

可选参数：

- `-Pvulkan=true`：启用 Vulkan 后端（还需宿主机的 Vulkan 工具链，见 `app/build.gradle.kts`
  中 `hostCc` / `hostCxx` / `glslc` / `vulkanInclude` 属性）。
- `-PskipRust=true`：只编 Kotlin，适合没有 Rust/NDK 目标的环境。

APK 文件名自描述（含版本、git commit、ABI、构建类型），位于
`apps/android/app/build/outputs/apk/debug/`（下面的安装命令在 `apps/android/` 目录内执行）。安装：

```bash
adb install -r app/build/outputs/apk/debug/Bicycle-Worker-*-debug.apk
```

发布签名通过 `apps/android/keystore.properties`（已 gitignore）配置；没有签名材料时 release 会回退到 debug 签名。

## 7. 首次启动与自检

### 7.1 PC 路由端

```bash
cargo run -p bicycle-router
```

- 首次运行会在 `~/.bicycle`（Windows：`%USERPROFILE%\.bicycle`）生成默认配置。
- HTTP API：`http://127.0.0.1:8443`；手机 gRPC：`8444`；UDP 发现兜底：`37020`。
- 健康检查：`curl http://127.0.0.1:8443/healthz`。
- 可用 `BICYCLE_HOME` 覆盖数据目录。

### 7.2 PC 控制台

```bash
cd apps/desktop
pnpm install
pnpm tauri dev
```

只调试前端：

```bash
pnpm dev
```

浏览器打开 `http://localhost:1420`，并在 localStorage 中设置：

- `bicycle.endpoint`：router 地址，默认 `http://127.0.0.1:8443`
- `bicycle.token`：`~/.bicycle/pairing.json` 中的 `token`（访问 `/control/*` 时需要）

### 7.3 Android App

1. 先用 `-PskipRust=true` 编译，确认 Android Studio / SDK / JDK 没问题；
2. 再执行完整构建，确认 Rust Android targets 与 NDK 可用；
3. `adb install -r ...` 安装到真机或模拟器；
4. 手机与 PC 在同一局域网，在 PC 控制台「设备」页扫码配对。

### 7.4 环境检查清单

| 检查项 | 命令 | 期望 |
|---|---|---|
| Node | `node -v` | `v22.x`（≥ 22.12） |
| pnpm | `pnpm -v` | 10.x |
| Rust | `rustc -V` | ≥ 1.94.1 |
| Rust Android targets | `rustup target list --installed` | 包含 `aarch64-linux-android`、`x86_64-linux-android`、`armv7-linux-androideabi` |
| C/C++ 构建 | `cmake --version` | 正常输出版本 |
| libclang | `clang --version`（或设置 `LIBCLANG_PATH`） | 正常输出版本 |
| JDK | `java -version` | 17+ |
| Android SDK | `adb version` | 正常输出 |
| NDK | `ls "$ANDROID_HOME/ndk"` | 含 `28.2.13676358` |
| Tauri CLI | `cd apps/desktop && pnpm tauri --version` | 2.x |

## 8. 环境变量速查

| 变量 | 用途 | 示例 |
|---|---|---|
| `ANDROID_HOME` / `ANDROID_SDK_ROOT` | Android SDK 根目录 | `$HOME/Library/Android/sdk` |
| `ANDROID_NDK_HOME` | 可选；Gradle 构建 Rust 时会自动设置 | `$ANDROID_HOME/ndk/28.2.13676358` |
| `JAVA_HOME` | Gradle / Android Studio 使用的 JDK | Android Studio JBR |
| `LIBCLANG_PATH` | bindgen 找不到 libclang 时指定 | `C:\Program Files\LLVM\bin` |
| `BICYCLE_HOME` | 覆盖运行数据目录 | `/data/bicycle` |
| `BICYCLE_LLAMA_CPP_DIR` | 指定 llama.cpp 源码目录 | `third_party/llama.cpp` |
| `BICYCLE_TEST_MODEL` | llama.cpp 端到端测试用 GGUF | `target/test-models/*.gguf` |

## 9. IDE 建议

- **VS Code**：`rust-analyzer`、Tauri、Even Better TOML；前端直接用项目自带的 TypeScript 配置。
- **Android Studio**：以 Gradle 项目方式打开 `apps/android/`，用于 Kotlin/Compose 开发、模拟器与
  SDK/NDK 管理。
- 提交前建议执行：

```bash
cargo fmt --all
cargo clippy --workspace --all-targets
```

## 10. 常见问题

1. **`pnpm: command not found`**
   先 `corepack enable`，或 `npm install -g pnpm`；安装后重开终端。

2. **Vite 报 Node 版本过低**
   Vite 7 需要 Node ≥ 20.19 / ≥ 22.12。升级到 Node 22 LTS 最新版。

3. **`failed to parse manifest` / 提示 edition 2024 不支持**
   Rust 过旧：`rustup update stable`，确认 `rustc -V` ≥ 1.94.1。

4. **`Unable to find libclang` / `couldn't find libclang`**
   安装 LLVM / libclang；Windows 设置 `LIBCLANG_PATH`，Linux 安装 `libclang-dev`。
   macOS 确认 `xcode-select --install` 已执行。

5. **`CMake not found` / `ninja: command not found`**
   安装 CMake 与 Ninja，并确保在 `PATH` 中；Windows 用 VS 2022 的「C++ 桌面开发」组件。

6. **llama.cpp 克隆失败**
   检查网络与代理；手动执行第 4.4 节的 clone，或用 `BICYCLE_LLAMA_CPP_DIR` 指向已有源码。

7. **找不到 NDK `28.2.13676358`**
   在 SDK Manager 安装完全一致的版本；确认 `ANDROID_HOME` 与 Android Studio 使用同一个 SDK。

8. **Gradle 报 JDK 不兼容 / 守护进程 JVM 下载失败**
   在 Android Studio 中设置 Gradle JDK；离线时预装 JDK 25 或修改
   `apps/android/gradle/gradle-daemon-jvm.properties`。

9. **`adb: device unauthorized`**
   在手机上确认 USB 调试授权弹窗；必要时 `adb kill-server && adb start-server` 后重试。

10. **`pnpm install` 提示 ignored build scripts**
    执行 `pnpm approve-builds`，允许 esbuild 等必要脚本后重新安装。

11. **Tauri 窗口打不开 / 端口被占用**
    确认 router 是否已在运行、`8443/8444/1420` 是否被其他进程占用；必要时修改
    `~/.bicycle/config.toml` 中的端口。
