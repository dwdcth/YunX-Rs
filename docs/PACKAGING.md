# YunX-Rs 多平台交叉编译与打包发布指南

> 本文档说明如何在**单台 Linux 宿主机**上遵循 **Zig-First** 原则，离线交叉编译 YunX-Rs 全部 6 个目标平台（共 18 个主程序 + 6 个内置 `aria2-next`）、执行 ABI 可移植性审计，并封装为 Linux `.tar.gz`、Windows `.zip` 与 macOS `.dmg` 安装包（不消耗 GitHub Actions CI 额度）。

---

## 一、发布矩阵与产物约定

每个平台的安装包均开箱自包含以下 4 个可执行文件（桌面端 `yunx` 与无头服务端 `yunx-web` 启动时自动优先发现同级内置 `aria2-next`，免手动配置）：

- `yunx`（`yunx.exe`）：CPUI 原生桌面客户端（亦支持 `yunx serve` 无头启动 WebUI）
- `yunx-web`（`yunx-web.exe`）：独立无头远程 WebUI 服务端（零图形依赖）
- `yunx-cli`（`yunx-cli.exe`）：本机 CDP 远程登录、凭证导出与冒烟自检工具（同时单独发布独立单文件）
- `aria2-next`（`aria2-next.exe`）：内置 `aria2-next v3.1.5` 下载内核

| 平台标签 | Rust Target Triple | 编译工具链 | ABI / 版本下限 | 安装包格式 | 内置 `aria2-next v3.1.5` 来源 |
| --- | --- | --- | --- | --- | --- |
| `linux-x86_64` | `x86_64-unknown-linux-gnu.2.35` | `cargo-zigbuild` + Zig | `GLIBC ≤ 2.35`（零 sysroot） | `.tar.gz` | 官方 Release |
| `linux-arm64` | `aarch64-unknown-linux-gnu.2.35` | `cargo-zigbuild` + Zig | `GLIBC ≤ 2.35`（零 sysroot） | `.tar.gz` | 官方 Release |
| `linux-loongarch64` | `loongarch64-unknown-linux-gnu.2.38` | `cargo-zigbuild` + Zig | `GLIBC ≤ 2.38`（新世界 LP64D，零 sysroot） | `.tar.gz` | 本地 Zig 编译（[脚本](../scripts/build-aria2-next-loong64.sh)） |
| `windows-x86_64` | `x86_64-pc-windows-gnu` | `cargo-zigbuild` + Zig | 零 MinGW 外部运行时 DLL | `.zip` | 官方 Release |
| `macos-arm64` | `aarch64-apple-darwin` | `cargo-zigbuild` + `MacOSX14.5.sdk` | macOS ≥ 13.0，带 `LC_CODE_SIGNATURE` | `.dmg`（HFS+ UDIF） | 官方 Release |
| `macos-x86_64` | `x86_64-apple-darwin` | `cargo-zigbuild` + `MacOSX14.5.sdk` | macOS ≥ 13.0 | `.dmg`（HFS+ UDIF） | 官方 Release |

最终在 `dist/` 产出 13 个文件：
- 6 个完整平台包：`yunx-<VER>-<platform>.{tar.gz,zip,dmg}`
- 6 个独立远程登录工具：`yunx-cli-<VER>-<platform>[.exe]`
- 1 个去重校验清单：`SHA256SUMS.txt`

---

## 二、宿主机环境与目录准备

### 2.1 必备工具与最低版本

```bash
# 1. Rust 交叉目标标准库
rustup target add \
  x86_64-unknown-linux-gnu \
  aarch64-unknown-linux-gnu \
  loongarch64-unknown-linux-gnu \
  x86_64-pc-windows-gnu \
  aarch64-apple-darwin \
  x86_64-apple-darwin

# 2. Zig（已验证 0.17.0，需 >= 0.16）与 cargo-zigbuild（必须 >= 0.25.1）
zig version
cargo install --locked --git https://github.com/rust-cross/cargo-zigbuild cargo-zigbuild --force
# 注意：探测版本请用 cargo-zigbuild --version 或 cargo install --list | grep cargo-zigbuild
# 不要在 set -e 脚本里跑 `cargo zigbuild --version`（clap 会拒收子命令前标志）
```

其他宿主辅助工具：
- `python3`（含 `Pillow`，配合 [make-macos-icns.py](../scripts/make-macos-icns.py) 从高分源图生成透明底、符合 macOS HIG 规范的 `1024×1024` 画布、`824×824` 主体 + 柔和阴影 `.icns`）
- `objdump`（GNU binutils，供 `audit_binary.py` 审计 ELF/PE）
- `7z`（校验生成的 `.dmg` HFS+ 文件系统权限与完整性）
- `xorriso` + `dmg`（`libdmg-hfsplus`，用于在 Linux 上无 macOS 机器直接生成压缩 HFS+ UDIF `.dmg`）
- `gh`（仅在明确需要上传 GitHub Release 时使用）

### 2.2 推荐缓存目录布局（避免占满 `/` 根分区）

6 平台交叉编译的 `target/` 与 macOS SDK 体积较大，强烈建议将缓存与构建产物目录放到大容量分区：

```bash
export CARGO_TARGET_DIR="/mnt/s790/cache/yunx-cross-target"   # 多平台构建目录
export SDK="/mnt/s790/cache/jiyi-cross/MacOSX14.5.sdk"        # Apple SDK（~1.5 GB 解压）
export ARIA_DIR="/mnt/s790/cache/yunx-aria2-next/v3.1.5"      # 6 平台 aria2-next 缓存
export DMG_TOOLS="/mnt/s790/cache/yunx-dmg-tools/bin"         # xorriso + dmg
export SKILL_DIR="$HOME/.agents/skills/rust-cross-compile"    # cross_build_rust.sh & audit_binary.py
```

- `MacOSX14.5.sdk` 若不存在，可由 `cross_build_rust.sh` 自动从 `joseluisq/macosx-sdks` `14.5` 下载并做 SHA-256 校验。
- Linux ARM64（Debian bookworm `.deb` 解包）与 LoongArch64（Debian trixie OCI 层解包）无 root sysroot 构建方法见 `~/.agents/skills/rust-cross-compile/SKILL.md`。

---

## 三、准备 6 平台内置 `aria2-next v3.1.5`

### 3.1 官方 5 平台下载与校验

从 `https://github.com/AnInsomniacy/aria2-next/releases/tag/v3.1.5` 下载以下 5 个二进制及 `aria2-next-3.1.5-checksums.sha256` 到 `$ARIA_DIR`：

- `aria2-next-3.1.5-linux-x86_64`
- `aria2-next-3.1.5-linux-aarch64`
- `aria2-next-3.1.5-windows-x86_64.exe`
- `aria2-next-3.1.5-macos-arm64`
- `aria2-next-3.1.5-macos-x86_64`

```bash
(cd "$ARIA_DIR" && sha256sum --ignore-missing -c aria2-next-3.1.5-checksums.sha256)
chmod +x "$ARIA_DIR"/aria2-next-3.1.5-{linux,macos}-*
```

### 3.2 龙芯 LoongArch64 版 `aria2-next` 本地交叉编译

官方未提供 LoongArch64 预编译版，直接运行仓库自带的 Zig 交叉编译脚本（零 sysroot、静态链接 Zig `libc++`、零 `libstdc++.so.6` 依赖，并自动审计 ELF 架构与 GLIBC 上限）：

```bash
# 仅预览构建计划
bash scripts/build-aria2-next-loong64.sh --dry-run

# 实际编译并输出到缓存目录
bash scripts/build-aria2-next-loong64.sh \
  --version v3.1.5 \
  --glibc 2.38 \
  --out "$ARIA_DIR/aria2-next-3.1.5-linux-loongarch64"
```

---

## 四、打包前质量关口（Pre-flight Check）

打包前必须先确认当前 `HEAD` 通过全部工程红线与测试（不可跳过）：

```bash
set -euo pipefail

# 1. 全量单元与集成测试（全程临时目录隔离）
cargo test --workspace

# 2. 无头端到端冒烟自检
cargo run -p yunx-cli -- smoke

# 3. 依赖红线审计（零 OpenSSL/native-tls、单版本 libsqlite3-sys、WebUI/CLI 零图形/libloading）
! cargo tree --workspace | grep -E "openssl-sys|native-tls"
test "$(cargo tree --workspace -i libsqlite3-sys 2>/dev/null | grep -c '^libsqlite3-sys')" -eq 1
! cargo tree -p yunx-web | grep -E "cpui|libloading"
! cargo tree -p yunx-cli | grep -E "axum|cpui|libloading"

# 4. 双只读子仓库干净度检查
test -z "$(git -C upstream/YunX-Desktop status --porcelain)"
test -z "$(git -C vendor/BaiduPCS-Rust status --porcelain)"
```

---

## 五、分平台交叉编译与 ABI 审计

> **重要铁律**：
> 1. **严禁导出全局 `RUSTFLAGS`**（会污染宿主 `build.rs` 与过程宏编译），所有平台链接参数必须使用目标作用域环境变量 `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`。
> 2. 本地工作站编译请配合 `nice -n 10 ionice -c 3` 与有限 `-j` 并发，避免卡死宿主桌面。
> 3. Workspace 根目录 [Cargo.toml](../Cargo.toml) 已配置 `[profile.release]` 瘦身参数（`opt-level = "s"`、`lto = "thin"`、`codegen-units = 8`、`strip = "symbols"`）。

### 5.1 高频场景：仅快速打 macOS ARM64 本地测试 `.dmg`

日常验证 macOS 修复时，只需编译 `aarch64-apple-darwin` 并本地打包（**不上传 GitHub Release**）：

```bash
set -euo pipefail

VER="v1.3.4-rust.1"
SDK="/mnt/s790/cache/jiyi-cross/MacOSX14.5.sdk"
export SDKROOT="$SDK"
export MACOSX_DEPLOYMENT_TARGET="13.0"
export CARGO_TARGET_DIR="/mnt/s790/cache/yunx-cross-target"
export CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS="-C link-arg=-F${SDK}/System/Library/Frameworks -C link-arg=-L${SDK}/usr/lib -C link-arg=-Wl,-dead_strip -C link-arg=-Wl,-dead_strip_dylibs"

# 1. Zig 交叉编译 3 个二进制
nice -n 10 ionice -c 3 cargo zigbuild --release -j 8 \
  --target aarch64-apple-darwin \
  --bin yunx --bin yunx-web --bin yunx-cli

# 2. ABI 审计（校验 Mach-O64 arm64、LC_CODE_SIGNATURE=yes 及仅系统 dylib）
AUDIT="$HOME/.agents/skills/rust-cross-compile/scripts/audit_binary.py"
OUT_DIR="$CARGO_TARGET_DIR/aarch64-apple-darwin/release"
for b in yunx yunx-web yunx-cli; do
  python3 "$AUDIT" macos "$OUT_DIR/$b" --arch arm64
done
```

随后按第六章 [6.3 macOS `.dmg` 打包](#63-macos-hfs-udif-dmg-打包) 即可产出 `dist/yunx-${VER}-macos-arm64.dmg`。

### 5.2 全量 6 平台交叉编译与审计

#### 1) Linux 3 架构（x86_64 / ARM64 / LoongArch64）

```bash
set -euo pipefail
SKILL_DIR="$HOME/.agents/skills/rust-cross-compile"
export CARGO_TARGET_DIR="/mnt/s790/cache/yunx-cross-target"

# Linux x86_64 (GLIBC <= 2.35)
bash "$SKILL_DIR/scripts/cross_build_rust.sh" \
  --manifest-path ./Cargo.toml --targets linux --linux-glibc 2.35 --size-opt --cpus 6 -j 6
for b in yunx yunx-web yunx-cli; do
  python3 "$SKILL_DIR/scripts/audit_binary.py" linux "$CARGO_TARGET_DIR/x86_64-unknown-linux-gnu/release/$b" --max-glibc 2.35 --arch x86_64
done

# Linux ARM64 (GLIBC <= 2.36)
bash "$SKILL_DIR/scripts/cross_build_rust.sh" \
  --manifest-path ./Cargo.toml --targets linux-arm64 \
  --sysroot /mnt/s790/cache/rumi-cross/sysroot-arm64 --linux-glibc 2.36 --size-opt --cpus 6 -j 6
for b in yunx yunx-web yunx-cli; do
  python3 "$SKILL_DIR/scripts/audit_binary.py" linux "$CARGO_TARGET_DIR/aarch64-unknown-linux-gnu/release/$b" --max-glibc 2.36 --arch aarch64
done

# Linux LoongArch64 (GLIBC <= 2.38, 新世界 LP64D)
bash "$SKILL_DIR/scripts/cross_build_rust.sh" \
  --manifest-path ./Cargo.toml --targets loongarch64 \
  --sysroot /mnt/s790/cache/rumi-cross/sysroot-loong64 --linux-glibc 2.38 --size-opt --cpus 6 -j 6
for b in yunx yunx-web yunx-cli; do
  python3 "$SKILL_DIR/scripts/audit_binary.py" linux "$CARGO_TARGET_DIR/loongarch64-unknown-linux-gnu/release/$b" --max-glibc 2.38 --arch loongarch64
done
```

> 若仅需单条原始命令编译 Linux x86_64：
> `cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.35 --bin yunx --bin yunx-web --bin yunx-cli`

#### 2) Windows x86_64（Zig GNU，零 MinGW 运行时 DLL）

YunX-Rs 无预编译 MSVC C++ `.lib` 依赖，**默认且始终优先走 `x86_64-pc-windows-gnu`（Zig）**，无需下载 MSVC SDK，产物仅链接标准 Windows 系统 DLL：

```bash
set -euo pipefail
AUDIT="$HOME/.agents/skills/rust-cross-compile/scripts/audit_binary.py"
export CARGO_TARGET_DIR="/mnt/s790/cache/yunx-cross-target"

nice -n 10 ionice -c 3 cargo zigbuild --release -j 8 \
  --target x86_64-pc-windows-gnu \
  --bin yunx --bin yunx-web --bin yunx-cli

for b in yunx.exe yunx-web.exe yunx-cli.exe; do
  python3 "$AUDIT" windows "$CARGO_TARGET_DIR/x86_64-pc-windows-gnu/release/$b"
done
```

#### 3) macOS ARM64 & x86_64

```bash
set -euo pipefail
AUDIT="$HOME/.agents/skills/rust-cross-compile/scripts/audit_binary.py"
SDK="/mnt/s790/cache/jiyi-cross/MacOSX14.5.sdk"
export SDKROOT="$SDK"
export MACOSX_DEPLOYMENT_TARGET="13.0"
export CARGO_TARGET_DIR="/mnt/s790/cache/yunx-cross-target"

# macOS ARM64 (Apple Silicon)
CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS="-C link-arg=-F${SDK}/System/Library/Frameworks -C link-arg=-L${SDK}/usr/lib -C link-arg=-Wl,-dead_strip -C link-arg=-Wl,-dead_strip_dylibs" \
  nice -n 10 ionice -c 3 cargo zigbuild --release -j 8 \
  --target aarch64-apple-darwin --bin yunx --bin yunx-web --bin yunx-cli
for b in yunx yunx-web yunx-cli; do
  python3 "$AUDIT" macos "$CARGO_TARGET_DIR/aarch64-apple-darwin/release/$b" --arch arm64
done

# macOS x86_64 (Intel)
CARGO_TARGET_X86_64_APPLE_DARWIN_RUSTFLAGS="-C link-arg=-F${SDK}/System/Library/Frameworks -C link-arg=-L${SDK}/usr/lib -C link-arg=-Wl,-dead_strip -C link-arg=-Wl,-dead_strip_dylibs" \
  nice -n 10 ionice -c 3 cargo zigbuild --release -j 8 \
  --target x86_64-apple-darwin --bin yunx --bin yunx-web --bin yunx-cli
for b in yunx yunx-web yunx-cli; do
  python3 "$AUDIT" macos "$CARGO_TARGET_DIR/x86_64-apple-darwin/release/$b" --arch x86_64
done
```

### 5.3 ABI 审计通过标准

| 平台 | `audit_binary.py` 校验项 |
| --- | --- |
| **Linux (ELF)** | 校验 `e_machine` 与 `--arch` 一致；扫描 `objdump -T`，所有 `GLIBC_*` 符号不超过 `--max-glibc` |
| **Windows (PE64)** | 校验 PE 头；扫描 `objdump -p` 导入表，严禁出现 `libwinpthread`、`libgcc`、`libstdc++`、`msys-` |
| **macOS (Mach-O64)** | 校验 `cputype`；`arm64` **必须**含 `LC_CODE_SIGNATURE`（否则 Apple Silicon 会被 `SIGKILL`）；**严禁重复 `LC_LOAD_DYLIB`**（否则现代 macOS 启动即 `dyld` abort）；所有 `LC_LOAD_DYLIB` 仅允许系统路径 `/System/Library/Frameworks/`、`/usr/lib/`、`@rpath/`、`@loader_path/` |

---

## 六、封装各平台安装包与完整性校验

以下脚本将 6 平台编译产物与内置 `aria2-next v3.1.5` 封装到 `dist/`，并自动完成 `.dmg` 校验、去重 `SHA256SUMS.txt` 与解压冒烟检查。

### 6.1 公共资产生成（`AppIcon.icns`、`Info.plist`、`README.txt`）

```bash
# 如需从上游高分源图重新生成全平台共用的透明底托盘/窗口/Linux 桌面图标（已提交在仓库中）：
python3 scripts/make-macos-icns.py --appicon-png crates/yunx-app/assets/appicon.png --size 128

# 优先从 upstream/YunX-Desktop/.../icon.png (748x748) 生成透明底、符合 macOS HIG 规范的 AppIcon.icns
# （自动抠除纯白背景与丝带镂空、边缘去白边、1024 画布 + 824 主体 + 柔和阴影；若需白底可加 --keep-bg）
python3 scripts/make-macos-icns.py "$STAGE/AppIcon.icns"
```

`YunX.app/Contents/Info.plist` 关键要求：
- `CFBundleExecutable` 必须为 `yunx`
- `LSMinimumSystemVersion` 与 `MACOSX_DEPLOYMENT_TARGET` 保持一致（`13.0`）
- `NSHighResolutionCapable` 为 `<true/>`
- **禁止设置 `LSUIElement=true`**（否则 `.app` 变为后台代理，可能影响原生窗口与子进程 `ffplay` SDL2 窗口弹出）

### 6.2 完整 6 平台一键封装脚本

```bash
set -euo pipefail

VER="v1.3.4-rust.1"
TARGET_DIR="/mnt/s790/cache/yunx-cross-target"
ARIA_DIR="/mnt/s790/cache/yunx-aria2-next/v3.1.5"
DMG_TOOLS="/mnt/s790/cache/yunx-dmg-tools/bin"

mkdir -p dist
STAGE="$(mktemp -d /tmp/yunx_pack_stage.XXXXXX)"
trap 'rm -rf "$STAGE"' EXIT

# 1. 生成 AppIcon.icns 与 Info.plist
python3 scripts/make-macos-icns.py "$STAGE/AppIcon.icns"

cat > "$STAGE/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>zh_CN</string>
    <key>CFBundleDisplayName</key>
    <string>云析</string>
    <key>LSHasLocalizedDisplayName</key>
    <true/>
    <key>CFBundleLocalizations</key>
    <array>
        <string>zh_CN</string>
        <string>zh-Hans</string>
        <string>en</string>
    </array>
    <key>CFBundleExecutable</key>
    <string>yunx</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>com.yunx.desktop</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>YunX</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VER#v}</string>
    <key>CFBundleVersion</key>
    <string>1.3.4</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
EOF

cat > "$STAGE/README.txt" <<EOF
云析 YunX-Rs (100% 纯 Rust 原生版 ${VER})
===================================================

包含程序：
- yunx       CPUI 桌面客户端（也支持 \`yunx serve\` 无头启动 WebUI）
- yunx-web   独立无头远程 WebUI 服务端
- yunx-cli   本机 CDP 远程登录与凭证导出工具（remote-login / login-export / platforms / smoke）
- aria2-next 内置 aria2-next v3.1.5 下载内核（启动时自动优先发现，免手动配置）

快速使用：
- Linux：解压后运行 \`./yunx\`（\`share/\` 下附带 \`.desktop\` 与图标）
- Windows：解压后双击 \`yunx.exe\`
- macOS：打开 \`.dmg\` 将 \`YunX.app\` 拖入 \`Applications\`；若提示隔离属性，执行：
  xattr -dr com.apple.quarantine /Applications/YunX.app
EOF

# 2. Linux .tar.gz（x86_64 / arm64 / loongarch64）
pack_linux() {
  local triple="$1" label="$2" aria_bin="$3"
  local pkg="yunx-${VER}-${label}"
  local dir="$STAGE/$pkg"
  mkdir -p "$dir/share"
  install -m 0755 "$TARGET_DIR/$triple/release/yunx"     "$dir/yunx"
  install -m 0755 "$TARGET_DIR/$triple/release/yunx-web" "$dir/yunx-web"
  install -m 0755 "$TARGET_DIR/$triple/release/yunx-cli" "$dir/yunx-cli"
  install -m 0755 "$aria_bin"                            "$dir/aria2-next"
  install -m 0644 "$STAGE/README.txt" LICENSE            "$dir/"
  install -m 0644 crates/yunx-app/assets/yunx-desktop.desktop \
                  crates/yunx-app/assets/appicon.png     "$dir/share/"
  tar -czf "dist/${pkg}.tar.gz" -C "$STAGE" "$pkg"
  install -m 0755 "$TARGET_DIR/$triple/release/yunx-cli" "dist/yunx-cli-${VER}-${label}"
}

pack_linux "x86_64-unknown-linux-gnu"      "linux-x86_64"      "$ARIA_DIR/aria2-next-3.1.5-linux-x86_64"
pack_linux "aarch64-unknown-linux-gnu"     "linux-arm64"       "$ARIA_DIR/aria2-next-3.1.5-linux-aarch64"
pack_linux "loongarch64-unknown-linux-gnu" "linux-loongarch64" "$ARIA_DIR/aria2-next-3.1.5-linux-loongarch64"

# 3. Windows .zip
WIN_PKG="yunx-${VER}-windows-x86_64"
WIN_DIR="$STAGE/$WIN_PKG"
mkdir -p "$WIN_DIR"
cp "$TARGET_DIR/x86_64-pc-windows-gnu/release"/{yunx.exe,yunx-web.exe,yunx-cli.exe} "$WIN_DIR/"
cp "$ARIA_DIR/aria2-next-3.1.5-windows-x86_64.exe" "$WIN_DIR/aria2-next.exe"
cp "$STAGE/README.txt" LICENSE "$WIN_DIR/"
python3 - "$STAGE" "$WIN_PKG" "dist/${WIN_PKG}.zip" <<'PY'
import os, sys, zipfile
stage, pkg, out = sys.argv[1], sys.argv[2], sys.argv[3]
with zipfile.ZipFile(out, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
    for root, _, files in os.walk(os.path.join(stage, pkg)):
        for f in sorted(files):
            full = os.path.join(root, f)
            zf.write(full, os.path.relpath(full, stage))
PY
cp "$TARGET_DIR/x86_64-pc-windows-gnu/release/yunx-cli.exe" "dist/yunx-cli-${VER}-windows-x86_64.exe"
```

### 6.3 macOS HFS+ UDIF `.dmg` 打包

```bash
pack_macos_dmg() {
  local triple="$1" label="$2" aria_bin="$3"
  local pkg="yunx-${VER}-${label}"
  local src="$STAGE/dmg-${label}"
  local app="$src/YunX.app"
  mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

  # 原子换新 inode：若原地更新 SMB 挂载的 .app，禁止 cp -f 覆盖旧可执行文件
  install -m 0755 "$TARGET_DIR/$triple/release/yunx"     "$app/Contents/MacOS/yunx"
  install -m 0755 "$TARGET_DIR/$triple/release/yunx-web" "$app/Contents/MacOS/yunx-web"
  install -m 0755 "$TARGET_DIR/$triple/release/yunx-cli" "$app/Contents/MacOS/yunx-cli"
  install -m 0755 "$aria_bin"                            "$app/Contents/MacOS/aria2-next"
  install -m 0644 "$STAGE/Info.plist"                    "$app/Contents/Info.plist"
  install -m 0644 "$STAGE/AppIcon.icns"                  "$app/Contents/Resources/AppIcon.icns"
  # macOS 本地化中文显示名（保持 YunX.app 目录名与 com.yunx.desktop 不变）
  for lproj in zh-Hans zh_CN; do
    mkdir -p "$app/Contents/Resources/${lproj}.lproj"
    cat > "$app/Contents/Resources/${lproj}.lproj/InfoPlist.strings" <<'STR'
"CFBundleDisplayName" = "云析";
"CFBundleName" = "云析";
STR
  done
  mkdir -p "$app/Contents/Resources/en.lproj"
  cat > "$app/Contents/Resources/en.lproj/InfoPlist.strings" <<'STR'
"CFBundleDisplayName" = "YunX";
"CFBundleName" = "YunX";
STR
  chmod 0755 "$app" "$app/Contents" "$app/Contents/MacOS" "$app/Contents/Resources"
  touch "$app" "$app/Contents" "$app/Contents/MacOS" "$app/Contents/Resources"

  ln -s /Applications "$src/Applications"
  install -m 0644 "$STAGE/README.txt" LICENSE "$src/"

  # 先生成 HFS+ 原始镜像，再用 libdmg-hfsplus 压缩为标准 UDIF .dmg
  # 注：若使用 Linux fsck.hfsplus -y 修复镜像，须按主卷头 block_size * total_blocks truncate 回精确卷大小
  # （避免 32 KiB 缓存块填充导致 EOF - 1024 偏离 Alternate VHB）
  "$DMG_TOOLS/xorriso" -as mkisofs \
    -V "YunX" \
    -hfsplus \
    -apm-block-size 512 \
    -no-pad \
    -R \
    -o "$STAGE/${pkg}.raw.img" \
    "$src"
  "$DMG_TOOLS/dmg" "$STAGE/${pkg}.raw.img" "dist/${pkg}.dmg"

  # 校验 HFS+ 内部可执行权限与 UDIF 完整性
  7z l -slt -tHFS "$STAGE/${pkg}.raw.img" | grep -E "^Path =|^Mode ="
  7z t "dist/${pkg}.dmg" | tail -n 8

  install -m 0755 "$TARGET_DIR/$triple/release/yunx-cli" "dist/yunx-cli-${VER}-${label}"
}

pack_macos_dmg "aarch64-apple-darwin" "macos-arm64"  "$ARIA_DIR/aria2-next-3.1.5-macos-arm64"
pack_macos_dmg "x86_64-apple-darwin"  "macos-x86_64" "$ARIA_DIR/aria2-next-3.1.5-macos-x86_64"
```

### 6.4 生成校验清单与解压实机冒烟

```bash
# 生成并自检去重 SHA256SUMS.txt
(cd dist && sha256sum yunx-* | sort -k2 > SHA256SUMS.txt && sha256sum -c SHA256SUMS.txt)

# 解压 Linux x86_64 发布包实测内置 aria2-next 与 yunx-cli 冒烟
VERIFY="$(mktemp -d)"
tar -xzf "dist/yunx-${VER}-linux-x86_64.tar.gz" -C "$VERIFY"
"$VERIFY/yunx-${VER}-linux-x86_64/aria2-next" --version | head -n 2
"$VERIFY/yunx-${VER}-linux-x86_64/yunx-cli" smoke
rm -rf "$VERIFY"
```

---

## 七、Tag 触发 6 平台 GitHub Actions CI 与本地回退

仓库已内置 [`.github/workflows/release-cross.yml`](../.github/workflows/release-cross.yml)，全部 6 个目标均在单倍计费的 `ubuntu-24.04` runner 上通过 `cargo-zigbuild`（零 sysroot）交叉编译并打包：

- **严格仅 Tag 触发（零日常 CI 额度消耗）**：仅在推送 `v*` tag 或手动 `workflow_dispatch` 时运行；普通分支推送与 PR **不会**触发编译。
- **4 层缓存**：macOS SDK（Layer 1）、`aria2-next` 预下载/龙芯编译产物与 `libdmg-hfsplus` `dmg` 工具（Layer 2）、`Swatinem/rust-cache@v2`（Layer 3）以及 `~/.cache/zig` + `~/.cache/cargo-zigbuild`（Layer 4）。
- **并发与校验闭环**：`preflight`（`cargo test --workspace` + `yunx-cli smoke` + 依赖红线 + 子仓库干净度）与 6 路矩阵 `build` 并行执行；无 checkout 的 `release` job 汇总生成并自检 `SHA256SUMS.txt`、校验 13 个产物齐全后，仅在 `v*` tag 下自动发布 GitHub Release（含 `-alpha`/`-beta`/`-rc` 自动标为 `--prerelease`）。
- **与本地共用同一构建脚本**：CI 与本地回退统一调用 [scripts/cross/build-target.sh](../scripts/cross/build-target.sh) 与 [scripts/cross/audit_binary.py](../scripts/cross/audit_binary.py)。

```bash
# 本地单目标回退（与 CI 行为完全一致；本地自动限核 nice/ionice）
bash scripts/cross/build-target.sh \
  --target linux-x86_64 \
  --version v1.3.4-rust.2 \
  --aria2-bin "$ARIA_DIR/aria2-next-3.1.5-linux-x86_64" \
  --audit

# 手动触发 CI 编译全部或部分目标（不发布 Release）
gh workflow run release-cross.yml -R dwdcth/YunX-Rs -f targets=linux-x86_64,windows-x86_64

# 推送 v* Tag 触发全量 6 平台编译并自动发布 GitHub Release
git tag v1.3.4-rust.2 && git push origin v1.3.4-rust.2
```

### 本地发包 vs 上传 GitHub Release

- **日常开发 / 单端自测**：只打包到 `dist/`（已被 `.gitignore` 忽略，不提交到 Git），**不要**推送 `v*` tag，也**不要**在未经确认的情况下推送 Release。
- **手动上传/替换 Release 资产**（仅在明确要求本地发版时执行）：

```bash
TAG="v1.3.4-rust.1"

# 首次创建 Release 并上传 dist/ 全部资产
gh release create "$TAG" dist/* \
  --title "YunX-Rs ${TAG}" \
  --generate-notes

# 若需替换已有 Release 中的全部或单个资产
gh release upload "$TAG" dist/* --clobber
```

---

## 八、常见踩坑与排查速查

| 现象 | 原因 | 解决方法 |
| --- | --- | --- |
| `error: unable to read exported symbols list "-dead_strip"` | `cargo-zigbuild <= 0.23` 与 Zig `>= 0.16` 不兼容（Issue #479） | 升级 `cargo-zigbuild >= 0.25.1` |
| macOS 链接报错 `unable to find dynamic system library iconv / framework Security` | `zig cc` 不会自动搜索 `SDKROOT` 下框架与库 | 仅在 `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` 中传 `-C link-arg=-F${SDK}/System/Library/Frameworks -C link-arg=-L${SDK}/usr/lib` |
| 宿主 proc-macro / `build.rs` 报不支持 `-F` 或未知链接参数 | 误导出了全局 `RUSTFLAGS` | 取消 `RUSTFLAGS`，改用目标作用域 `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` |
| macOS 启动立即崩溃报 `dyld: duplicate linked dylib` | Zig 0.17 链接多 crate 共享的 `-framework` 时会输出重复 `LC_LOAD_DYLIB` | 在 `CARGO_TARGET_{AARCH64,X86_64}_APPLE_DARWIN_RUSTFLAGS` 中必须加上 `-C link-arg=-Wl,-dead_strip_dylibs`，并用新版 `audit_binary.py macos` 复检 |
| Apple Silicon 双击 `YunX.app` 闪退或报「已损坏」 | 缺少 `LC_CODE_SIGNATURE` 或浏览器下载带隔离属性 | 确认 `audit_binary.py macos --arch arm64` 显示 `LC_CODE_SIGNATURE=yes`；对下载包执行 `xattr -dr com.apple.quarantine /Applications/YunX.app` |
| Linux 原地更新 SMB 挂载的 `YunX.app` 后 Mac 直开 `Killed: 9` | `cp -f` 原地覆写保留旧 inode（SMB FileID），XNU AMFI 命中旧签名页缓存 | 同目录写临时文件再 `chmod 755` + `mv -f` 原子替换换新 inode，收尾 `touch` 刷新 `.app`/`Contents`/`MacOS`/`Resources` 时间戳 |
| Linux ARM64 / LoongArch64 交叉编译报找不到 C 头文件或系统库 | 未传对应 `--sysroot` | 通过 `cross_build_rust.sh --sysroot <dir>` 指定解包好的 sysroot |
| `/` 根分区编译中途报 `No space left on device` | 6 平台 `target/` 与 SDK 放在默认分区 | 设置 `export CARGO_TARGET_DIR=/mnt/s790/cache/yunx-cross-target` |
| Windows 下为何不用 `cargo-xwin`（`windows-msvc`） | YunX-Rs 全链路纯 Rust + 源码编译 C 依赖，无预编译 MSVC `.lib` | 遵循 Zig-First 默认走 `x86_64-pc-windows-gnu`，零 SDK、零外部 MinGW DLL |
