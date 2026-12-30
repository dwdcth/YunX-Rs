#!/usr/bin/env bash
# Single-target Zig-First cross-compilation, ABI audit, and packaging runner for YunX-Rs.
# Shared between GitHub Actions (.github/workflows/release-cross.yml) and local builds.
#
# Supported targets (all zero-sysroot via cargo-zigbuild):
#   - linux-x86_64      (x86_64-unknown-linux-gnu.2.35)    -> .tar.gz
#   - linux-arm64       (aarch64-unknown-linux-gnu.2.35)   -> .tar.gz
#   - linux-loongarch64 (loongarch64-unknown-linux-gnu.2.38) -> .tar.gz
#   - windows-x86_64    (x86_64-pc-windows-gnu)            -> .zip
#   - macos-arm64       (aarch64-apple-darwin)             -> .dmg (HFS+ UDIF)
#   - macos-x86_64      (x86_64-apple-darwin)              -> .dmg (HFS+ UDIF)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
AUDIT_PY="${SCRIPT_DIR}/audit_binary.py"
NPROC="$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)"

IS_CI=0
if [ "${CI:-}" = "true" ] || [ "${CI:-}" = "1" ] || [ "${GITHUB_ACTIONS:-}" = "true" ]; then
  IS_CI=1
fi

TARGET_LABEL=""
VERSION=""
ARIA2_BIN=""
SDK_PATH=""
MACOS_MIN="13.0"
DMG_BIN=""
XORRISO_BIN=""
OUT_DIR="dist"
TARGET_DIR="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
JOBS=""
CPUS=""
UNLIMITED=0
DO_AUDIT=0
SKIP_BUILD=0
DRY_RUN=0
CLEANUP_DIRS=()

_cleanup_all() {
  local _d
  for _d in "${CLEANUP_DIRS[@]:-}"; do
    [ -n "$_d" ] && rm -rf "$_d" 2>/dev/null || true
  done
}
trap _cleanup_all EXIT

usage() {
  cat <<'EOF'
Usage: bash scripts/cross/build-target.sh [OPTIONS]

Required:
  --target <label>      One of: linux-x86_64, linux-arm64, linux-loongarch64,
                        windows-x86_64, macos-arm64, macos-x86_64

Packaging:
  --version <ver>       Release version/tag label (e.g. v1.3.5)
  --aria2-bin <path>    Path to matching platform aria2-next binary
  --out-dir <dir>       Output directory for packaged artifacts (default: dist)
  --dmg-bin <path>      Path to libdmg-hfsplus `dmg` binary (default: PATH)
  --xorriso-bin <path>  Path to `xorriso` binary (default: PATH)

Build & toolchain:
  --target-dir <dir>    Cargo target dir (default: $CARGO_TARGET_DIR or ./target)
  --sdk <path>          Path to MacOSX14.5.sdk (required when building macOS targets)
  --macos-min <ver>     MACOSX_DEPLOYMENT_TARGET (default: 13.0)
  -j, --jobs <N>        Parallel compile jobs (default: nproc/2 local, nproc CI)
  --cpus <N>            CPU affinity limit via taskset (0 = unlimited)
  --unlimited           Disable local CPU/nice/ionice throttling

Modes:
  --audit               Run scripts/cross/audit_binary.py (plus .rsrc check on yunx.exe)
  --skip-build          Skip cargo zigbuild and audit/package existing binaries
  --dry-run             Print resolved build, audit, and packaging plan without executing
  -h, --help            Show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --target)      TARGET_LABEL="$2"; shift 2 ;;
    --version)     VERSION="$2"; shift 2 ;;
    --aria2-bin)   ARIA2_BIN="$2"; shift 2 ;;
    --sdk)         SDK_PATH="$2"; shift 2 ;;
    --macos-min)   MACOS_MIN="$2"; shift 2 ;;
    --dmg-bin)     DMG_BIN="$2"; shift 2 ;;
    --xorriso-bin) XORRISO_BIN="$2"; shift 2 ;;
    --out-dir)     OUT_DIR="$2"; shift 2 ;;
    --target-dir)  TARGET_DIR="$2"; shift 2 ;;
    -j|--jobs)     JOBS="$2"; shift 2 ;;
    --cpus)        CPUS="$2"; shift 2 ;;
    --unlimited)   UNLIMITED=1; shift ;;
    --audit)       DO_AUDIT=1; shift ;;
    --skip-build)  SKIP_BUILD=1; shift ;;
    --dry-run)     DRY_RUN=1; shift ;;
    -h|--help)     usage; exit 0 ;;
    *)
      echo "Error: unknown argument: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

[ -n "$TARGET_LABEL" ] || { echo "Error: --target is required" >&2; usage >&2; exit 1; }

# Resolve target matrix metadata
RUST_TRIPLE=""
ZIG_TARGET=""
OS_KIND=""
MAX_GLIBC=""
AUDIT_ARCH=""
RF_VAR=""
RF_VAL=""
BIN_EXT=""

case "$TARGET_LABEL" in
  linux-x86_64)
    RUST_TRIPLE="x86_64-unknown-linux-gnu"
    ZIG_TARGET="x86_64-unknown-linux-gnu.2.35"
    OS_KIND="linux"
    MAX_GLIBC="2.35"
    AUDIT_ARCH="x86_64"
    RF_VAR="CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"
    RF_VAL="-C link-arg=-Wl,--gc-sections"
    ;;
  linux-arm64)
    RUST_TRIPLE="aarch64-unknown-linux-gnu"
    ZIG_TARGET="aarch64-unknown-linux-gnu.2.35"
    OS_KIND="linux"
    MAX_GLIBC="2.35"
    AUDIT_ARCH="aarch64"
    RF_VAR="CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS"
    RF_VAL="-C link-arg=-Wl,--gc-sections"
    ;;
  linux-loongarch64)
    RUST_TRIPLE="loongarch64-unknown-linux-gnu"
    ZIG_TARGET="loongarch64-unknown-linux-gnu.2.38"
    OS_KIND="linux"
    MAX_GLIBC="2.38"
    AUDIT_ARCH="loongarch64"
    RF_VAR="CARGO_TARGET_LOONGARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS"
    RF_VAL="-C link-arg=-Wl,--gc-sections"
    ;;
  windows-x86_64)
    RUST_TRIPLE="x86_64-pc-windows-gnu"
    ZIG_TARGET="x86_64-pc-windows-gnu"
    OS_KIND="windows"
    BIN_EXT=".exe"
    ;;
  macos-arm64)
    RUST_TRIPLE="aarch64-apple-darwin"
    ZIG_TARGET="aarch64-apple-darwin"
    OS_KIND="macos"
    AUDIT_ARCH="arm64"
    RF_VAR="CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS"
    ;;
  macos-x86_64)
    RUST_TRIPLE="x86_64-apple-darwin"
    ZIG_TARGET="x86_64-apple-darwin"
    OS_KIND="macos"
    AUDIT_ARCH="x86_64"
    RF_VAR="CARGO_TARGET_X86_64_APPLE_DARWIN_RUSTFLAGS"
    ;;
  *)
    echo "Error: unsupported --target '$TARGET_LABEL'" >&2
    exit 1
    ;;
esac

if [ "$OS_KIND" = "macos" ] && [ -n "$SDK_PATH" ]; then
  RF_VAL="-C link-arg=-F${SDK_PATH}/System/Library/Frameworks -C link-arg=-L${SDK_PATH}/usr/lib -C link-arg=-Wl,-dead_strip -C link-arg=-Wl,-dead_strip_dylibs"
fi

# Resolve CPU / I/O throttling
PREFIX=()
if [ "$UNLIMITED" -eq 1 ] || { [ "$IS_CI" -eq 1 ] && [ -z "$JOBS" ] && [ -z "$CPUS" ]; }; then
  [ -z "$JOBS" ] && JOBS="$NPROC"
  [ -z "$CPUS" ] && CPUS=0
else
  HALF="$(( NPROC / 2 ))"
  [ "$HALF" -lt 1 ] && HALF=1
  [ -z "$JOBS" ] && JOBS="$HALF"
  [ -z "$CPUS" ] && CPUS="$JOBS"
  if command -v ionice >/dev/null 2>&1; then
    PREFIX+=(ionice -c 3)
  fi
  if command -v nice >/dev/null 2>&1; then
    PREFIX+=(nice -n 10)
  fi
fi
[ "$CPUS" -gt "$NPROC" ] && CPUS="$NPROC"
if [ "$CPUS" -gt 0 ] && [ "$CPUS" -lt "$NPROC" ] && command -v taskset >/dev/null 2>&1; then
  PREFIX+=(taskset -c "0-$((CPUS - 1))")
fi
export CARGO_BUILD_JOBS="$JOBS"

run_limited() {
  if [ "${#PREFIX[@]}" -gt 0 ]; then
    "${PREFIX[@]}" "$@"
  else
    "$@"
  fi
}

BIN_DIR="${TARGET_DIR}/${RUST_TRIPLE}/release"
FINAL_RF=""
if [ -n "$RF_VAR" ]; then
  PREV_RF="${!RF_VAR:-}"
  FINAL_RF="${PREV_RF:+${PREV_RF} }${RF_VAL}"
fi

# Read workspace version dynamically from root Cargo.toml
PKG_VER="$(python3 - "$REPO_ROOT/Cargo.toml" <<'PY'
import re, sys
text = open(sys.argv[1], encoding="utf-8").read()
section = re.search(r"\[workspace\.package\](.*?)(?:\n\[|\Z)", text, re.S)
if not section:
    raise SystemExit("Error: [workspace.package] not found in Cargo.toml")
m = re.search(r'^\s*version\s*=\s*"([^"]+)"', section.group(1), re.M)
if not m:
    raise SystemExit("Error: version not found in [workspace.package]")
print(m.group(1))
PY
)"

echo "=== YunX-Rs Target Build & Package ==="
echo "  target      : ${TARGET_LABEL} (${ZIG_TARGET})"
echo "  os_kind     : ${OS_KIND}"
echo "  pkg_version : ${PKG_VER}"
[ -n "$VERSION" ] && echo "  release_ver : ${VERSION}"
echo "  target_dir  : ${TARGET_DIR}"
echo "  out_dir     : ${OUT_DIR}"
echo "  mode        : $([ "$IS_CI" -eq 1 ] && echo CI || echo local) (jobs=${JOBS}, cpus=$([ "$CPUS" -gt 0 ] && echo "$CPUS" || echo unlimited))"
echo "  skip_build  : ${SKIP_BUILD}"
echo "  audit       : ${DO_AUDIT}"
[ -n "$RF_VAR" ] && echo "  rustflags   : ${RF_VAR}=\"${FINAL_RF}\""
[ "$OS_KIND" = "macos" ] && echo "  macos_sdk   : ${SDK_PATH:-<unset>} (min=${MACOS_MIN})"

if [ "$DRY_RUN" -eq 1 ]; then
  echo "  dry_run     : true"
  if [ "$SKIP_BUILD" -eq 0 ]; then
    echo "  [plan build] cargo zigbuild --manifest-path ${REPO_ROOT}/Cargo.toml --release --target ${ZIG_TARGET} --bin yunx --bin yunx-web --bin yunx-cli"
  fi
  if [ "$DO_AUDIT" -eq 1 ]; then
    case "$OS_KIND" in
      linux)   echo "  [plan audit] python3 ${AUDIT_PY} linux ${BIN_DIR}/{yunx,yunx-web,yunx-cli} --max-glibc ${MAX_GLIBC} --arch ${AUDIT_ARCH}" ;;
      windows) echo "  [plan audit] python3 ${AUDIT_PY} windows ${BIN_DIR}/{yunx.exe,yunx-web.exe,yunx-cli.exe} + objdump -h yunx.exe (.rsrc)" ;;
      macos)   echo "  [plan audit] python3 ${AUDIT_PY} macos ${BIN_DIR}/{yunx,yunx-web,yunx-cli} --arch ${AUDIT_ARCH}" ;;
    esac
  fi
  if [ -n "$VERSION" ] && [ -n "$ARIA2_BIN" ]; then
    case "$OS_KIND" in
      linux)   echo "  [plan pack]  ${OUT_DIR}/yunx-${VERSION}-${TARGET_LABEL}.tar.gz + ${OUT_DIR}/yunx-cli-${VERSION}-${TARGET_LABEL}" ;;
      windows) echo "  [plan pack]  ${OUT_DIR}/yunx-${VERSION}-${TARGET_LABEL}.zip + ${OUT_DIR}/yunx-cli-${VERSION}-${TARGET_LABEL}.exe" ;;
      macos)   echo "  [plan pack]  ${OUT_DIR}/yunx-${VERSION}-${TARGET_LABEL}.dmg + ${OUT_DIR}/yunx-cli-${VERSION}-${TARGET_LABEL}" ;;
    esac
  fi
  exit 0
fi

# 1. Build (never export global RUSTFLAGS)
if [ "$SKIP_BUILD" -eq 0 ]; then
  command -v cargo-zigbuild >/dev/null 2>&1 || { echo "Error: cargo-zigbuild not found" >&2; exit 1; }
  command -v zig >/dev/null 2>&1 || { echo "Error: zig not found" >&2; exit 1; }

  if [ "$OS_KIND" = "macos" ]; then
    [ -n "$SDK_PATH" ] && [ -d "$SDK_PATH/System/Library/Frameworks" ] && [ -d "$SDK_PATH/usr/lib" ] || {
      echo "Error: macOS builds require valid --sdk <MacOSX14.5.sdk>" >&2
      exit 1
    }
  fi
  # Never execute run_limited directly via `env` (env expects an executable, not a bash function).
  # Export scoped env vars inside a subshell instead.
  (
    export CARGO_TARGET_DIR="$TARGET_DIR"
    if [ "$OS_KIND" = "macos" ]; then
      export SDKROOT="$SDK_PATH"
      export MACOSX_DEPLOYMENT_TARGET="$MACOS_MIN"
    fi
    if [ -n "$RF_VAR" ]; then
      export "${RF_VAR}=${FINAL_RF}"
    fi
    run_limited cargo zigbuild \
      --manifest-path "${REPO_ROOT}/Cargo.toml" \
      --release \
      --target "$ZIG_TARGET" \
      --bin yunx --bin yunx-web --bin yunx-cli
  )
fi

# 2. Audit
if [ "$DO_AUDIT" -eq 1 ]; then
  echo "==> Auditing binaries in ${BIN_DIR} ..."
  for b in yunx yunx-web yunx-cli; do
    p="${BIN_DIR}/${b}${BIN_EXT}"
    case "$OS_KIND" in
      linux)   python3 "$AUDIT_PY" linux "$p" --max-glibc "$MAX_GLIBC" --arch "$AUDIT_ARCH" ;;
      windows) python3 "$AUDIT_PY" windows "$p" ;;
      macos)   python3 "$AUDIT_PY" macos "$p" --arch "$AUDIT_ARCH" ;;
    esac
  done
  if [ "$OS_KIND" = "windows" ]; then
    command -v objdump >/dev/null 2>&1 || { echo "Error: objdump not found for .rsrc check" >&2; exit 1; }
    objdump -h "${BIN_DIR}/yunx.exe" | grep -q '\.rsrc' || {
      echo "Error: yunx.exe is missing embedded .rsrc icon section" >&2
      exit 1
    }
    echo "OK [windows]: ${BIN_DIR}/yunx.exe contains .rsrc section"
  fi
fi

# 3. Package (only when --version or --aria2-bin is supplied)
if [ -z "$VERSION" ] && [ -z "$ARIA2_BIN" ]; then
  echo "=== Build/audit completed (no packaging requested) ==="
  exit 0
fi

[ -n "$VERSION" ] || { echo "Error: --version is required for packaging" >&2; exit 1; }
[ -n "$ARIA2_BIN" ] && [ -f "$ARIA2_BIN" ] || {
  echo "Error: valid --aria2-bin <path> is required for packaging (got '${ARIA2_BIN}')" >&2
  exit 1
}

mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"
STAGE="$(mktemp -d "${TMPDIR:-/tmp}/yunx_pack_${TARGET_LABEL}.XXXXXX")"
CLEANUP_DIRS+=("$STAGE")

PKG_NAME="yunx-${VERSION}-${TARGET_LABEL}"
cat > "${STAGE}/README.txt" <<EOF
云析 (${VERSION})
===================================================

100% 纯 Rust 原生跨平台网盘与视频下载器

包含程序：
- yunx       CPUI 桌面客户端（也支持 \`yunx serve\` 无头启动 WebUI）
- yunx-web   独立无头远程 WebUI 服务端
- yunx-cli   本机 CDP 远程登录与凭证导出工具（remote-login / login-export / platforms / smoke）
- aria2-next 内置 aria2-next 下载内核（启动时自动优先发现，免手动配置）

快速使用：
- Linux：解压后运行 \`./yunx\`（\`share/\` 下附带 \`.desktop\` 与图标）
- Windows：解压后双击 \`yunx.exe\`
- macOS：打开 \`.dmg\` 将 \`YunX.app\` 拖入 \`Applications\`；若提示隔离属性，执行：
  xattr -dr com.apple.quarantine /Applications/YunX.app
EOF

case "$OS_KIND" in
  linux)
    PKG_DIR="${STAGE}/${PKG_NAME}"
    mkdir -p "${PKG_DIR}/share"
    install -m 0755 "${BIN_DIR}/yunx"     "${PKG_DIR}/yunx"
    install -m 0755 "${BIN_DIR}/yunx-web" "${PKG_DIR}/yunx-web"
    install -m 0755 "${BIN_DIR}/yunx-cli" "${PKG_DIR}/yunx-cli"
    install -m 0755 "$ARIA2_BIN"          "${PKG_DIR}/aria2-next"
    install -m 0644 "${STAGE}/README.txt" "${REPO_ROOT}/LICENSE" "${PKG_DIR}/"
    install -m 0644 \
      "${REPO_ROOT}/crates/yunx-app/assets/yunx-desktop.desktop" \
      "${REPO_ROOT}/crates/yunx-app/assets/appicon.png" \
      "${PKG_DIR}/share/"
    tar -C "$STAGE" -czf "${OUT_DIR}/${PKG_NAME}.tar.gz" "$PKG_NAME"
    install -m 0755 "${BIN_DIR}/yunx-cli" "${OUT_DIR}/yunx-cli-${VERSION}-${TARGET_LABEL}"
    echo "Packed: ${OUT_DIR}/${PKG_NAME}.tar.gz"

    if [ "$TARGET_LABEL" = "linux-x86_64" ] && [ "$(uname -s)" = "Linux" ] && [ "$(uname -m)" = "x86_64" ]; then
      echo "==> Running unpacked linux-x86_64 smoke check ..."
      VERIFY_DIR="$(mktemp -d "${TMPDIR:-/tmp}/yunx_smoke.XXXXXX")"
      CLEANUP_DIRS+=("$VERIFY_DIR")
      tar -xzf "${OUT_DIR}/${PKG_NAME}.tar.gz" -C "$VERIFY_DIR"
      "${VERIFY_DIR}/${PKG_NAME}/aria2-next" --version | head -n 2
      HOME="${VERIFY_DIR}/home" XDG_DATA_HOME="${VERIFY_DIR}/data" XDG_CONFIG_HOME="${VERIFY_DIR}/config" \
        "${VERIFY_DIR}/${PKG_NAME}/yunx-cli" smoke
    fi
    ;;

  windows)
    PKG_DIR="${STAGE}/${PKG_NAME}"
    mkdir -p "$PKG_DIR"
    cp "${BIN_DIR}/yunx.exe" "${BIN_DIR}/yunx-web.exe" "${BIN_DIR}/yunx-cli.exe" "$PKG_DIR/"
    cp "$ARIA2_BIN" "${PKG_DIR}/aria2-next.exe"
    cp "${STAGE}/README.txt" "${REPO_ROOT}/LICENSE" "$PKG_DIR/"
    python3 - "$STAGE" "$PKG_NAME" "${OUT_DIR}/${PKG_NAME}.zip" <<'PY'
import os, sys, zipfile
stage, pkg, out = sys.argv[1], sys.argv[2], sys.argv[3]
with zipfile.ZipFile(out, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
    for root, dirs, files in os.walk(os.path.join(stage, pkg)):
        dirs.sort()
        for f in sorted(files):
            full = os.path.join(root, f)
            zf.write(full, os.path.relpath(full, stage))
PY
    cp "${BIN_DIR}/yunx-cli.exe" "${OUT_DIR}/yunx-cli-${VERSION}-${TARGET_LABEL}.exe"
    echo "Packed: ${OUT_DIR}/${PKG_NAME}.zip"
    ;;

  macos)
    [ -n "$XORRISO_BIN" ] || XORRISO_BIN="$(command -v xorriso || true)"
    [ -n "$DMG_BIN" ] || DMG_BIN="$(command -v dmg || true)"
    [ -n "$XORRISO_BIN" ] && [ -x "$XORRISO_BIN" ] || { echo "Error: xorriso not found (pass --xorriso-bin)" >&2; exit 1; }
    [ -n "$DMG_BIN" ] && [ -x "$DMG_BIN" ] || { echo "Error: libdmg-hfsplus dmg not found (pass --dmg-bin)" >&2; exit 1; }

    SRC_DIR="${STAGE}/dmg-${TARGET_LABEL}"
    APP_DIR="${SRC_DIR}/YunX.app"
    mkdir -p "${APP_DIR}/Contents/MacOS" "${APP_DIR}/Contents/Resources"

    (cd "$REPO_ROOT" && python3 scripts/make-macos-icns.py "${APP_DIR}/Contents/Resources/AppIcon.icns")

    cat > "${APP_DIR}/Contents/Info.plist" <<EOF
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
    <string>${VERSION#v}</string>
    <key>CFBundleVersion</key>
    <string>${PKG_VER}</string>
    <key>LSMinimumSystemVersion</key>
    <string>${MACOS_MIN}</string>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
EOF

    for lproj in zh-Hans zh_CN; do
      mkdir -p "${APP_DIR}/Contents/Resources/${lproj}.lproj"
      cat > "${APP_DIR}/Contents/Resources/${lproj}.lproj/InfoPlist.strings" <<'STR'
"CFBundleDisplayName" = "云析";
"CFBundleName" = "云析";
STR
    done
    mkdir -p "${APP_DIR}/Contents/Resources/en.lproj"
    cat > "${APP_DIR}/Contents/Resources/en.lproj/InfoPlist.strings" <<'STR'
"CFBundleDisplayName" = "YunX";
"CFBundleName" = "YunX";
STR

    install -m 0755 "${BIN_DIR}/yunx"     "${APP_DIR}/Contents/MacOS/yunx"
    install -m 0755 "${BIN_DIR}/yunx-web" "${APP_DIR}/Contents/MacOS/yunx-web"
    install -m 0755 "${BIN_DIR}/yunx-cli" "${APP_DIR}/Contents/MacOS/yunx-cli"
    install -m 0755 "$ARIA2_BIN"          "${APP_DIR}/Contents/MacOS/aria2-next"
    chmod 0755 "$APP_DIR" "${APP_DIR}/Contents" "${APP_DIR}/Contents/MacOS" "${APP_DIR}/Contents/Resources"
    touch "$APP_DIR" "${APP_DIR}/Contents" "${APP_DIR}/Contents/MacOS" "${APP_DIR}/Contents/Resources"

    ln -s /Applications "${SRC_DIR}/Applications"
    install -m 0644 "${STAGE}/README.txt" "${REPO_ROOT}/LICENSE" "${SRC_DIR}/"

    RAW_IMG="${STAGE}/${PKG_NAME}.raw.img"
    "$XORRISO_BIN" -as mkisofs \
      -V "YunX" \
      -hfsplus \
      -apm-block-size 512 \
      -no-pad \
      -R \
      -o "$RAW_IMG" \
      "$SRC_DIR"
    "$DMG_BIN" "$RAW_IMG" "${OUT_DIR}/${PKG_NAME}.dmg"

    if command -v 7z >/dev/null 2>&1; then
      7z t "${OUT_DIR}/${PKG_NAME}.dmg" | tail -n 8
    elif [ "$IS_CI" -eq 1 ]; then
      echo "Error: 7z is required in CI to verify generated .dmg" >&2
      exit 1
    fi

    install -m 0755 "${BIN_DIR}/yunx-cli" "${OUT_DIR}/yunx-cli-${VERSION}-${TARGET_LABEL}"
    echo "Packed: ${OUT_DIR}/${PKG_NAME}.dmg"
    ;;
esac

echo "=== Done: ${TARGET_LABEL} ==="
