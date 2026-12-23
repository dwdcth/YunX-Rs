# 云析 YunX-Rs

基于上游 [YunX-Desktop](https://github.com/tidain/YunX-Desktop)（`v1.3.4` / `8ee5495`）的 **100% 纯 Rust 原生跨平台重构版**。

彻底移除 Go/Wails3、Vue/WebView 与 Kotlin/GraalVM/Gradle，将桌面客户端（`yunx`）、独立无头远程 WebUI 服务端（`yunx-web`）与本机 CDP 远程登录工具（`yunx-cli`）统一构建为自包含原生单二进制，覆盖 **Linux（x86_64 / ARM64 / LoongArch64 龙芯新世界）、Windows（x86_64）、macOS（Apple Silicon / Intel）** 6 大平台。

> 预编译 6 平台二进制下载：[GitHub Releases](https://github.com/dwdcth/YunX-Rs/releases)

---

## 为什么这么做（核心设计取舍）

### 1. 为什么放弃 WebView，改用纯 Rust 原生 GUI（CPUI 0.4.3）？
- **避开 WebKitGTK / WebView 兼容与打包泥潭**：Wails / Tauri 在 Linux 上强依赖系统 WebKitGTK / GTK，在 Wayland、NVIDIA 驱动、不同发行版以及龙芯（LoongArch64）架构上经常出现白屏、动态库冲突和内存暴涨。
- **单一自包含原生二进制**：改用纯 CPU 渲染的 Rust 原生框架 **CPUI 0.4.3**（`cpui` + `cpui-desktop` + `cpui-notify`），完全不依赖 GTK / WebKitGTK / CEF / WebView2，启动快、占用低，支持浅色/深色/跟随系统与 6 套强调色预设，并适配 Wayland 托盘关闭/重开生命周期。

### 2. 为什么不用内嵌浏览器登录，改用系统浏览器 CDP 回调？
- 网盘与视频站点普遍带有风控、滑块验证码、HttpOnly Cookie 和前端动态签名（如抖音、迅雷）。
- **直接复用系统现成的 Chromium / Chrome / Edge**：通过 `crates/yunx-cdp` 走标准 Chrome DevTools Protocol（WebSocket JSON-RPC），交互登录时拉起独立 `--app` 窗口自动回传 Cookie / `localStorage`，无头解析时走 `--headless=new`（经 `register_headless_web_handler` 注入核心）。既免去打包数百 MB 浏览器内核，又拥有与真浏览器一致的兼容性。

### 3. 为什么把 Kotlin + GraalVM 核心彻底重写为纯 Rust（`crates/yunx-core`）？
- 原版通过 GraalVM Native Image 将 Kotlin `:core` 编译成共享库（`libyunxcore.so/.dll/.dylib`）再由宿主 `dlopen` 调用，存在明显局限：
  1. **交叉编译受限**：GraalVM 无法在单机交叉编译 Windows / macOS / Linux ARM64 / LoongArch64；
  2. **构建链重且割裂**：同时维护 JDK、Gradle、GraalVM 反射配置与宿主语言，体积大、迭代慢。
- 完整移植到纯 Rust `crates/yunx-core` 后：
  - **零 JVM / 零 GraalVM / 零 `libloading`**：全部核心静态编入单一可执行文件；
  - **数据 100% 向下兼容**：与原版 `~/.yunx-desktop` 保持一致的 Room v13 SQLite 表结构、`credential.key` AES-256-GCM 密钥封装与 `.yunx` 认证备份格式，原版数据可无缝只读导入。

### 4. 为什么普通下载采用 `aria2-next` + Rust 原生协议补全？
- `aria2-next` 精简掉了 FTP/FTPS、Metalink 3 等老旧协议，而直接提示不支持会破坏用户体验。
- 在 `crates/yunx-downloadd` 中做到**对用户完全透明的混合调度**，并在全部 6 平台发布包中**开箱内置 `aria2-next v3.1.5`**（自动优先发现同级内置二进制，免手动安装配置）：
  - `http(s)://`、BT、磁力、`ed2k://`、`sftp://`、Metalink 走内置 `aria2-next` JSON-RPC（自动把 Metalink 3 转为 Metalink 4；前 5 平台采用官方 `v3.1.5` 发布版，龙芯 LoongArch64 由本地 Zig 0.17 交叉编译，`GLIBC ≤ 2.36` 且零 `libstdc++` 依赖）；
  - `ftp://` 与 `ftps://`（自动识别显式 `AUTH TLS` 与隐式 TLS）直接在 Rust 侧用 `suppaftp` + `rustls` 下载，支持 `REST` 断点续传、限速与忽略证书错误选项；
  - `thunder://` / `flashget://` / `qqdl://` 迅雷/快车/旋风加密链接自动解码后投递。

### 5. 为什么远程 WebUI 选用 Axum + Tera + HTMX + 离线 DaisyUI + Alpine.js，并拆出 `yunx-web` 与 `yunx-cli`？
- **零前端构建工具链、零外网 CDN**：静态 CSS/JS 与 Tera 模板直接编译进二进制，不需要 Node.js / npm / Vite，内网 NAS / VPS 开箱即用。
- **动静分离、双形态共享核心**：
  - `yunx-web`：不含 CPUI/任何图形库依赖的纯无头服务端二进制，专为 NAS / 服务器 / Docker 设计；
  - `yunx`：桌面端既可在设置中一键开关内置 WebUI，也支持 `yunx serve` 无头启动。
- **解决无头服务器无法本机登录的痛点**：复用跨平台单文件 `yunx-cli`（支持在 WebUI 页面直接下载），提供两种安全回传方式——一次性 Token 一键回传（`remote-login`）或导出 `yunx-cred-v1` JSON 文件后在 WebUI 上传导入（`login-export`）。

### 6. 为什么全链路用 `rustls` + Zig-First 单机 6 平台交叉编译？
- **零 OpenSSL（无 `openssl-sys` / `native-tls`）**：全部 HTTPS / FTPS / WebSocket TLS 统一走纯 Rust `rustls` + `ring` + `webpki-roots`，彻底避开不同 Linux 发行版的 `libssl.so` 版本地狱。
- **单台 Linux 宿主机出 6 平台包**：采用 Zig-First 方案（`cargo-zigbuild` + Zig + ARM64/LoongArch64 sysroot + macOS SDK），产出 **Linux x86_64（GLIBC ≤ 2.35）/ ARM64（GLIBC ≤ 2.35）/ LoongArch64（GLIBC ≤ 2.36）、Windows x86_64（零外部 MinGW DLL）、macOS ARM64（带 `LC_CODE_SIGNATURE`）/ x86_64** 共 6 平台 18 个二进制，全部通过 ABI 可移植性审计，不消耗任何 GitHub Actions CI 额度。

---

## 用了什么技术栈

| 层级 | 核心依赖 / 技术 | 用途 |
| --- | --- | --- |
| **桌面原生界面** | `cpui 0.4.3`, `cpui-desktop`, `cpui-notify`, `arboard`, `open` | 零 WebView 桌面界面、多主题/虚拟化列表、系统托盘与通知、剪贴板监听 |
| **异步与网络** | `tokio`, `reqwest`（`rustls-tls`）, `rustls` + `ring`, `webpki-roots`, `tungstenite` | 多分片并发下载、网盘/视频 API、忽略证书校验开关、CDP WebSocket |
| **数据与安全** | `rusqlite`（`bundled`）, `roxmltree`, `aes`, `aes-gcm`, `cbc`, `pbkdf2`, `hmac`, `sha1/sha2/md5`, `num-bigint`, `crc32fast`, `flate2` | Room v13 兼容 SQLite、Java Preferences XML 兼容 KV、AES-256-GCM 凭证加密、115 RSA/密钥表、蓝奏/123/移动云签名与认证备份 |
| **媒体与下载** | 自研 ISO BMFF DASH 合轨器、`ffmpeg` 调用、HLS 下载器、`image` + XMP/Exif 写入器 | B 站/视频 DASH 音视频合轨（含 `tfhd 0x10/0x20` 修复与 >4GB `co64`）、HLS 解密合并、Live Photo / MotionPhoto 合成 |
| **普通下载扩展** | `aria2-next`/`aria2c` RPC、`suppaftp`（`rustls-ring`）、`encoding_rs` | HTTP/BT/磁力/ed2k/SFTP/Metalink 调度、原生 FTP/FTPS 引擎、专链解码 |
| **插件沙箱** | `rquickjs`（QuickJS）、`scraper` | UserScript 解析插件执行环境，支持 GB2312/UTF-8 转码与超时中断 |
| **远程 WebUI** | `axum 0.8`, `tera`, `HTMX`, 预编译离线 `DaisyUI / Tailwind CSS`, `Alpine.js` | 无前端构建、零外网依赖的轻量远程管理与下载控制台 |
| **跨平台构建** | `cargo-zigbuild`, `zig`, `clang`/`lld`（ARM64 sysroot）, `MacOSX14.5.sdk` | 单 Linux 宿主机 6 平台交叉编译 + `opt-level="s"` / `thin LTO` / `strip` 瘦身 + ABI 审计 |

---

## Workspace 结构

| 路径 | 说明 |
| --- | --- |
| `crates/yunx-baidupcs/` | 裁剪自 `vendor/BaiduPCS-Rust` 的纯 Rust 百度网盘防风控协议库（默认百度引擎：`LocateSign` + Web 预热 + 风控重试 + 分块删除 + 企业版 `/apaas/share`），构建期自动应用 `patches/baidupcs-rust/*.patch`，详见 [docs/baidupcs-rust-vendor.md](docs/baidupcs-rust-vendor.md) |
| `crates/yunx-core/` | **纯 Rust 核心**：60+ JSON 命令引擎（`engine.rs`）、SQLite/KV/设置/安全层、10 大网盘（夸克/UC/百度双引擎/迅雷/移动139/123/115/光鸭/蓝奏优享/蓝奏）+ 星海口令、7 平台视频解析（B站/抖音/小红书/微博/快手/AcFun/Pixiv）、内置多分片下载引擎（慢连接抢占 / C2 多源 / 直写 / DASH / HLS / MotionPhoto） |
| `crates/yunx-cdp/` | 系统 Chromium/Chrome/Edge 探测、WebSocket JSON-RPC、交互登录与无头提取 |
| `crates/yunx-downloadd/` | 普通下载调度：`aria2-next`/`aria2c` RPC + 原生 `ftp://`/`ftps://` + Metalink 3→4 + 迅雷/快车/旋风解码 + 独立任务 SQLite |
| `crates/yunx-pluginsys/` | QuickJS（`rquickjs`）UserScript 解析插件沙箱 |
| `crates/yunx-host/` | 宿主能力：系统代理探测、ffmpeg/ffplay 定位、预览代理、浏览器扩展桥（`127.0.0.1:37021..=37030`）、剪贴板与防休眠、原版 `~/.yunx-desktop` 只读导入 |
| `crates/yunx-cli/` | 命令行工具：本机 CDP 远程登录回传（`remote-login`）、凭证导出（`login-export`）、平台查询（`platforms`）与无界面冒烟自检（`smoke`） |
| `crates/yunx-web/` | 远程 WebUI 服务端库与无图形依赖独立二进制 `yunx-web` |
| `crates/yunx-app/` | CPUI 0.4.3 桌面主程序 `yunx`（含内置 WebUI 开关、`yunx serve` 无头模式与图标/`.desktop` 资源） |
| `vendor/BaiduPCS-Rust/` | 上游 [BaiduPCS-Rust](https://github.com/komorebiCarry/BaiduPCS-Rust)（Apache-2.0）git submodule（保持只读干净，改动统一维护于 `patches/baidupcs-rust/`） |
| `upstream/YunX-Desktop/` | 上游原版 git submodule（只读对照与同步源，当前 `8ee5495` / `v1.3.4`） |

---

## 快速使用

### 1. 直接下载预编译包
前往 [Releases](https://github.com/dwdcth/YunX-Rs/releases) 下载对应平台安装包（Linux 为 `.tar.gz`、Windows 为 `.zip`、macOS 为 `.dmg`；均已内置 `yunx`、`yunx-web`、`yunx-cli` 与 `aria2-next v3.1.5`，开箱即用），或单独下载 `yunx-cli-*`：
- **桌面客户端**：Linux 运行 `./yunx`，Windows 双击 `yunx.exe`，macOS 打开 `.dmg` 将 `YunX.app` 拖入 `Applications`。
  - macOS 若首次运行提示无法验证/已损坏，请在终端执行：`xattr -dr com.apple.quarantine /Applications/YunX.app`
- **Wayland 桌面集成（Linux 可选）**：压缩包内 `share/` 提供 `.desktop` 与图标：
  ```bash
  mkdir -p ~/.local/share/applications ~/.local/share/icons/hicolor/128x128/apps
  cp share/yunx-desktop.desktop ~/.local/share/applications/
  cp share/appicon.png ~/.local/share/icons/hicolor/128x128/apps/yunx-desktop.png
  ```

### 2. 远程 WebUI 与本机 CDP 登录
```bash
# 方式 1：独立无头服务端（推荐用于 NAS / VPS / Docker，无图形库依赖）
./yunx-web --bind 0.0.0.0:8787 --password <你的密码> --download-root /data/downloads

# 方式 2：复用桌面端二进制无头启动
./yunx serve --bind 0.0.0.0:8787 --password <你的密码> --download-root /data/downloads

# 方式 3：桌面端「设置中心 → 网络与浏览器 → 远程 WebUI 服务」直接开关
```
常用环境变量：`YUNX_WEB_BIND`、`YUNX_WEB_PASSWORD` / `YUNX_WEB_TOKEN`、`YUNX_WEB_NO_AUTH`、`YUNX_WEB_DOWNLOAD_ROOT`、`YUNX_CLI_BIN`、`YUNX_CLI_DIR`。非回环监听且未设置密码时会自动生成随机密码并输出到日志。

远程服务器登录网盘/视频账号（在本机运行 `yunx-cli`）：
1. **一键回传**：在 WebUI「账号与远程登录」生成 5 分钟有效的一次性 Token 命令后运行：
   ```bash
   ./yunx-cli remote-login --server http://<服务器>:8787 --token <一次性Token> --platform quark
   ```
2. **文件导出 / 导入**：本机导出 `yunx-cred-v1` JSON（权限 `0600`），再到 WebUI 页面上传导入：
   ```bash
   ./yunx-cli login-export --platform quark --out quark-cred.json
   # 视频平台加 --video，例如：
   ./yunx-cli login-export --platform BILIBILI --video --out bili-cred.json
   ```

---

## 本地构建与测试

只需要 Rust 工具链（无需 JDK / Gradle / Node.js / OpenSSL 开发包）：

```bash
# 0. 拉取含子仓库的完整源码
git submodule update --init --recursive

# 1. 安装 Rust 工具链（可选，使用 mise）
mise install

# 2. 编译全部三个二进制（yunx / yunx-web / yunx-cli）
cargo build --release

# 3. 无界面冒烟自检（全程临时目录隔离）
cargo run -p yunx-cli -- smoke

# 4. 运行完整测试矩阵（核心单测 + BaiduPCS-Rust 协议单测/属性测试 + 回环下载 + 引擎集成 + Axum 路由 + 真 Chromium 无头 + FTP/FTPS + 内置 aria2 探测）
cargo test --workspace

# 5. 使用 Zig 在单台 Linux 上交叉编译龙芯 LoongArch64 版 aria2-next（零 sysroot、零 libstdc++ 依赖）
bash scripts/build-aria2-next-loong64.sh --version v3.1.5 --glibc 2.38
```

---

## 数据目录与隔离

- 默认运行目录：`~/.yunx-wails/`（prefs 节点 `yunx-wails`），与原版 `~/.yunx-desktop/` 隔离可双开；首次启动检测到原版数据时弹窗询问是否只读导入。
- 支持通过 `YUNX_DESKTOP_DATA_DIR`、`YUNX_PREFS_USER_ROOT`、`YUNX_PREFS_NODE` 指定独立运行环境。
- 测试模式自动落盘到临时目录（`/tmp/yunx-*-<pid>`），绝不触碰真实用户数据。

## 上游同步与开发指南

- 完整的上游同步分诊流程、Kotlin→Rust 地道改写规范、全链路性能优化、Crate 拆分边界与产品设计原则见 **[docs/ENGINEERING_GUIDE.md](docs/ENGINEERING_GUIDE.md)**（全局开发红线摘要见 **[AGENTS.md](AGENTS.md)**）。

```bash
cd upstream/YunX-Desktop && git fetch && git checkout main && git pull --ff-only && cd ../..
# 按 docs/ENGINEERING_GUIDE.md 分诊对照上游变更，以地道 Rust 移植至对应 crate
cargo test --workspace
```

## License

AGPL-3.0-or-later（随上游原版）。
