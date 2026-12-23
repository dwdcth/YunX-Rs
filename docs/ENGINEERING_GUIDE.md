# YunX-Rs 全局架构、演进与产品设计指南

> 本文档是 **YunX-Rs**（基于上游 [tidain/YunX-Desktop](https://github.com/tidain/YunX-Desktop) 的纯 Rust 原生跨平台重构版）的长期工程宪章与设计手册。
> 适用于人类维护者及所有协同开发的 AI 编程代理（Antigravity / Claude Code 等），涵盖五大核心主题：
> 1. **上游更新同步流程**（`upstream/YunX-Desktop` 与 `vendor/BaiduPCS-Rust`）
> 2. **将上游 Kotlin 改写为地道、更优雅的 Rust**（拒绝 1:1 机械翻译）
> 3. **全链路性能优化方法论**（下载 I/O、SQLite/KV、CPUI、WebUI、进程生命周期与体积）
> 4. **Crate 拆分与模块边界演进**（架构分层、防腐化规则与热点重构路线）
> 5. **产品设计与用户体验原则**（桌面原生 + 远程 WebUI + CLI 一体化设计）

---

## 一、上游更新同步规范

YunX-Rs 同时维护两个**严格只读**的 Git Submodule 上游：

| 子仓库路径 | 上游项目 | 定位 | 维护策略 |
| --- | --- | --- | --- |
| `upstream/YunX-Desktop` | `tidain/YunX-Desktop` | 业务需求、网盘/视频协议、SQLite Schema 演进的**参考源** | 永不直接修改；对照 diff 按需吸收，用地道 Rust 重写 |
| `vendor/BaiduPCS-Rust` | `komorebiCarry/BaiduPCS-Rust` | 百度网盘防风控协议库源码（Apache-2.0） | 子仓库保持 100% 干净；所有改动维护在 `patches/baidupcs-rust/*.patch`，由 `crates/yunx-baidupcs/build.rs` 构建期自动应用（详见 [baidupcs-rust-vendor.md](baidupcs-rust-vendor.md)） |

### 1.1 `upstream/YunX-Desktop` 标准同步 6 步流程

#### 第 1 步：拉取上游并产出结构化变更清单（先看全景，不动代码）

```bash
OLD_REV=$(git rev-parse HEAD:upstream/YunX-Desktop)
git -C upstream/YunX-Desktop fetch origin
git -C upstream/YunX-Desktop log --oneline --stat "${OLD_REV}..origin/main"
```

按目录将变更归类，快速判断影响面：
- `data/network/`、`data/network/video/` → 网盘/视频协议、签名、风控、API 字段变更
- `data/download/` → 分片下载、直写、HLS/DASH 合轨、MotionPhoto
- `data/db/`、`data/security/`、`data/backup/`、`data/prefs/` → 数据持久化、加密与兼容性
- `data/bridge/`、`data/preview/`、`data/storage/`、`data/update/`、`data/announcement/` → 宿主外围能力
- `ui/` → 产品交互变化（需先抽象成产品需求，再按 CPUI + WebUI 双端重新设计）
- `data/gopeed/`、`ui/jcef/`、Gradle/jpackage 脚本 → 技术栈差异项（通常直接跳过）

#### 第 2 步：四类分诊决策矩阵（Triage Matrix）

在写任何一行代码前，必须把每条上游提交归入下面四类之一，**严禁不加甄别逐行搬运**：

| 分类 | 判定标准 | 处理策略 | 典型例子 |
| --- | --- | --- | --- |
| **A 类：必须对齐** | 涉及外部网站协议、签名算法、SQLite 表结构、密钥/备份格式兼容性 | **语义 100% 对齐**，优先补充单测/协议测试锁定回归 | 网盘接口参数变更、B 站合轨 `tfhd` 标志修复、Room DB 新增字段、`.yunx` 备份加密格式 |
| **B 类：吸收意图、Rust 重构** | 涉及并发调度、缓存策略、重试退避、错误恢复、目录迁移等内部工程逻辑 | **只提取需求与边界条件**，按 Rust 所有权/状态机/异步范式重新设计（见第二章） | 慢连接抢占、HLS 并发策略、磁盘配额预检、缓存清理安全防误删 |
| **C 类：产品消化、双端重构** | 上游 Compose 界面新增功能或交互优化 | **不照抄 Android/Compose 形态**；重新设计原生 CPUI 桌面体验，并评估远程 WebUI 是否同步闭环 | 设置项分组、批量操作、预览能力、账号风控提示 |
| **D 类：显式跳过** | 上游 JVM/JCEF/Gopeed/Windows 专属技术债 | **明确记录跳过理由，绝不引入** | JCEF 内核补丁、Gopeed 进程管理、GraalVM 反射配置、Windows JNA/DPAPI 专属代码 |

#### 第 3 步：上游 Kotlin → YunX-Rs 模块精确映射表

| 上游路径（`upstream/YunX-Desktop/desktop/src/main/kotlin/com/yunx/app/`） | YunX-Rs 目标位置 | 备注 |
| --- | --- | --- |
| `data/network/{Quark,Uc,Baidu,Xunlei,C139,Pan123,Pan115,Guangya,Lanzou,ILanzou}*.kt` | `crates/yunx-core/src/cloud/*.rs` | 百度默认走 `baidu_pcs.rs`（`yunx-baidupcs`），原版 `baidu.rs` 保留作回退 |
| `data/network/video/*.kt` | `crates/yunx-core/src/video/*.rs` | 7 视频平台解析；无头抓取经 `register_headless_web_handler` 走 `yunx-cdp` |
| `data/network/GitHub*.kt` | `crates/yunx-core/src/github.rs` | GitHub 链接解析与镜像加速 |
| `data/download/DownloadManager.kt`、`ChunkDownloader.kt`、`HttpRangePolicy.kt` | `crates/yunx-core/src/download/mod.rs` | 纯 Rust `tokio` + `reqwest(rustls)` 引擎 |
| `data/download/{DashMuxer,FfmpegMuxer,HlsDownloader,MotionPhotoWriter}.kt` | `crates/yunx-core/src/download/{dash_muxer,ffmpeg_muxer,hls,motion_photo}.rs` | 流式 I/O，严禁整文件读入内存 |
| `data/db/*.kt` | `crates/yunx-core/src/db.rs` | 保持 Room v13+ SQLite 向下兼容与幂等迁移 |
| `data/security/{DbKeyStore,CredentialCipher}.kt` | `crates/yunx-core/src/security.rs` | 保留 `legacy_java_fingerprints` 兼容解包 |
| `data/backup/*.kt` | `crates/yunx-core/src/backup.rs` | 保持 `.yunx` 认证备份双向互通 |
| `data/prefs/*.kt` | `crates/yunx-core/src/kv.rs` + `settings.rs` | JSON KV 存储 + 首次读取兼容旧 Java `prefs.xml` |
| `data/gopeed/*.kt`、`data/download/MagnetLink.kt` | `crates/yunx-downloadd/src/*.rs` | 已全面升级为 `aria2-next` RPC + 原生 FTP/FTPS + 专链解码 |
| `ui/jcef/*`、`ui/login/*` | `crates/yunx-cdp/src/*.rs` | 零内嵌浏览器，统一走系统 Chromium CDP |
| `data/bridge/*`、`data/preview/*`、`AppContext.kt` | `crates/yunx-host/src/*.rs` | 扩展桥、预览代理、剪贴板/防休眠、原版 `~/.yunx-desktop` 只读导入 |
| `data/announcement/*`、`data/update/*` | `crates/yunx-core/src/misc.rs` | 公告与版本检查 |
| `ui/screens/*`、`ui/viewmodel/*` | `crates/yunx-app/src/` + `crates/yunx-web/src/` | 桌面 CPUI 与远程 WebUI 同步评估 |

#### 第 4 步：数据与配置向下兼容红线

每次同步上游时，必须逐条核查以下兼容性契约：
1. **SQLite 幂等升级**：新增表/列/索引一律走 `CREATE TABLE IF NOT EXISTS` / `PRAGMA table_info` 条件 `ALTER TABLE`，绝不破坏已有 `~/.yunx-wails/yunx.db` 或原版只读导入的 `~/.yunx-desktop/yunx.db`。
2. **密钥与备份双向互通**：不随意更改 `credential.key` 的 `yunx:key:mk:v1:` 前缀、PBKDF2 迭代次数与 `.yunx` 备份格式；若新增字段，保持旧版缺失时有安全默认值。
3. **跨端契约一致**：新增或修改设置项（KV 键 / JSON API 字段）时，必须同步核查 `yunx-core/src/settings.rs`、`yunx-core/src/engine.rs`、`yunx-app` 设置页、`yunx-web` 设置页与 `yunx-cli`，**严禁出现桌面端写 `key_a`、核心/WebUI 读 `key_b` 的键名漂移**。

#### 第 5 步：推进子仓库指针与基线记录

```bash
# 确认上游同步完成后，将 submodule 指向新基线 commit
git -C upstream/YunX-Desktop checkout <target-commit>
# 同步更新 version.txt / README.md 中的上游基线版本与 commit 说明
```

如果本次同步涉及 `vendor/BaiduPCS-Rust`：

```bash
git -C vendor/BaiduPCS-Rust fetch origin
git -C vendor/BaiduPCS-Rust checkout <new-commit>
git -C vendor/BaiduPCS-Rust apply --check ../../patches/baidupcs-rust/*.patch
# 若补丁冲突，更新 patches/baidupcs-rust/*.patch 并同步更新 docs/baidupcs-rust-vendor.md
git -C vendor/BaiduPCS-Rust status --short   # 必须为空！
```

#### 第 6 步：全量验收关口

见本文第六章 [交付与验收清单](#六交付与验收清单definition-of-done)。

---

## 二、把上游 Kotlin 改写为地道、更优雅的 Rust（拒绝 1:1 机械翻译）

> **核心原则**：我们移植的是**业务不变式、协议细节与边界条件**，而不是 JVM 面向对象写法、nullable 防御性样板或 GraalVM FFI 的历史包袱。

以下是从 YunX-Rs 6 万行重构实践中提炼出的 **10 条 Kotlin → Rust 改写准则**：

### 2.1 用代数数据类型（`enum` + 状态机）消灭布尔旗标与可空字段爆炸

**不要这样（Kotlin 常见风格直译）**：
```rust
struct TaskState {
    is_running: bool,
    is_paused: bool,
    is_merging: bool,
    error_msg: Option<String>,
    output_path: Option<PathBuf>,
}
```
这种写法允许 `is_running = true` 同时 `is_paused = true` 且 `error_msg = Some(...)` 等非法状态，逼迫每个消费方到处写防御性 `if`。

**应该这样（让非法状态在类型系统中无法表达）**：
```rust
enum TaskState {
    Queued,
    Resolving,
    Downloading { downloaded: u64, total: Option<u64>, speed_bps: u64 },
    Merging { stage: MergeStage },
    Paused { downloaded: u64, total: Option<u64> },
    Completed { output_path: PathBuf },
    Failed { error: DownloadError, retryable: bool },
}
```

### 2.2 用结构化 `Result<T, DomainError>` 取代 `Exception`、`runCatching` 与字符串匹配

- Kotlin 常通过 `try/catch (e: Exception)` 或 `runCatching { ... }.getOrNull()` 兜底，甚至用 `e.message?.contains("风控")` 决定是否重试。
- 在 Rust 中应为领域层定义结构化错误枚举（配合 `thiserror`）：
  - `AuthExpired` → 引导用户重登，绝不盲目重试；
  - `RateLimited { retry_after: Duration }` → 按带抖动的退避策略重试；
  - `MirrorUnavailable { url }` → 立即摘除该 CDN 节点并切换备用源；
  - `TransientIo(io::Error)` → 允许有限次断点续传重试；
  - `InvalidInput(String)` → 立即失败并展示可操作的中文提示。
- **红线**：核心下载、鉴权、落盘路径严禁 `.ok()` / `unwrap_or_default()` 静默吞错；所有失败必须可观测、可归因。

### 2.3 用所有权 + RAII `Drop` 取代 `try/finally` 与手动 `close()`

- Kotlin 依靠 `try { ... } finally { cleanup() }` 或 GC 终结器；一旦协程取消或提前 `return`，极易残留临时文件、僵尸浏览器进程或未释放的锁。
- Rust 应将每类外部资源包装为带 `Drop` 的守卫：
  - CDP 临时 `--user-data-dir` 与子进程 → `Drop` 时强杀进程树并清目录；
  - 并发槽位与速率限制令牌 → `tokio::sync::OwnedSemaphorePermit` 随任务结束自动归还；
  - 原子文件写入（`.tmp` → `rename`）→ 未显式 `commit()` 则 `Drop` 时自动删除半成品；
  - 原版数据导入门控（`ImportGate`）→ 无论同意、跳过还是异常退出，确保最终 `release()` 不让核心永远卡死。

### 2.4 用依赖注入（显式上下文）取代 JVM 全局 `object` 单例

- 上游 Kotlin 大量使用 `object AppContext`、`object SettingsRepository`、`object DbKeyStore`，导致单元测试互相串状态、难以并发隔离。
- Rust 应坚持**纯函数内核 + 显式上下文入参**：
  - 协议解析、链接分类、签名计算、URL 解码（`thunder://`、`magnet:?`、Metalink 3→4）一律写成**零全局状态纯函数**，单元测试可毫秒级并行执行；
  - 状态组件接收 `&Path` / `Arc<Store>` / `CoreClient`，支持通过 `tempfile::tempdir()` 完全隔离运行，绝不依赖或污染宿主 `~/.yunx-wails`。
  - 仅在进程入口（`main.rs`）做一次依赖装配。

### 2.5 分清同步阻塞与异步并发，杜绝「线程风暴」和「饿死 Tokio 反应器」

- 上游 Kotlin 的 `Dispatchers.IO` 背后是共享弹性线程池；在 Rust 中如果把每个 `launch(Dispatchers.IO)` 机械翻译成 `std::thread::spawn`，高峰期会创建上百 OS 线程，引发栈内存飙升与调度抖动。
- 如果在 `async fn` 中直接调用 `reqwest::blocking`、`rusqlite` 或重 CPU 压缩，又会卡死 Tokio 工作线程导致所有请求超时。
- **YunX-Rs 并发分层范式**：
  1. **网络并发 / 多分片 / 并发 HLS / WebUI 路由**：纯异步 `tokio` + 有界 `Semaphore`（或 `FuturesUnordered` 控并发度）；
  2. **同步阻塞代码在异步上下文中运行**（如 `yunx-web` 调 `CoreClient` / SQLite）：统一包进 `tokio::task::spawn_blocking`；
  3. **桌面 CPUI 后台任务**：常规短任务走有界共享线程池 `UiBus::spawn`；大批量磁盘复制（如原版数据导入）或长阻塞任务走 `UiBus::spawn_dedicated`，避免占满共享池造成 UI 操作卡死。

### 2.6 用 `trait` 与组合沉淀共性，消灭多平台复制粘贴

- 10 大网盘与 7 视频平台存在大量共性流程：提取码/分享链接规范化、Cookie 校验与过期识别、请求头构建、代理与 `ignore_ssl` 注入、多 CDN 直链校验、转存空间预检。
- 新增或重构平台时，**先检查公共基础设施**（`cloud/mod.rs`、`http.rs`、`share_link.rs`、`download/mod.rs`），把通用策略（重试、超时、镜像淘汰、限速、UA 统一）留在公共层，单平台文件只保留**该平台特有的协议报文与签名逻辑**。

### 2.7 逐步淘汰历史 FFI 遗留的无类型 JSON 中转

- 上游旧方案因 GraalVM Native Image C-ABI 限制，被迫通过 `call_raw(json_str) -> json_str` 跨越语言边界。
- 如今全部代码已静态编译在同一个 Rust 进程内：
  - `engine.rs` 保留 JSON 命令门面主要用于兼容 CLI/脚本/统一审计日志；
  - **新功能与新 crate 内部交互优先定义强类型 Rust struct/enum（如 `types.rs`）**，通过编译器在编译期捕获字段缺失、类型不匹配和拼写错误，不再为了“对齐旧接口”而到处手拼 `serde_json::json!({ ... })` 再手动 `.get("foo").and_then(|v| v.as_str())`。

### 2.8 用借用切片、迭代器与 `Cow` 消除热路径堆分配

- Kotlin/JVM 习惯随手 `.substring()`、`.lowercase()`、`.map { ... }.filter { ... }`（链式产生多个中间 `List`），在 GC 语言里感知不强；在 Rust 里如果照搬成大量 `.to_string()` / `.clone()` / `.collect::<Vec<_>>()`，不仅代码啰嗦还会显著拉高内存分配开销。
- 惯用改法：
  - 入参尽量用 `&str` / `&[T]` / `&Path`，而非强制要求 `String` / `Vec<T>`；
  - 条件改写字符串（如仅在含特殊字符时转义文件名）返回 `Cow<'_, str>`；
  - 链式数据变换保持惰性迭代器，只在最终落袋时 `collect()` 一次，已知长度优先 `Vec::with_capacity(n)`。

### 2.9 单向数据流 + 延后动作收集，替代回调地狱与锁嵌套

- Kotlin/Compose 常在组件内部嵌套多层回调 lambda；在 Rust 中如果把 `Arc<Mutex<AppState>>` 塞进多层回调，极易触发借用冲突或锁顺序死锁。
- YunX-Rs 桌面端坚持单向架构：
  - 后台线程只通过 `UiBus::send(AppMsg)` 投递不可变结果，**不持有任何 UI 状态锁**；
  - CPUI `render()` 内遍历列表渲染按钮时，采用**延后动作收集（Deferred Action Collection）**：先记录 `Option<RowAction>`，等迭代结束释放不可变借用后，再统一变更 `&mut YunxApp`；
  - **锁纪律**：持锁期间严禁做任何网络 I/O、磁盘 I/O 或调用外部回调（先在锁内提取轻量快照再 `drop(guard)`）。

### 2.10 编译期平台裁剪 + 纯 Rust 生态优先

- 严禁把 Kotlin 的 `System.getProperty("os.name").lowercase().contains("win")` 运行时字符串判断照搬到 Rust；一律使用 `#[cfg(target_os = "...")]` / `cfg!(windows)`，让编译器死代码消除并确保跨平台类型检查严格通过。
- 所有需要启动子进程的地方（`aria2-next`、`ffmpeg`、Chromium、系统 `ioreg`/`reg`），在 Windows 上必须设置 `CREATE_NO_WINDOW`（`0x0800_0000`），避免弹出控制台黑框。
- TLS、加密、解压、图片、FTP/FTPS 一律优先纯 Rust 方案（`rustls` + `ring`、`suppaftp`、`flate2`、`image`），确保单机 6 平台交叉编译零阻滞。

---

## 三、全链路性能优化方法论

> **核心纪律**：**先量化瓶颈，再动手优化，改完必测回归**。拒绝为了“看起来更快”而引入脆弱的 `unsafe` 或牺牲数据一致性。

### 3.1 下载引擎与网络吞吐（第一主战场）

| 优化点 | 工程规范与 YunX-Rs 实践 | 反模式（禁止） |
| --- | --- | --- |
| **HTTP 连接池复用** | `yunx-core/src/http.rs` 按 `(proxy, ignore_ssl)` 缓存共享 `reqwest::Client`，启用 Keep-Alive 与 HTTP/2 | 每次请求或每个分片重新 `Client::builder().build()` |
| **多源 CDN 调度** | 解析接口返回多条镜像 URL 时（如百度 `LocateDownload` 多 `urls[]`），过滤已知劣质节点（如 `nb.cache`），全量送入分片下载器按速度/失败率动态切换 | 只取 `urls[0]` 硬扛单节点限速或 403 |
| **慢连接抢占（Speculative Stealing）** | 尾部剩余分片被慢连接拖住时，由空闲高速连接切分并抢占剩余区间，避免长尾卡在 99% | 等最慢的一条分片超时才整体重试 |
| **HLS 并发分片下载** | `download/hls.rs` 使用有界并发窗口（如 4–8 并发）拉取 `.ts`/`.m4s` 分片，边下边校验解密并按序合入 | 单线程顺序逐片串行下载，白白放大几百次 RTT |
| **直写落盘与大缓冲** | 支持 Range 时预分配目标文件并按偏移直接写入（`BufWriter` 256 KiB），避免“先写大量临时文件再全量二次拷贝合并”造成的 2× 磁盘写放大 | 4 KiB 无缓冲逐块 `write()` 或把整个媒体文件 `fs::read()` 载入内存 |
| **aria2 RPC 批处理** | `yunx-downloadd/src/aria2.rs` 用 `system.multicall` 将批量 `tellStatus` / `getFiles` 合并为单次往返，并追踪 `followedBy` 磁力→BT 接力 | 循环内对 N 个任务串行发 2N 次 HTTP RPC |

### 3.2 数据库（SQLite）与 KV 存储

1. **SQLite 必配参数**：初始化连接时统一启用 `PRAGMA journal_mode = WAL`、`PRAGMA synchronous = NORMAL`、`PRAGMA busy_timeout = 5000`、`PRAGMA temp_store = MEMORY`，并为高频查询列（`status`、`created_at`、`gid`）维护索引。
2. **进度写盘节流**：下载进度在内存中实时更新，SQLite 仅按节流间隔（如 500ms–1s）或状态跃迁（启动/暂停/完成/失败）时批量落库；严禁每读取一个网络分片就执行一次 `UPDATE`。
3. **KV 热路径零 `stat()`**：`yunx-core/src/kv.rs` 采用 `OnceLock<RwLock<HashMap<...>>>` 缓存命名存储实例，读路径直接命中内存；仅在缓存未命中首开时才做磁盘读取和旧 Java `prefs.xml` 懒探测；写路径统一原子写临时文件再 `rename`。

### 3.3 桌面端 CPUI 0.4.3 渲染性能（纯 CPU 光栅化特化）

CPUI 没有任何 WebView/GPU 进程包袱，但也意味着**每一帧布局和绘制都直接消耗主线程 CPU**，必须恪守 4 条规则：

1. **UI 主线程零阻塞**：`render()` 中严禁网络请求、SQLite 查询、目录扫描、大 JSON 解析或子进程探测；全部放进 `UiBus` 异步执行，通过 `AppMsg` 回传。
2. **派生数据按版本号缓存**：列表搜索过滤、分组计数、速度格式化、文件大小汇总等派生视图，随源数据变更递增版本号/置脏标志后重建一次，**绝不在每帧 `render()` 中反复 `to_lowercase()`、`clone()` 全量列表**。
3. **长列表必须虚拟化**：下载任务、网盘文件、书签/历史列表使用虚拟滚动（只布局与绘制可见窗口行），保证上万条记录依然 60fps 顺滑且内存恒定。
4. **后台自适应降频**：无活跃下载任务时自动拉长轮询间隔；窗口最小化/隐藏到托盘后暂停非必要界面刷新，确保常驻托盘待机 CPU 接近 0%。

### 3.4 远程 WebUI（Axum + Tera + HTMX）

1. **静态资产零开销缓存**：预编译 CSS/JS 嵌入二进制，响应附带强 `ETag` 与 `Cache-Control`，命中 `If-None-Match` 直接返回 `304 Not Modified`。
2. **HTMX 局部增量更新**：列表刷新只渲染轻量局部模板（`templates/partials/*.html`），配合 ETag/内容摘要在状态未变时跳过重绘，避免整页闪烁和多余流量。
3. **异步隔离**：路由处理器调用同步 `CoreClient` 或磁盘扫描时必须走 `tokio::task::spawn_blocking`，防止阻塞 HTTP 监听与并发上传/下载流。

### 3.5 外部进程与系统监控器生命周期

- **工具路径探测缓存**：`aria2-next`、`ffmpeg`、Chromium 路径探测结果缓存在进程内（仅当用户修改设置或显式刷新时失效），禁止定时刷新时反复遍历 `PATH` 和 `stat`。
- **CDP 宽限期与强制回收**：交互登录在扫码/二次确认场景保留短宽限期避免误判超时提前关窗，同时保证硬超时与取消时彻底回收浏览器进程与临时 profile 目录。
- **剪贴板与防休眠轻量防抖**：按内容哈希去重（仅当内容真正变化时才跑链接识别），无活跃下载时立即释放系统防休眠锁。

### 3.6 二进制体积与编译速度

- **Release 瘦身配置（已固化于根 `Cargo.toml`）**：
  ```toml
  [profile.release]
  opt-level = "s"
  lto = "thin"
  codegen-units = 8
  strip = "symbols"
  ```
  配合链接器死代码裁剪（Linux `-Wl,--gc-sections`、macOS `-Wl,-dead_strip`）。
- **最小特性原则**：引入新 crate 时默认检查其 `default-features`，关闭不用的编解码、TLS 后端或宏特性（例如 `image` 仅开 `jpeg,png,webp`，`reqwest` 仅开 `rustls-tls` + 必需特性）。
- **编译隔离红线**：保持依赖图扁平、高变更频率的壳层（`yunx-app`、`yunx-web`）位于 DAG 顶层，避免改 UI 文案牵连重编底层核心。

---

## 四、Crate 拆分与模块边界架构

### 4.1 当前 9-Crate 分层架构与依赖 DAG

```mermaid
flowchart TD
    subgraph L3["L3 产品壳层（按运行形态与图形依赖隔离）"]
        APP["yunx-app (bin: yunx) — CPUI 桌面端 / 内置 WebUI / serve"]
        WEB["yunx-web (lib + bin: yunx-web) — 纯无头 Axum+Tera+HTMX 服务端"]
        CLI["yunx-cli (bin: yunx-cli) — 轻量化本机 CDP 远程登录与冒烟工具"]
    end

    subgraph L2["L2 宿主运行时适配层"]
        HOST["yunx-host — 代理 / 工具探测 / 扩展桥 / 预览代理 / 剪贴板 / 原版导入"]
    end

    subgraph L1["L1 领域核心层"]
        CORE["yunx-core — 10 网盘 / 7 视频 / 分片·HLS·DASH 下载 / SQLite·KV·安全"]
    end

    subgraph L0["L0 独立协议与能力底座（零内部依赖）"]
        BPCS["yunx-baidupcs — BaiduPCS-Rust 防风控协议子集"]
        CDP["yunx-cdp — 系统 Chromium CDP 交互与无头抓取"]
        DLD["yunx-downloadd — aria2-next RPC / 原生 FTP·FTPS / 专链解码"]
        PLUG["yunx-pluginsys — QuickJS UserScript 沙箱"]
    end

    APP --> WEB
    APP --> HOST
    APP --> CORE
    APP --> CDP
    APP --> DLD
    APP --> PLUG

    WEB --> HOST
    WEB --> CORE
    WEB --> CDP
    WEB --> DLD
    WEB --> PLUG

    CLI --> CORE
    CLI --> CDP
    CLI --> DLD
    CLI --> PLUG

    HOST --> CORE
    HOST --> CDP
    CORE --> BPCS
```

### 4.2 什么时候该拆 Crate，什么时候不该拆（5 条架构铁律）

1. **按「产品形态与重依赖边界」拆分（第一优先级）**：
   - `yunx-web` 面向 NAS / VPS / Docker，**严禁引入任何 `cpui` / 窗口 / 图形依赖**；
   - `yunx-cli` 面向普通用户从 WebUI 下载到本机做远程登录，**严禁引入 `axum` / `tera` / `cpui` 等服务端或图形依赖**，保持体积小、依赖极简。
2. **按「第三方上游 / 许可证 / 构建期补丁边界」拆分**：
   - 如 `yunx-baidupcs` 独立承接 `vendor/BaiduPCS-Rust`（Apache-2.0），隔离其 `edition = "2021"`、依赖裁剪（剔除上游冲突的 `rusqlite 0.31`）与构建期补丁，主核心只消费其干净 API。
3. **按「独立状态机与外部引擎」拆分**：
   - 如 `yunx-downloadd` 独立管理普通下载任务库、`aria2-next` 子进程生命周期与原生 FTP/FTPS，不反向依赖 `yunx-core`，仅通过极窄的 `Hooks` 回调获取少量配置。
4. **单向无环 + 依赖反转（Dependency Inversion）**：
   - 下层 crate 绝不反向依赖上层。例如 `yunx-core` 在抖音/迅雷等场景需要无头浏览器，但不直接依赖 `yunx-cdp`——而是暴露回调注册点 `register_headless_web_handler`，由 `yunx-app` / `yunx-web` / `yunx-cli` 在启动时注入 `yunx-cdp` 实现。
5. **警惕过度碎片化（先拆 `mod`，满足 ≥2 个信号再拆 Crate）**：
   - 过度拆 crate 会带来孤儿规则受限、重复类型转换和跨 crate 重构成本。
   - **默认先在 crate 内按职责拆清晰的子模块**；仅当满足以下 **至少 2 条** 信号时再独立建 crate：
     - 被 ≥2 个不同产品二进制复用，且各自不需要它原本宿主 crate 的其他重依赖；
     - 引入独占的重外部依赖或不同的平台/编译条件（如 C 编译、FFI、特定 edition）；
     - 独立迭代频率与周围代码差异极大，明显拖慢增量编译；
     - 拥有自洽的数据模型与清晰的公开契约，适合独立 `cargo test -p <crate>` 回归。

### 4.3 当前代码库热点重构路线图（按优先级）

当前工作区约 6.1 万行 Rust，以下 4 个高密度大文件已达到优先拆分阈值，后续迭代涉及这些文件时应顺手按此蓝图渐进拆解（不要一次性大爆改）：

| 当前热点文件 | 现状行数 | 推荐演进拆分方案 | 收益 |
| --- | ---: | --- | --- |
| `crates/yunx-core/src/download/mod.rs` | ~5,086 | 第一步拆内部子模块：`scheduler.rs`（队列与并发）、`chunk.rs`（分片与抢占）、`mirror.rs`（多源淘汰）、`direct_write.rs`（断点续传直写）、`probe.rs`（HEAD/Range 探测）；第二步视演进把 `dash_muxer` / `ffmpeg_muxer` / `hls` / `motion_photo` 抽为独立 **`yunx-media`** crate | 降低单文件认知负担，媒体合轨与网络调度可独立单测与编译 |
| `crates/yunx-app/src/app.rs` | ~3,821 | 拆分为 `state.rs`（纯数据结构与派生缓存）、`reducer.rs`（`handle_msg` 状态迁移）、`actions/{downloads,drive,resolve,video,settings,accounts}.rs`（后台命令发起） | 彻底分离状态、消息归约与异步调用，AI/人类改单页无需通读 4 千行 |
| `crates/yunx-web/src/routes.rs` | ~3,309 | 拆分为 `routes/{mod,auth,downloads,drive,resolve,video,settings,cli_bridge}.rs` + `view_models.rs` | 每个 WebUI 页面路由自包含，便于对齐桌面端功能与写局部集成测试 |
| `crates/yunx-core` 契约层 | `types.rs` + `engine.rs` (~2,023) | 将稳定共享的 DTO/Enum/Error 契约逐步收敛至清晰的公共协议模块（远期可抽 `yunx-proto`），将 `engine.rs` 按域拆为 `commands/{cloud,video,download,account,settings}.rs` | 改单个网盘实现不再触发上层壳层大面积重编译 |

### 4.4 Workspace 依赖治理红线

- **版本统一托管**：公共依赖必须在根 `Cargo.toml` 的 `[workspace.dependencies]` 统一声明版本，子 crate 使用 `{ workspace = true }`，严禁多版本 `libsqlite3-sys`、`reqwest`、`rustls` 共存。
- **TLS 与原生库禁令**：全工作区严禁引入 `openssl-sys`、`native-tls`、`libloading`、WebView/GTK 硬依赖；必须保持 100% `rustls` + `ring` + 单一 `rusqlite (bundled)`。
- **6 平台交叉编译准入**：新增任何带 C/C++ `build.rs` 或平台 API 的依赖前，必须确认其可在 Linux（x86_64 / ARM64 / LoongArch64）、Windows（`x86_64-pc-windows-gnu` Zig 优先）、macOS（ARM64 / x86_64）全部无痛编译并通过 `audit_binary.py`。

---

## 五、产品设计与用户体验原则

> **产品定位**：YunX-Rs 致力于做一款**开箱即用、原生轻量、反馈诚实、本地桌面与远程 NAS 一致顺手**的多网盘与全协议下载工作台——既没有 Electron/WebView 的臃肿白屏，也没有极客命令行工具的配置门槛。

### 5.1 开箱即用，零前置折腾（Zero-Config First）

- **依赖自包含**：发布包内置 `aria2-next`，桌面端与 WebUI 启动时自动探测同级内置与系统工具（`aria2-next`、`ffmpeg`、Chromium/Chrome/Edge），在设置页通过**已识别状态徽章 + 自动回填路径**让用户一眼安心（且带非覆盖保护，用户正在手动编辑时不冲掉输入）。
- **无痛迁移**：桌面端首次启动自动检测原版 `~/.yunx-desktop` 数据并弹窗提供**只读导入**，绝不修改或删除用户原版数据；老用户零学习成本无缝过渡。
- **合理默认策略**：默认并发数、重试策略、防风控百度引擎（`BaiduPCS-Rust`）、默认下载目录均应直接满足 90% 用户日常使用，不逼用户先调 20 个开关才能下第一个文件。

### 5.2 统一智能入口，屏蔽底层技术复杂性

- **一个入口通吃全协议**：用户粘贴分享链接、口令、视频页、磁力、BT、`ed2k://`、`ftp/ftps://`、`thunder/flashget/qqdl://` 或直链，系统自动解码、识别来源并分发至最合适的引擎。
- **底层切换对用户透明**：例如 `aria2-next` 不支持 `ftps://` 时，静默路由到 Rust 原生 FTPS 引擎并继续展示在同一张任务表里；百度开启多 CDN 镜像失败自动回退——**把复杂度消化在引擎里，不要把底层技术局限直接报错甩给用户**。

### 5.3 效率优先、贴合桌面肌肉记忆

- **高频动作触手可及**：
  - 支持键盘快捷交互：`Esc` 在无弹窗时一键隐藏到托盘（有弹窗时先关弹窗）、`Enter` 快速提交解析/搜索；
  - 列表支持实时过滤、状态分栏（全部 / 下载中 / 已完成 / 失败）、批量勾选与批量操作（暂停/恢复/删除/转存下载）；
  - 下载完成后一步直达：打开文件、打开所在目录、复制链接、失败一键重试。
- **剪贴板与浏览器扩展克制配合**：识别到链接给轻量提示或确认卡片，不暴力抢焦点、不对同一剪贴板内容重复打扰。

### 5.4 诚实、可操作的状态与错误反馈

- **拒绝“假死”与“天书报错”**：
  - 任何超过 150ms 的操作（解析、转存、查询配额、导入、测速）必须有明确的进行中状态；
  - 面向用户的错误文案遵循 **「发生了什么 + 为什么 + 下一步怎么解决」** 三段式：
    - 差：`Err(ApiError { errno: -6 })`
    - 好：`百度网盘登录态已失效（errno=-6），请点击「重新登录」刷新账号凭证后重试。`
- **破坏性操作防呆**：删除云盘文件、清空历史、覆盖同名文件、切换加密档位必须清晰提示影响范围，宁可多一步确认也绝不静默丢数据。

### 5.5 桌面端 CPUI 与远程 WebUI「能力对等、形态扬长」

| 维度 | 桌面原生 `yunx`（CPUI 0.4.3） | 远程无头 `yunx-web` + `yunx-cli` |
| --- | --- | --- |
| **共同核心契约** | 同一个 `yunx-core` + `yunx-downloadd` + `yunx-pluginsys`，网盘浏览/转存/下载、视频解析、普通下载控制、设置项语义完全一致 | 同左，确保 WebUI 不是功能残缺的附属品 |
| **形态专属优势** | 托盘常驻、系统通知、`Esc` 隐藏、本机直接打开文件夹、一键拉起系统浏览器 CDP 登录、原版数据引导导入 | 零前端构建/零外网 CDN 离线可用、移动端/浏览器响应式布局、`download-root` 目录沙箱防越权、内置 `yunx-cli` 下载与 5 分钟一次性 Token 远程登录闭环 |
| **UI 视觉规范** | 侧边栏 + 吸顶头 + 滚动主体；统一 Theme Token（浅/深/跟随系统 + 6 强调色）；空状态带引导动作；空徽章不渲染（参考 `~/.agents/skills/cpui-ui-design`） | 预编译离线 DaisyUI 风格清晰克制；HTMX 局部无刷新更新；操作反馈 Toast 与加载态一致 |

### 5.6 默认安全与保号优先

- **凭证安全**：所有账号凭证经 `credential.key`（AES-256-GCM）加密存储；CLI 导出文件强制 `0600` 权限；所有日志、错误堆栈与诊断导出包严格脱敏 `Cookie` / `BDUSS` / `STOKEN` / `Authorization` / 密码。
- **远程服务默认安全**：`yunx-web` 监听非回环地址且未显式配置密码时自动生成强随机密码；所有下载/浏览写入路径经 `path_guard` 严格限定在 `download-root` 内，严防路径穿越。
- **网盘防风控优先**：将“稳用、不封号”视为最高优先级产品指标——百度默认采用 `BaiduPCS-Rust` 防风控协议栈（签名、预热、退避、分块删除、多源健康筛选），同时保留原版引擎一键回退作为逃生通道。

---

## 六、交付与验收清单（Definition of Done）

任何新特性、上游同步、性能优化或重构在合并到 `main` 前，必须通过以下完整验收：

```bash
# 1. 全工作区编译与零警告检查
cargo clippy --workspace --all-targets

# 2. 全量单元测试与集成测试（全程临时目录隔离，不碰宿主 ~/.yunx-wails）
cargo test --workspace

# 3. 无界面端到端冒烟自检
cargo run -p yunx-cli -- smoke

# 4. 依赖红线审计（零 OpenSSL/native-tls、零 libloading、单版本 libsqlite3-sys）
cargo tree --workspace | grep -iE "openssl-sys|native-tls|libloading" && exit 1 || echo "OK: deps clean"
cargo tree --workspace -i libsqlite3-sys

# 5. 子仓库干净检查（upstream/ 与 vendor/ 均不允许残留脏修改）
git -C upstream/YunX-Desktop status --short
git -C vendor/BaiduPCS-Rust status --short

# 6. 发布或跨平台验证时：执行目标平台交叉编译与 ABI 便携性审计
python3 ~/.agents/skills/rust-cross-compile/scripts/audit_binary.py auto <artifact>
```

此外，涉及界面或交互变更时：
- **桌面端（CPUI）**：校验亮/暗主题、关键交互流与空状态/异常态，确保无布局溢出与空徽章残留；
- **WebUI**：校验对应 Axum 路由集成测试（`crates/yunx-web/tests/routing.rs`）、鉴权与 `path_guard` 边界。
