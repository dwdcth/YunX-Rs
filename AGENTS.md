# YunX-Rs 全局开发与协作准则（AGENTS.md）

本仓库是 [YunX-Desktop](https://github.com/tidain/YunX-Desktop) 的 **100% 纯 Rust 原生跨平台重构版**（`yunx` CPUI 桌面端 + `yunx-web` 独立无头 WebUI + `yunx-cli` 远程登录/冒烟工具）。

开始任何上游同步、功能开发、架构重构、性能优化、界面调整或跨平台打包发布前，请先阅读完整工程与产品手册：
- **全局指导手册**：[docs/ENGINEERING_GUIDE.md](docs/ENGINEERING_GUIDE.md)
- **多平台交叉编译与打包指南**：[docs/PACKAGING.md](docs/PACKAGING.md)
- **BaiduPCS-Rust 子仓库与补丁规范**：[docs/baidupcs-rust-vendor.md](docs/baidupcs-rust-vendor.md)

## 不可违背的工程红线

1. **双子仓库严格只读**：`upstream/YunX-Desktop` 与 `vendor/BaiduPCS-Rust` 工作树必须保持 100% 干净。对 `BaiduPCS-Rust` 的任何改动一律维护在 `patches/baidupcs-rust/*.patch` 并更新 `docs/baidupcs-rust-vendor.md`。
2. **拒绝 1:1 机械翻译 Kotlin**：从 `upstream/YunX-Desktop` 同步变更时，先按四类分诊（A 协议/兼容必对齐、B 内部逻辑用 Rust 惯用法重写、C UI 需求按桌面+WebUI 双端重构、D 跳过 JVM/JCEF/Gopeed 技术债）。优先使用强类型 `enum` 状态机、结构化 `Result<T, DomainError>`、RAII `Drop`、依赖注入与无界线程禁令。
3. **依赖与跨平台红线**：
   - 严禁引入 `openssl-sys`、`native-tls`、`libloading`、WebView/GTK 硬依赖；全链路坚持 `rustls` + `ring` + 单版本 `rusqlite (bundled)`。
   - `yunx-web` 严禁依赖任何图形/CPUI 库；`yunx-cli` 严禁依赖 Web 服务端或图形库。
   - 所有子进程调用在 Windows 下必须加 `CREATE_NO_WINDOW`。
   - 交叉编译遵循 Zig-First 原则，构建产物必须通过 `audit_binary.py` ABI 审计。
4. **性能与数据安全红线**：
   - CPUI `render()` 主线程零 I/O / 零阻塞，长列表虚拟化，派生数据按版本缓存；WebUI 同步调用走 `spawn_blocking`。
   - SQLite 使用 WAL + 节流落库；KV 热路径零 `stat()`；大文件下载与媒体合轨流式处理，禁止整文件读入内存。
   - 保持与原版 `~/.yunx-desktop` 的只读导入兼容性及 SQLite 幂等升级；测试必须隔离在临时目录，严禁触碰真实 `~/.yunx-wails` 或 `~/.yunx-desktop`；日志与报错严禁泄露 Cookie / Token / BDUSS。
5. **双端一致与交付关口**：
   - 新增核心设置项或网盘/下载能力时，核查桌面端 `yunx-app` 与远程 `yunx-web` 键名与交互一致性。
   - 提交前必须通过：`cargo test --workspace`、`cargo run -p yunx-cli -- smoke`、依赖红线审计及子仓库干净检查。
