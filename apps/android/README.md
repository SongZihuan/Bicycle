# Bicycle Android Worker

Android front-end for the Bicycle worker: a foreground service hosts the Rust
worker session (`crates/worker-android`) and keeps it alive in the background.

## Layout

```
apps/android/
├── app/src/main/java/dev/bicycle/app/
│   ├── MainActivity.kt    # pairing + start/stop UI
│   ├── WorkerService.kt   # foreground service (specialUse | dataSync)
│   ├── RouterDiscovery.kt # NsdManager browse of _bicycle-router._tcp.
│   ├── NativeWorker.kt    # JNI bridge to libbicycle_worker_android.so
│   ├── DeviceInfo.kt      # auto-collected model / OS / RAM / disk for registration
│   └── PairingStore.kt    # endpoint / secret / device token (SharedPreferences)
└── app/build.gradle.kts   # cargo build per ABI + copies .so into the APK
```

The Rust side lives in `crates/worker-android` (JNI symbols) and uses the same
`worker-core` session and `worker-llama` engine as the desktop tests.

## Process model

Inference is isolated in a second process so a native crash or OOM kills only
the engine, and unloading it returns all model memory:

```
app process                                  :llm process
┌─────────────────────────────────┐          ┌──────────────────────────────┐
│ WorkerService (foreground)      │          │ LlmService (AIDL)            │
│ Runner ── RemoteEngine (Rust)   │          │   └─ NativeEngine (JNI)      │
│   └─ JNI ── LlmBridge (Kotlin)   │◄─AIDL───►│        └─ LlamaEngine       │
│        └─ ILlmService client    │          │             └─ llama.cpp    │
└─────────────────────────────────┘          └──────────────────────────────┘
```

- AIDL: `ILlmService` (`load`, `unload`, `activeModel`, `generate`, `stop`) and
  the one-way `ILlmCallback.onToken`.
- `generate` blocks on a Binder thread in `:llm`; tokens cross back through the
  callback into a queue that the Rust `RemoteEngine` drains, so the runner
  thread never blocks on Binder.
- The session config, model sync and router connection stay in the app process.
- `WorkerService` falls back to the in-process engine when the bridge cannot
  start (e.g. a Kotlin-only build).

A later stage moves llama.cpp into an isolated `:llm` process behind AIDL.

## Registration uplink

Every `Hello` carries a `Capabilities` frame built automatically by the worker
session: installed models, free RAM/disk, backend, max context, llama.cpp build
and the device identity collected by `DeviceInfo` (platform, OS version,
manufacturer, model, app version, CPU ABI). The router stores that identity in
`devices.json` when the phone pairs, and refreshes it on every reconnect, so
nothing has to be typed on the phone.

## Model storage

Synced models live in the public folder `/sdcard/Bicycle/models` so they
survive an uninstall (Android deletes everything under `Android/data` when the
app is removed). Using it needs "All files access" on API 30+
(`MANAGE_EXTERNAL_STORAGE`, granted from the app's button) or the storage
permission on API 26-29. Without that grant the app falls back to
`Android/data/dev.bicycle.app/files/models`, and models are re-downloaded after
an uninstall. Models left in the old dir are moved over after the grant.

## Model repository

The app can browse the PC model repository and pull models without touching the
desktop UI:

- the 仓库 page reads the router's authenticated `GET /models` JSON API
  (`{"models": […]}` with manifest fields, download path and mirror sources)
  and also understands the gRPC `RepoModels` listing pushed over the worker
  session; responses are cached on disk for offline viewing;
- the listing shows size, quant, parameters, context, PC download state,
  installed state, license and source mirrors per model, with a detail sheet
  exposing the raw per-model JSON and a viewer for the full payload;
- the download button sends `ModelWanted`; the router answers with a
  `SyncRequest`; if the GGUF is not on the PC yet it downloads it first and
  syncs it when the download completes;
- sync requests go through a persisted queue (`state/SyncTasks`): requesting
  one starts the foreground service when it is stopped, and only one sync runs
  at a time. The 同步任务 page shows progress, speed and ETA, and can
  pause/resume/retry: pausing cancels the Rust sync task (the `.part` file is
  kept, so resuming continues from the breakpoint);
- sync progress is shown in the foreground notification and in the app.

There is no embedded model catalog in the APK: the PC router is the single
source of truth for repository contents.

## Prerequisites

- Android SDK with platform 36, build-tools, NDK `28.2.13676358`
- JDK 17+ (Android Studio's JBR works)
- Rust Android targets:
  `rustup target add aarch64-linux-android x86_64-linux-android armv7-linux-androideabi`

## Build

Gradle (wrapper not committed; use Android Studio's Gradle or a local one):

```powershell
# phone (default)
gradle -p apps/android :app:assembleDebug
# emulator (x86_64)
gradle -p apps/android :app:assembleDebug -PrustAbis=x86_64
# Kotlin only, no Rust (fast UI iteration)
gradle -p apps/android :app:assembleDebug -PskipRust=true
```

`app/build.gradle.kts` passes the NDK linkers (`CC_*`, `AR_*`,
`CARGO_TARGET_*_LINKER`) to cargo, so no `cargo-ndk` is needed.

## Install

```powershell
adb install -r apps/android/app/build/outputs/apk/debug/app-debug.apk
```
