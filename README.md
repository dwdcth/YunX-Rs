# 云析 YunX（100% 纯 Rust 原生版）

基于 **纯 Rust + [CPUI 0.4.3](https://crates.io/crates/cpui)** 重构的原版 [YunX-Desktop](https://github.com/tidain/YunX-Desktop) 跨平台移植版。

- **100% 纯 Rust 核心（零 GraalVM / 零 JDK / 零 Gradle）**：原 Kotlin + GraalVM Native Image 共享库（`libyunxcore.so`）已完整重写为 `crates/yunx-core`（Room v13 兼容 SQLite、AES-256-GCM 凭证加密、10 大网盘 + 星海口令、7 平台视频解析、内置多分片下载引擎、纯 Rust DASH 合轨器 / HLS / MotionPhoto），所有平台构建为单一自包含原生二进制（无 `libloading`、无 OpenSSL、无 C++）。
- **零 WebView 依赖**：无需 WebKitGTK / GTK / CEF / wry（Release 二进制仅依赖 `libc`、`libm`、`libgcc_s`）。
- **系统浏览器 CDP 登录与无头解析（方案 B）**：直接调用系统已安装的 Chromium / Chrome / Edge，支持 `--app` 窗口交互登录（含 HttpOnly Cookie、同名去重及迅雷 `localStorage`）与 `--headless=new` 无头提取（经 `register_headless_web_handler` 注入纯 Rust 核心，支持抖音解析与迅雷验证码刷新）。
- **数据 100% 兼容**：与原版 `~/.yunx-desktop` 同一套 SQLite schema、`credential.key` 密钥封装与认证备份格式，Java 版迁移过来的数据无缝读取。
- **现代界面重构**：支持浅色 / 深色 / 跟随系统、6 套强调色预设、紧凑密度、侧边栏实时速率与 CDP 状态卡、KPI 卡片、虚拟化文件表格、面包屑导航、原生文件弹窗与托盘生命周期（Wayland 安全关闭重开）。

## Workspace 结构

| 路径 | 说明 |
| --- | --- |
| `crates/yunx-core/` | **纯 Rust 核心**：JSON 命令引擎（`engine.rs`，对齐原 DllFacade 命令面）+ 数据库/KV/设置/安全层 + 10 平台网盘 API + 7 平台视频解析器 + 内置下载引擎（多分片 Range / 慢分片抢占 / C2 多源 / DASH 合轨 / HLS / MotionPhoto） |
| `crates/yunx-cdp/` | 系统 Chromium/Chrome/Edge 探测、WebSocket JSON-RPC、交互登录与无头提取 |
| `crates/yunx-downloadd/` | 普通下载调度：`aria2-next` / `aria2c` RPC 子进程（HTTP/BT/磁力/ed2k/SFTP/Metalink，自动将 Metalink 3 转 4）+ 原生 `ftp://` / `ftps://` 引擎 + `thunder://` / `flashget://` / `qqdl://` 自动解码 + 独立 SQLite |
| `crates/yunx-pluginsys/` | QuickJS（`rquickjs`）UserScript 解析插件沙箱，支持 GB2312/UTF-8 转码与超时中断 |
| `crates/yunx-host/` | 宿主能力：代理/ffmpeg/ffplay、预览代理、浏览器扩展桥（`127.0.0.1:37021..=37030`）、剪贴板与防休眠、原版 `~/.yunx-desktop` 只读导入 |
| `crates/yunx-cli/` | 命令行工具：本机 CDP 远程登录回传（`remote-login`）、凭证文件导出（`login-export`）、平台查询（`platforms`）及无界面冒烟自检（`smoke`） |
| `crates/yunx-web/` | 远程 WebUI（Axum + Tera + HTMX + 离线 DaisyUI/Tailwind + Alpine.js），同时产出无图形依赖独立服务端二进制 `yunx-web` 与可嵌入库 |
| `crates/yunx-app/` | CPUI 0.4.3 桌面主程序（二进制 `yunx`，支持内置 WebUI 开关与 `yunx serve` 无头模式），含图标与 `.desktop` 资源（`assets/`） |
| `upstream/YunX-Desktop/` | 上游原版 git submodule（只读对照与同步源，当前 `8ee5495` / `v1.3.4`） |

## 构建与运行（Linux）

```bash
# 1. 安装工具链（只要 Rust）
mise install

# 2. 编译并运行 Rust CPUI 桌面客户端
cargo build --release -p yunx-app
./target/release/yunx
```

冒烟测试（无 GUI，全程临时目录隔离）：

```bash
cargo run -p yunx-cli -- smoke
```

单元测试（含真实 Chromium 无头提取、回环 HTTP 多分片下载与暂停续传测试）：

```bash
cargo test --workspace
```

### 交叉编译目标（6 平台单二进制）

`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`loongarch64-unknown-linux-gnu`、`x86_64-pc-windows-gnu`（Zig 零 MinGW DLL 构建）、`aarch64-apple-darwin`、`x86_64-apple-darwin` —— 核心与全部依赖均为纯 Rust / 标准 C，无任何 JVM 原生镜像工具链要求。

### Wayland 桌面集成（可选推荐）

安装 `.desktop` 文件以启用 Wayland Portal、图标及窗口类匹配（`app_id = "yunx-desktop"`）：

```bash
mkdir -p ~/.local/share/applications ~/.local/share/icons/hicolor/128x128/apps
cp crates/yunx-app/assets/yunx-desktop.desktop ~/.local/share/applications/
cp crates/yunx-app/assets/appicon.png ~/.local/share/icons/hicolor/128x128/apps/yunx-desktop.png
```

## 数据目录与隔离

- 默认运行目录：`~/.yunx-wails/`（prefs 节点 `yunx-wails`），与原版 `~/.yunx-desktop/` 独立、可双开；首次启动若检测到原版数据会弹窗询问是否只读导入。
- 支持通过 `YUNX_DESKTOP_DATA_DIR`、`YUNX_PREFS_USER_ROOT`、`YUNX_PREFS_NODE` 隔离运行或测试环境。
- 单测在 `cfg(test)` 下自动把数据根落到 `/tmp/yunx-core-test-<pid>`，绝不触碰真实用户目录。

## 远程 WebUI 与本机 CDP 登录（Axum + Tera + HTMX + DaisyUI + Alpine.js）

全部前端资源（`htmx`、`alpine`、`daisyui` 静态 CSS/JS 与 Tera 模板）已内嵌进二进制，零 Node.js 构建步骤、零外网 CDN 依赖。

```bash
# 方式 1：独立无头服务端二进制（推荐用于 NAS / VPS / Docker，不含 CPUI/图形依赖）
cargo build --release -p yunx-web -p yunx-cli
./target/release/yunx-web --bind 0.0.0.0:8787 --password <你的密码> --download-root /data/downloads

# 方式 2：复用桌面端二进制无头启动
./target/release/yunx serve --bind 0.0.0.0:8787 --password <你的密码> --download-root /data/downloads

# 方式 3：桌面端「设置中心 → 网络与浏览器 → 远程 WebUI 服务」直接开关
```

常用环境变量：`YUNX_WEB_BIND`、`YUNX_WEB_PASSWORD` / `YUNX_WEB_TOKEN`、`YUNX_WEB_NO_AUTH`、`YUNX_WEB_DOWNLOAD_ROOT`、`YUNX_CLI_BIN`、`YUNX_CLI_DIR`。非回环监听且未指定密码时会自动生成随机密码并打印到日志。

### 远程登录两种方式（复用 `yunx-cli`，可直接在 WebUI 下载）
1. **一键回传**：在 WebUI「账号与远程登录」生成 5 分钟有效的一次性 Token 命令，在本机运行：
   ```bash
   ./yunx-cli remote-login --server http://你的服务器:8787 --token <一次性Token> --platform quark
   ```
2. **文件导出 / 导入**：在本机导出 `yunx-cred-v1` JSON 凭证文件（权限 `0600`），再通过 WebUI 上传：
   ```bash
   ./yunx-cli login-export --platform quark --out quark-cred.json
   # 视频平台加 --video，例如：
   ./yunx-cli login-export --platform BILIBILI --video --out bili-cred.json
   ```

## 已知说明

- `crates/yunx-downloadd/src/ftp.rs` 原生支持 `ftp://` 与 `ftps://`（基于 `suppaftp` + `rustls` 纯 Rust TLS，自动适配显式 `AUTH TLS` 与隐式 TLS，支持 `REST` 断点续传、限速与 `ignoreSslCert` 设置，无 OpenSSL 依赖）。
- 下载引擎的 DASH 合轨优先用系统 `ffmpeg`（`-c copy -movflags +faststart`），找不到时回退纯 Rust ISO BMFF 合轨器（含 PR #105 `tfhd 0x10/0x20` 顺序修复与 >4GB `co64` 支持）。

## 上游同步

```bash
cd upstream/YunX-Desktop && git fetch && git checkout main && git pull --ff-only && cd ../..
# 对照 upstream/YunX-Desktop 下的 Kotlin 源，把变更点移植进 crates/yunx-core 对应模块
cargo test --workspace
```

## License

AGPL-3.0-or-later（随原版）。
