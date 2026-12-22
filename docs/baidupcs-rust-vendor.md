# BaiduPCS-Rust Vendor 集成与补丁说明

本文档记录 YunX-Rs 将上游开源项目 [komorebiCarry/BaiduPCS-Rust](https://github.com/komorebiCarry/BaiduPCS-Rust)（Apache-2.0）作为**默认百度网盘引擎**引入时的选型结论、Git 子仓库管理策略、裁剪范围、补丁明细与后续升级流程。

---

## 1. 背景与双引擎策略

YunX 原版内置百度实现直接调用无签名 `locatedownload`（缺失 `LocateSign`、`devuid`/`cuid`、Web 会话预热与风控退避）以及单批删除，高频解析/下载时较易触发百度网盘风控或限速。

`BaiduPCS-Rust` 的协议核心具备完整的防风控机制：

- **`LocateSign` 签名链**：`SHA1(SHA1(BDUSS) + uid + "ebrcUYiuxaZv2XGu7KIYKxUrqfnOfpDF" + time + devuid)` + `devuid`/`cuid` + 匹配的 Android PCS `User-Agent` + `BDUSS` Cookie；
- **坏节点规避与临时风控重试**：自动跳过 `nb.cache` 节点；命中 `errno=8002` / `9019` 时按 `3s → 8s → 20s`（±20% 随机抖动）指数退避重试；
- **完整 Web 会话预热与 Cookie Jar**：自动维护 `BDUSS`、`STOKEN`、`PTOKEN`、`BAIDUID`、`PASSID`、`PANPSC`、`csrfToken`、`bdstoken`；
- **分块删除防风控**：大目录删除命中 `errno=132` 时自动切换为每批 ≤100 项、带随机抖动间隔的分块删除；
- **个人版 + 企业版（apaas）双分享体系**：同时支持 `pan.baidu.com/s/...` 与 `pan.baidu.com/apaas/share?surl=...`。

YunX-Rs 在设置中提供 **百度网盘引擎** 切换开关（KV 键 `baidu_engine` / API 字段 `baiduEngine`）：

| 取值 | 说明 | 状态 |
| --- | --- | --- |
| `baidupcs` | **BaiduPCS-Rust**（防风控协议核心，含 LocateSign、预热与分块删除） | **默认** |
| `yunx` | **YunX 原生内置**（保留原版实现作为随时可切回的兜底方案） | 可选回退 |

---

## 2. 为何不能直接用 Cargo 依赖引入，而采用 Git Submodule + 裁剪包装 Crate

经排查上游 `vendor/BaiduPCS-Rust/backend/Cargo.toml`（commit `2cab696`），无法直接通过 `path = "vendor/BaiduPCS-Rust/backend"` 作为普通 Cargo 库依赖引入，原因有二：

1. **硬性原生库链接冲突**：上游 `backend/Cargo.toml` 依赖 `rusqlite = "0.31" (bundled)`，与本工作区 `rusqlite = "0.32" (bundled)` 共享 `links = "sqlite3"`，Cargo 在同一依赖图中严禁同时链接两个主版本的 `libsqlite3-sys`。
2. **携带大量服务端专属重依赖**：上游 crate 同时打包了完整 Web 服务与备份守护进程依赖（`axum 0.7`、`reqwest 0.11`、`totp-rs`、`argon2`、`sysinfo`、`notify`、`zip`、`image 0.24`、`jsonwebtoken`、`governor`、`tokio-tungstenite` 等），而客户端协议核心仅需纯 Rust HTTP/加密原语。

因此采用 **Git Submodule + 薄包装 Crate + 构建期纯 Rust 打补丁** 架构：

- **上游子仓库**：`vendor/BaiduPCS-Rust`（`https://github.com/komorebiCarry/BaiduPCS-Rust.git`），固定跟踪上游 commit，**子仓库工作树保持 100% 干净，永不直接改脏 submodule**。
- **包装 Crate**：`crates/yunx-baidupcs`（`edition = "2021"`），仅引入工作区共用的 `reqwest 0.12 (rustls-tls)`、`tokio`、`serde`、`sha1`、`chrono`、`regex`、`url` 及少量轻量纯 Rust crate（`anyhow`、`async-trait`、`md5`、`rand 0.8`、`tracing`、`urlencoding`），**零 `rusqlite`、零 `openssl-sys`、零 `native-tls`**。
- **构建期物化与补丁**：`crates/yunx-baidupcs/build.rs` 在编译期将裁剪后的协议源文件复制到 `OUT_DIR/vendor_src/`，并按字典序严格应用 `patches/baidupcs-rust/*.patch`（内置纯 Rust unified diff 应用器，Linux / macOS / Windows 交叉编译均不依赖系统 `patch` 命令），随后生成 `OUT_DIR/vendor_mods.rs` 供 `src/lib.rs` 挂载。

---

## 3. 上游基线与裁剪文件清单

- **上游仓库**：`https://github.com/komorebiCarry/BaiduPCS-Rust.git`
- **当前锁定提交**：`2cab696`（`Merge pull request #202 from komorebiCarry/dev`）
- **许可证**：Apache-2.0（保留在 `vendor/BaiduPCS-Rust/LICENSE` 与 `crates/yunx-baidupcs/Cargo.toml`）

`crates/yunx-baidupcs/build.rs` 仅抽取以下纯协议核心文件（位于 `vendor/BaiduPCS-Rust/backend/src/` 下）：

| 模块 | 文件 | 作用 |
| --- | --- | --- |
| `sign` | `sign/{mod,devuid,locate,share_sign}.rs` | `DevUID`、`LocateSign`、`share_surl_info_sign` 签名算法 |
| `auth` | `auth/{constants,types,cookie_login}.rs` | 百度接口常量、`UserAuth`、Cookie 字符串解析与 `uid` 拉取 |
| `common` | `common/{proxy,retry}.rs` | HTTP/SOCKS5 代理配置、`errno=8002/9019` 风控指数退避重试 |
| `transfer` | `transfer/types.rs` | 分享链接/页面/文件列表/转存结果数据结构（含 `ShareKind::Personal / Apaas`） |
| `netdisk` | `netdisk/{client,types,share_expire,cloud_dl}.rs` | `NetdiskClient` 核心实现（预热、列表、Locate 下载、分块删除、重命名/移动/分享） |
| `netdisk::share` | `netdisk/share/{mod,common,personal,apaas}.rs` | 个人版 + 企业版（apaas）分享解析、验密、列目录与转存 |
| 测试夹具 | `netdisk/testdata/share_record_page1.json` | 上游 `netdisk/client.rs` 内置单测所需夹具 |

> 注：`common::proxy_fallback` 在 `crates/yunx-baidupcs` 中由轻量空实现 shim 替代，避免引入上游服务端专用的 `tokio-util` 取消令牌与后台探测任务。

---

## 4. 补丁文件与改动明细

所有对上游源码的改动**统一存放在 `patches/baidupcs-rust/` 目录**，严格遵循标准 `git diff` unified diff 格式（既可被 `build.rs` 自动应用，也可用 `git -C vendor/BaiduPCS-Rust apply --check` 直接校验）。

### `patches/baidupcs-rust/0001-yunx-adaptations.patch`

| 目标文件（相对 `vendor/BaiduPCS-Rust/`） | 改动内容 | 原因 |
| --- | --- | --- |
| `backend/src/common/proxy.rs` | 为 `ProxyConfig` 新增 `#[serde(default)] pub ignore_ssl: bool` 与 `#[serde(default)] pub no_proxy: bool`；在 `apply_to_builder()` 中按需调用 `danger_accept_invalid_certs(true)` 与 `no_proxy()`。 | 让 `NetdiskClient`、临时客户端与 `CookieLoginAuth` 完整同步 YunX 的「忽略 SSL/TLS 证书错误」及「直连模式不受环境变量代理劫持」策略，不破坏任何上游方法签名。 |
| `backend/src/netdisk/client.rs` | 在 `NetdiskClient` 上新增 4 个只读/查询辅助方法：`mobile_user_agent(&self)`、`web_user_agent(&self)`、`default_mobile_ua()`、`get_quota(&self) -> Result<(u64, u64)>`。 | 1) 让 YunX 分片下载器获取与 `LocateSign` 严格一致的移动端 UA，避免签名与下载阶段 UA 不匹配触发风控；2) 直接通过已预热的 Cookie Jar 查询 `/api/quota` 用于转存空间预检与我的网盘容量显示。 |
| `backend/src/sign/devuid.rs` | 将文档测试中的 `use baidu_netdisk_rust::...` 改为 `use yunx_baidupcs::...`。 | 让 `cargo test --workspace` 的 doctest 直接通过。 |
| `backend/src/sign/share_sign.rs` | 将文档测试中的 `use baidu_netdisk_rust::...` 改为 `use yunx_baidupcs::...`。 | 同上。 |

---

## 5. 上游升级与验证流程

未来需要同步上游 `BaiduPCS-Rust` 新提交时，请按以下步骤操作：

```bash
# 1. 拉取并检出目标上游提交
git -C vendor/BaiduPCS-Rust fetch origin
git -C vendor/BaiduPCS-Rust checkout <new-commit-or-tag>

# 2. 校验现有补丁能否干净应用（若冲突，按新代码更新 patches/baidupcs-rust/*.patch 并同步更新本文档）
git -C vendor/BaiduPCS-Rust apply --check ../../patches/baidupcs-rust/*.patch

# 3. 确认子仓库工作树保持干净
git -C vendor/BaiduPCS-Rust status --short

# 4. 编译并运行全部单元/属性/文档测试 + 依赖红线审计
cargo test -p yunx-baidupcs
cargo test -p yunx-core
cargo tree --workspace | grep -iE "openssl-sys|native-tls" || echo "OK: pure rustls"
```

首次克隆本仓库的开发者只需：

```bash
git clone --recurse-submodules https://github.com/dwdcth/YunX-Rs.git
cargo build --workspace
```
