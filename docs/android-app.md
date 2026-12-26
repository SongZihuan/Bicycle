# Android App 设计（页面与交互）

> 日期：2026-12-21
> 范围：`apps/android/` Gradle 工程里的 UI 层（Kotlin + Compose）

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

首次启动先进入全屏引导页 `OnboardingScreen`（由 `ui/AppRoot.kt` 的根门禁控制）：

```
首次启动引导页
  ├─ 必需：共享存储授权（API 30+ 所有文件访问 / API 26-29 读写权限）
  ├─ 推荐：常驻通知权限、电池优化白名单
  └─ 完成 → 后台迁移旧私有目录模型与 state.json → 进入主界面并自动启动服务
```

共享存储授权是硬性条件：未授权时不能进入主界面、不能启动 `WorkerService`、也不能发起模型同步；
授权后如果又被撤销，返回 App 时会停止服务并回到引导页重新授权。
旧版本遗留在应用私有目录的模型在进入主界面之前由 `ModelStorageMigration` 合并迁移到公共目录
（包含 `state.json` 记录的合并与磁盘 GGUF 校验，跨卷时原子复制），不再静默降级到私有目录。

权限处理统一在 `permissions/`：

- `PermissionRequestHost` 挂载在根节点，负责所有系统权限弹窗/设置页的 ActivityResult；
- 模型下载（`PermissionActions.requestModelSync`）先申请共享存储权限，授权成功后自动开始入队与同步；
- 服务启动/重启/切换模型/继续同步（`startService` / `restartService` / `switchModel` / `resumeSync`）
  统一经过权限检查：共享存储必需，通知权限推荐（拒绝通知不阻塞服务启动）；
- App 启动进入主界面时 `PermissionActions.onAppStarted` 会先补齐缺失权限再自动重连服务。

底部菜单（Material 3 `NavigationBar`）五个入口：

```
概览 (Home)       连接状态、当前模型、同步进度、启动/停止/重连
模型 (Models)     本机模型列表、删除、默认模型、存储配额、同步进度
仓库 (Repository) 路由端 GET /models 仓库 JSON：模型清单、镜像源、一键同步
日志 (Logs)       应用侧事件环形缓冲（Rust 日志同时镜像到 logcat，tag `BicycleRust`）
设置 (Settings)   纯菜单入口：设备名称、外观、配对与连接、模型优化、保活与权限、存储、关于、清除配对
```

设置页只做菜单，每一项都是独立的二级页面（详情路由），各自维护自己的状态：

```
设置 ──「设备名称」────▶ device-name   修改在 PC 上显示的名称
设置 ──「外观」────────▶ appearance    跟随系统 / 浅色 / 深色
设置 ──「配对与连接」──▶ connect       地址、token、证书指纹、扫码配对
设置 ──「模型优化」────▶ tuning        自动调优（显示最近生效参数），或手动调线程、KV 缓存、加载方式、上下文上限、GPU 层数
设置 ──「保活与权限」──▶ permissions   自动启动、通知、电池优化、存储访问
设置 ──「存储」────────▶ storage       模型目录、已用/可用空间、配额
设置 ──「关于」────────▶ about         版本、构建、设备与协议信息
设置 ──「清除配对」────▶ 确认对话框（不跳转）
```

配对与连接也可以从概览进入：

```
概览 ──「配对与连接」──▶ 配对与连接 ──保存/扫码──▶ 启动服务 ──▶ 返回概览
```

仓库页里的同步队列也是独立详情页：

```
仓库 ──「同步任务」──▶ sync-tasks   进度 / 速率 / 暂停 / 继续 / 重试 / 移除记录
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
| `state/ModelCatalog` | 只读解析 `models/state.json`（Rust `worker-core::store` 写出的同一份文件）；`DeleteModelResult` 解析删除结果并映射中文提示 |
| `state/RepoCatalog` | 仓库页数据：解析路由端 `GET /models` JSON（`{"models":[…]}` 或数组）、按端口推导 HTTP 地址、合并 gRPC `RepoModels` 与会话安装状态、离线缓存 |
| `state/SyncTasks` | 模型同步队列与历史（持久化到 SharedPreferences）：排队 / 下载 / 校验 / 暂停 / 完成 / 失败，实时速率与 ETA，服务重启后继续 |

模型页的「删除」通过 JNI 调用 Rust `ModelAdmin`（经 `WorkerService.deleteLocalModel`）：
服务运行时走会话内的校验（正在使用的模型拒绝删除、同步中的模型等待完成），
服务停止时走 `delete_model_from_disk` 直接清理文件与记录；Kotlin 不直接删文件。
删除当前默认模型会清空 `EnginePrefs.defaultModel`，服务运行时自动重启会话让
`Hello` 上报新的默认模型；成功后页面重新读取 `state.json`。

模型页下半部分是进入「仓库」的入口，仓库页负责浏览 PC 模型仓库：页面调用路由端
`GET /models` JSON 接口（携带设备 token），也读取服务在线时 router 回推的
`RepoModels`（含每个模型的 manifest 来源 `sources`），并由 `RepoCatalog` 合并成
一份清单。仓库卡片显示模型大小、量化、参数量、上下文、PC 下载状态与镜像来源，
点开可查看单条清单 JSON 与全部原始 JSON。

同步通过 `SyncTasks` 队列发起：`requestModelSync` 先登记任务，必要时自动拉起
前台服务，在线后由服务 ticker 逐个发送 `wantModel(modelId)`（同一时间只跑一个
同步）。PC 已有文件时立即同步到手机，没有时先在 PC 端下载、完成后再自动同步。
「同步任务」页显示进度条、下载速率、ETA、同步 URL 与状态，可暂停 / 继续 / 重试 / 移除：
暂停经 JNI 取消 Rust 侧的同步任务，`.part` 断点文件保留，继续时从断点续传；
下载完成后仍由 Rust 侧做 SHA-256 校验。

`WorkerState` 是普通单例而不是 ViewModel：服务（非 UI 进程组件）也要写入
它，而 StateFlow 天生跨组件共享。页面在 `ON_RESUME` 时刷新配对、电量等
静态字段，运行中的会话字段由服务 ticker 持续推送。

`ConnectScreen` 的 mDNS 搜索放在 `ConnectViewModel` 里，随路由销毁自动停止。

## 4. 依赖

版本集中在 `apps/android/gradle/libs.versions.toml`：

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
| `org.json:json`（仅测试） | JVM 单元测试里的真实 org.json 实现（mockable android.jar 只有空壳） |

## 5. 目录

```
apps/android/app/src/main/java/dev/bicycle/app/
├── MainActivity.kt          # 唯一的 UI Activity：setContent { BicycleRoot() }
├── NativeWorker.kt          # JNI 入口（包名是 Rust 符号名的一部分，不能移动）
├── NativeEngine.kt          # JNI 入口（:llm 进程的 llama.cpp）
├── ModelStorage.kt          # 公共存储授权、目录检查与旧模型迁移入口
├── ModelStorageMigration.kt # 私有目录 → 公共目录迁移与 state.json 合并/校验
├── core/                    # 平台信息与全局常量
│   ├── AppConfig.kt         # 公共模型目录（唯一模型根目录）、配额
│   ├── OnboardingPrefs.kt   # 首次启动引导完成状态
│   └── DeviceInfo.kt        # 机型 / 电量 / 内存 / 磁盘
├── pairing/                 # 配对数据与表单逻辑
│   ├── PairingStore.kt      # SharedPreferences：地址 / token / 指纹
│   └── PairingController.kt # 校验与保存（协议 crate 优先）
├── permissions/             # 运行时权限申请与延后动作
│   ├── AppPermissions.kt    # 存储 / 通知 / 电池优化权限检查
│   ├── PermissionRequests.kt # 待处理权限请求队列
│   ├── PermissionActions.kt # 下载、启动服务等权限门禁封装
│   └── PermissionRequestHost.kt # 根节点 ActivityResult 宿主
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
│   ├── ModelCatalog.kt      # 只读解析 models/state.json 与删除结果
│   ├── RepoCatalog.kt       # 解析路由端仓库 JSON 与离线缓存
│   └── SyncTasks.kt         # 同步队列：状态 / 速率 / 持久化
└── ui/
    ├── AppRoot.kt           # 引导门禁 → 存储检查/迁移 → 主界面
    ├── BicycleApp.kt        # Scaffold + NavigationBar + NavHost
    ├── UiMessages.kt        # 一次性消息 → 全局 Snackbar
    ├── theme/Theme.kt       # Material 3 品牌配色（亮/暗）与扩展语义色
    ├── components/
    │   ├── Common.kt        # SectionCard / InfoRow / StatusChip / 格式化
    │   ├── BicycleLogo.kt   # Canvas 绘制的 Bicycle 车标与 App 徽标
    │   └── ModelFamilyLogo.kt # 模型家族矢量图标（对应路由端内置 logo）
    ├── scan/QrScannerActivity.kt # 唯一的第二个 Activity（相机扫码）
    └── screens/
        ├── OnboardingScreen.kt # 首次启动引导与权限授权
        ├── HomeScreen.kt
        ├── ConnectScreen.kt
        ├── ModelsScreen.kt
        ├── RepositoryScreen.kt # 仓库 JSON 浏览、详情、同步请求
        ├── SyncTasksScreen.kt  # 同步队列：进度 / 速率 / 暂停 / 继续
        ├── LogsScreen.kt
        ├── SettingsScreen.kt
        ├── TuningScreen.kt
        ├── PermissionsScreen.kt
        ├── StorageScreen.kt
        ├── AppearanceScreen.kt
        ├── DeviceNameScreen.kt
        └── AboutScreen.kt
```

包结构规则：根包只放 UI 入口和 JNI 类；其余按功能分包，页面之间不互相
依赖具体实现，只共享 `state/` 里的可观察状态。

AIDL 契约（`ILlmService` / `ILlmCallback`）位于
`apps/android/app/src/main/aidl/dev/bicycle/app/worker/`，与 `worker/` 包一一对应。

## 6. 构建

```powershell
# 只编译 Kotlin/Compose（不构建 Rust .so，UI 迭代最快）
gradlew.bat -p apps/android :app:assembleDebug -PskipRust=true

# 完整 APK（默认 arm64-v8a）
gradlew.bat -p apps/android :app:assembleDebug
```

需要 JDK 17+（Android Studio 自带 JBR 即可）和 Android SDK 36。

## 7. 后续可做

- 通知栏快捷操作（暂停同步、打开同步任务页）
- 引导页补充扫码配对快捷入口
