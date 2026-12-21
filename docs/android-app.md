# Android App 设计（页面与交互）

> 日期：2026-12-18
> 范围：`android/` Gradle 工程里的 UI 层（Kotlin + Compose）

## 1. 结构决策：单 Activity + Compose

| 方案 | 结论 |
|---|---|
| 多个 Activity（每个页面一个） | **不采用**。页面间共享 worker 状态要反复传 Intent、重建监听，返回栈和状态恢复也要自己维护 |
| 单 Activity + Fragment + XML | 可行，但布局和状态绑定样板代码多 |
| **单 Activity + Compose + Material 3 + Navigation Compose** | **采用**。页面是可组合函数，状态用 `StateFlow` 驱动，底部菜单直接用 Material 3 组件 |

唯一保留的第二个 Activity 是 `QrScannerActivity`：它需要全屏 Camera2 预览
+ SurfaceTexture，和页面导航无关，放在独立 Activity 里最简单，也方便
从任意页面复用。

## 2. 页面结构

界面截图见 [README](../README.md#android-app真机截图)。

底部菜单（Material 3 `NavigationBar`）四个入口：

```
概览 (Home)      连接状态、当前模型、同步进度、启动/停止/重连
模型 (Models)    本地模型列表、存储配额、同步进度（只读，PC 端管理仓库）
日志 (Logs)      应用侧事件环形缓冲（Rust 日志仍走 logcat）
设置 (Settings)  纯菜单入口：设备名称、外观、配对与连接、模型优化、保活与权限、存储、关于、清除配对
```

设置页只做菜单，每一项都是独立的二级页面（详情路由），各自维护自己的状态：

```
设置 ──「设备名称」────▶ device-name   修改在 PC 上显示的名称
设置 ──「外观」────────▶ appearance    跟随系统 / 浅色 / 深色
设置 ──「配对与连接」──▶ connect       地址、token、证书指纹、扫码配对
设置 ──「模型优化」────▶ tuning        线程、KV 缓存、加载方式、上下文上限
设置 ──「保活与权限」──▶ permissions   自动启动、通知、电池优化、存储访问
设置 ──「存储」────────▶ storage       模型目录、已用/可用空间、配额
设置 ──「关于」────────▶ about         版本、构建、设备与协议信息
设置 ──「清除配对」────▶ 确认对话框（不跳转）
```

配对与连接也可以从概览进入：

```
概览 ──「配对与连接」──▶ 配对与连接 ──保存/扫码──▶ 启动服务 ──▶ 返回概览
```

顶部栏由外层 `Scaffold` 统一提供：一级页面显示标题，详情页显示返回箭头。

## 3. 状态与数据流

```
WorkerService（前台服务）
  ├─ 每秒轮询 NativeWorker.status(handle) ──▶ WorkerState（StateFlow）
  ├─ LlmBridge.activeModel()             ──▶ WorkerState
  └─ 状态迁移                            ──▶ AppLog（环形日志）

Compose 页面 ── collectAsStateWithLifecycle() ── 自动重组
```

| 对象 | 职责 |
|---|---|
| `state/WorkerState` | 进程级状态快照：服务/会话/在线/:llm/模型/同步/配对/电量/温度 |
| `state/AppLog` | 最近 200 条 Kotlin 侧事件（服务生命周期、连接与同步迁移、配对） |
| `state/ModelCatalog` | 只读解析 `models/state.json`（Rust `worker-core::store` 写出的同一份文件） |

`WorkerState` 是普通单例而不是 ViewModel：服务（非 UI 进程组件）也要写入
它，而 StateFlow 天生跨组件共享。页面在 `ON_RESUME` 时刷新配对、电量等
静态字段，运行中的会话字段由服务 ticker 持续推送。

`ConnectScreen` 的 mDNS 搜索放在 `ConnectViewModel` 里，随路由销毁自动停止。

## 4. 依赖

版本集中在 `android/gradle/libs.versions.toml`：

| 依赖 | 用途 |
|---|---|
| `androidx.compose:compose-bom` | 统一 Compose 版本 |
| `androidx.compose.material3` | 底部导航、卡片、输入框、对话框 |
| `androidx.navigation:navigation-compose` | 路由与返回栈 |
| `androidx.activity:activity-compose` | `ComponentActivity`、`enableEdgeToEdge`、ActivityResult |
| `androidx.lifecycle:lifecycle-runtime-compose` | `collectAsStateWithLifecycle`、`LifecycleEventEffect` |
| `androidx.lifecycle:lifecycle-viewmodel-compose` | `viewModel()` |
| `androidx.compose.material:material-icons-core` | 底部菜单图标（不引入巨大的 extended 包） |
| `com.google.zxing:core` | 二维码解码（相机预览仍是平台 Camera2） |

## 5. 目录

```
android/app/src/main/java/dev/bicycle/app/
├── MainActivity.kt          # 唯一的 UI Activity：setContent { BicycleApp() }
├── NativeWorker.kt          # JNI 入口（包名是 Rust 符号名的一部分，不能移动）
├── NativeEngine.kt          # JNI 入口（:llm 进程的 llama.cpp）
├── core/                    # 平台信息与全局常量
│   ├── AppConfig.kt         # 模型目录、配额
│   └── DeviceInfo.kt        # 机型 / 电量 / 内存 / 磁盘
├── pairing/                 # 配对数据与表单逻辑
│   ├── PairingStore.kt      # SharedPreferences：地址 / token / 指纹
│   └── PairingController.kt # 校验与保存（协议 crate 优先）
├── discovery/               # 局域网发现
│   ├── RouterDiscovery.kt   # mDNS + UDP 广播兜底
│   └── RouterMatcher.kt     # 发现结果与已保存身份匹配
├── worker/                  # 前台服务与推理桥
│   ├── WorkerService.kt     # 前台服务；把状态发布到 WorkerState
│   ├── LlmService.kt        # :llm 进程的 AIDL 服务
│   ├── LlmBridge.kt        # 推理进程的 Binder 客户端
│   └── BootReceiver.kt      # 开机 / 升级后恢复
├── state/                   # UI 观察的进程级状态
│   ├── WorkerState.kt       # StateFlow 快照
│   ├── AppLog.kt            # 环形日志
│   └── ModelCatalog.kt      # 只读解析 models/state.json
└── ui/
    ├── BicycleApp.kt        # Scaffold + NavigationBar + NavHost
    ├── UiMessages.kt        # 一次性消息 → 全局 Snackbar
    ├── theme/Theme.kt       # Material 3 品牌配色（亮/暗）
    ├── components/Common.kt # SectionCard / InfoRow / StatusChip / 格式化
    ├── scan/QrScannerActivity.kt # 唯一的第二个 Activity（相机扫码）
    └── screens/
        ├── HomeScreen.kt
        ├── ConnectScreen.kt
        ├── ModelsScreen.kt
        ├── LogsScreen.kt
        ├── SettingsScreen.kt
        └── TuningScreen.kt
```

包结构规则：根包只放 UI 入口和 JNI 类；其余按功能分包，页面之间不互相
依赖具体实现，只共享 `state/` 里的可观察状态。

AIDL 契约（`ILlmService` / `ILlmCallback`）位于
`android/app/src/main/aidl/dev/bicycle/app/worker/`，与 `worker/` 包一一对应。

## 6. 构建

```powershell
# 只编译 Kotlin/Compose（不构建 Rust .so，UI 迭代最快）
gradlew.bat -p android :app:assembleDebug -PskipRust=true

# 完整 APK（默认 arm64-v8a）
gradlew.bat -p android :app:assembleDebug
```

需要 JDK 17+（Android Studio 自带 JBR 即可）和 Android SDK 36。

## 7. 后续可做

- 模型页支持删除 / 设为当前（需要给 Rust store 增加 JNI 方法，不能在 Kotlin 里直接删文件）
- Rust `tracing` 日志经 JNI 回调进日志页（目前只显示 logcat 之外的 Kotlin 事件）
- 首次启动引导页（权限、电池白名单、扫码三步）
- 通知栏快捷操作与 `Overview` 的 tok/s 指标（需要 worker 状态里补字段）
