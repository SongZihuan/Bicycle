# Bicycle Desktop UI

PC 端桌面客户端：Tauri 2 外壳 + React/TypeScript 前端。应用进程内嵌并托管
`bicycle-router`（HTTP API 与手机 gRPC 链路），一个窗口就是整套控制面。

## 目录结构

```
crates/desktop/
├── index.html            # Vite 入口
├── package.json
├── vite.config.ts
├── src/                  # React 前端（api.ts 封装 router HTTP API）
└── src-tauri/            # Rust 侧（Tauri 外壳 + 内嵌 router）
    ├── Cargo.toml
    ├── tauri.conf.json
    ├── capabilities/
    └── src/main.rs
```

## 开发

需要 Node（建议 nvm）与 Rust 工具链。

```powershell
cd crates/desktop
npm install
npm run tauri dev       # Vite HMR + Tauri 窗口
```

只调前端、不启动 Tauri 时，可以 `npm run dev`，并在浏览器 localStorage 中设置：

- `bicycle.endpoint`：router 地址，默认 `http://127.0.0.1:8443`
- `bicycle.token`：`pairing.json` 里的 `token`（`/control/*` 需要）

## 构建

```powershell
npm run build           # 前端 → dist/
cargo build -p bicycle-desktop
```

打包安装程序用 `npm run tauri build`。

## 运行期

- 配置：`~/.bicycle/config.toml`（`BICYCLE_HOME` 可覆盖）
- PC HTTP API：`0.0.0.0:8443`（OpenAI 兼容 `/v1/*`、模型文件、`/control/*`）
- 手机 worker gRPC：`0.0.0.0:8444`
- 手机连接后，在「概览」里可加载/卸载模型，在「对话」里发起推理。
