#!/usr/bin/env bash
# 使用 Zig (zig cc / zig c++ / zig ar / zig ranlib) 在单台 Linux 宿主机上
# 交叉编译 AnInsomniacy/aria2-next 的龙芯 LoongArch64（新世界 LP64D）单二进制。
#
# 特性：
#   - 零外部 sysroot / 零 Docker：aria2-next Superbuild 全量自带 11 个静态依赖
#     （zlib / expat / sqlite / openssl / libssh2 / nghttp2 / curl / ffmpeg / gpac / libtorrent / boost）；
#   - 静态链接 Zig 内置 libc++，产物不依赖 libstdc++.so.6，仅依赖 libc.so.6 / libm.so.6；
#   - 显式传入 -fno-sanitize=undefined 规避 zig cc 默认开启 UBSan 导致的终链未定义符号；
#   - 链接期使用 -Wl,-s -Wl,--gc-sections 去符号瘦身，绕开旧版宿主 strip / zig objcopy 限制；
#   - 自动校验产出 ELF 架构、NEEDED 列表（零 libstdc++）及最大 GLIBC 符号版本。
#
# 依赖工具：zig (>= 0.16，已验证 0.17.0)、cmake (>= 3.25)、ninja、make、perl、git、python3、objdump
set -euo pipefail

ARIA2_REPO="${ARIA2_REPO:-https://github.com/AnInsomniacy/aria2-next.git}"
VERSION="${ARIA2_VERSION:-v3.1.5}"
GLIBC_VER="${ARIA2_GLIBC:-2.38}"
WORK_DIR="${ARIA2_WORK_DIR:-$PWD/.tmp/aria2-next-loong64}"
OUT_PATH=""
JOBS=""
CPUS=""
CLEAN_BUILD=0
DRY_RUN=0

NPROC="$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)"

usage() {
  cat <<'EOF'
Usage: bash scripts/build-aria2-next-loong64.sh [OPTIONS]

Options:
  --version <tag>     aria2-next Git 标签（默认: v3.1.5）
  --glibc <ver>       目标 GLIBC 上限版本（默认: 2.38，龙芯新世界 Debian trixie）
  --work-dir <dir>    源码克隆与中间构建缓存目录（默认: ./.tmp/aria2-next-loong64）
  --out <path>        输出二进制路径（默认: <work-dir>/aria2-next-<ver>-linux-loongarch64）
  -j, --jobs <N>      并行编译任务数（默认: nproc/2）
  --cpus <N>          通过 taskset 限制使用的 CPU 核心数（默认: 同 --jobs；0 表示不限）
  --clean             清理旧构建目录后从头编译
  --dry-run           仅打印解析后的构建计划，不下载也不编译
  -h, --help          显示帮助
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --version)  VERSION="$2"; shift 2 ;;
    --glibc)    GLIBC_VER="$2"; shift 2 ;;
    --work-dir) WORK_DIR="$2"; shift 2 ;;
    --out)      OUT_PATH="$2"; shift 2 ;;
    -j|--jobs)  JOBS="$2"; shift 2 ;;
    --cpus)     CPUS="$2"; shift 2 ;;
    --clean)    CLEAN_BUILD=1; shift ;;
    --dry-run)  DRY_RUN=1; shift ;;
    -h|--help)  usage; exit 0 ;;
    *)
      echo "Error: unknown argument: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

HALF="$(( NPROC / 2 ))"
[ "$HALF" -lt 1 ] && HALF=1

IS_CI=0
if [ "${CI:-}" = "true" ] || [ "${CI:-}" = "1" ] || [ "${GITHUB_ACTIONS:-}" = "true" ]; then
  IS_CI=1
fi

if [ "$IS_CI" -eq 1 ] && [ -z "$JOBS" ] && [ -z "$CPUS" ]; then
  JOBS="$NPROC"
  CPUS=0
else
  [ -z "$JOBS" ] && JOBS="$HALF"
  [ -z "$CPUS" ] && CPUS="$JOBS"
fi
[ "$CPUS" -gt "$NPROC" ] && CPUS="$NPROC"

VER_NO_V="${VERSION#v}"
[ -z "$OUT_PATH" ] && OUT_PATH="${WORK_DIR}/aria2-next-${VER_NO_V}-linux-loongarch64"

SRC_DIR="${WORK_DIR}/src-${VERSION}"
BUILD_DIR="${WORK_DIR}/build-loong64"
TOOLS_DIR="${WORK_DIR}/tools-loong64"

PREFIX=()
if [ "$IS_CI" -eq 0 ]; then
  if command -v ionice >/dev/null 2>&1; then
    PREFIX+=(ionice -c 3)
  fi
  if command -v nice >/dev/null 2>&1; then
    PREFIX+=(nice -n 10)
  fi
fi
if [ "$CPUS" -gt 0 ] && [ "$CPUS" -lt "$NPROC" ] && command -v taskset >/dev/null 2>&1; then
  PREFIX+=(taskset -c "0-$((CPUS - 1))")
fi

echo "=== aria2-next LoongArch64 Cross-Build (Zig) ==="
echo "  repo      : ${ARIA2_REPO} (${VERSION})"
echo "  target    : loongarch64-linux-gnu.${GLIBC_VER}"
echo "  mode      : $([ "$IS_CI" -eq 1 ] && echo CI || echo local)"
echo "  work_dir  : ${WORK_DIR}"
echo "  out_path  : ${OUT_PATH}"
echo "  parallel  : jobs=${JOBS}, cpus=$([ "$CPUS" -gt 0 ] && echo "$CPUS" || echo unlimited)"

if [ "$DRY_RUN" -eq 1 ]; then
  echo "  dry_run   : true (no clone/build executed)"
  exit 0
fi

for tool in zig cmake ninja make perl git python3 nm; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "Error: required tool missing: $tool" >&2
    exit 1
  }
done

mkdir -p "$WORK_DIR" "$(dirname "$OUT_PATH")"

# 1. 浅克隆指定标签与全部内置第三方子模块
if [ ! -d "$SRC_DIR/.git" ]; then
  echo "==> Cloning ${ARIA2_REPO} @ ${VERSION} ..."
  rm -rf "$SRC_DIR"
  git clone --depth 1 --branch "$VERSION" --recurse-submodules --shallow-submodules "$ARIA2_REPO" "$SRC_DIR"
fi

# 2. 为 Superbuild 补齐 LoongArch64 支持（幂等补丁）
#   a) OpenSSL 3.x 内置目标名 linux64-loongarch64
#   b) GPAC configure 识别 loongarch64 的 64-bit / PIC 标志
python3 - "$SRC_DIR/cmake/superbuild/Dependencies.cmake" "$SRC_DIR/third_party/gpac/configure" <<'PY'
import sys

deps_path, gpac_path = sys.argv[1], sys.argv[2]

with open(deps_path, "r", encoding="utf-8") as f:
    deps = f.read()
if "linux64-loongarch64" not in deps:
    needle = 'elseif(CMAKE_SYSTEM_PROCESSOR MATCHES "^(arm64|aarch64)$")\n  set(ARIA2_OPENSSL_TARGET linux-aarch64)\nelse()'
    repl = (
        'elseif(CMAKE_SYSTEM_PROCESSOR MATCHES "^(arm64|aarch64)$")\n'
        '  set(ARIA2_OPENSSL_TARGET linux-aarch64)\n'
        'elseif(CMAKE_SYSTEM_PROCESSOR MATCHES "^loongarch64$")\n'
        '  set(ARIA2_OPENSSL_TARGET linux64-loongarch64)\n'
        'else()'
    )
    if needle not in deps:
        raise SystemExit(f"Error: expected OpenSSL target block not found in {deps_path}")
    with open(deps_path, "w", encoding="utf-8") as f:
        f.write(deps.replace(needle, repl, 1))
    print("Patched Dependencies.cmake (OpenSSL linux64-loongarch64)")

with open(gpac_path, "r", encoding="utf-8") as f:
    gpac = f.read()
if "loongarch64)" not in gpac:
    needle = '    alpha)\n        cpu="alpha"\n        ;;'
    repl = (
        '    loongarch64)\n'
        '        cpu="loongarch64"\n'
        '        is_64="yes"\n'
        '        PIC_CFLAGS="-fPIC -DPIC"\n'
        '        want_pic="yes"\n'
        '        ;;\n'
        '    alpha)\n'
        '        cpu="alpha"\n'
        '        ;;'
    )
    if needle not in gpac:
        raise SystemExit(f"Error: expected arch case not found in {gpac_path}")
    with open(gpac_path, "w", encoding="utf-8") as f:
        f.write(gpac.replace(needle, repl, 1))
    print("Patched third_party/gpac/configure (loongarch64 64-bit PIC)")
PY

# 3. 生成 Zig 交叉编译封装脚本与 CMake Toolchain
rm -rf "$TOOLS_DIR"
mkdir -p "$TOOLS_DIR"

cat > "$TOOLS_DIR/loong64-cc" <<EOF
#!/bin/sh
exec zig cc -target loongarch64-linux-gnu.${GLIBC_VER} -fno-sanitize=undefined "\$@"
EOF
cat > "$TOOLS_DIR/loong64-cxx" <<EOF
#!/bin/sh
exec zig c++ -target loongarch64-linux-gnu.${GLIBC_VER} -fno-sanitize=undefined "\$@"
EOF
cat > "$TOOLS_DIR/loong64-ar" <<'EOF'
#!/bin/sh
exec zig ar "$@"
EOF
cat > "$TOOLS_DIR/loong64-ranlib" <<'EOF'
#!/bin/sh
exec zig ranlib "$@"
EOF
cat > "$TOOLS_DIR/loong64-strip" <<'EOF'
#!/bin/sh
# 最终二进制已通过链接参数 -Wl,-s 剥离符号；避免旧宿主 strip 报错
exit 0
EOF
chmod +x "$TOOLS_DIR"/loong64-*

NM_BIN="$(command -v nm)"
cat > "$TOOLS_DIR/loongarch64.cmake" <<EOF
set(CMAKE_SYSTEM_NAME Linux)
set(CMAKE_SYSTEM_PROCESSOR loongarch64)
set(CMAKE_C_COMPILER "${TOOLS_DIR}/loong64-cc")
set(CMAKE_CXX_COMPILER "${TOOLS_DIR}/loong64-cxx")
set(CMAKE_AR "${TOOLS_DIR}/loong64-ar")
set(CMAKE_RANLIB "${TOOLS_DIR}/loong64-ranlib")
set(CMAKE_NM "${NM_BIN}")
set(CMAKE_STRIP "${TOOLS_DIR}/loong64-strip")
set(CMAKE_EXE_LINKER_FLAGS_INIT "-Wl,-s -Wl,--gc-sections")
set(CMAKE_FIND_ROOT_PATH_MODE_PROGRAM NEVER)
set(CMAKE_FIND_ROOT_PATH_MODE_LIBRARY ONLY)
set(CMAKE_FIND_ROOT_PATH_MODE_INCLUDE ONLY)
set(CMAKE_FIND_ROOT_PATH_MODE_PACKAGE ONLY)
EOF

# 4. 配置并构建 aria2-next Superbuild
if [ "$CLEAN_BUILD" -eq 1 ]; then
  rm -rf "$BUILD_DIR"
fi
mkdir -p "$BUILD_DIR"

echo "==> Configuring aria2-next Superbuild ..."
"${PREFIX[@]}" cmake -S "$SRC_DIR" -B "$BUILD_DIR" -G Ninja \
  -DCMAKE_TOOLCHAIN_FILE="$TOOLS_DIR/loongarch64.cmake" \
  -DCMAKE_BUILD_TYPE=Release \
  -DARIA2_SUPERBUILD=ON \
  -DARIA2_RELEASE_SIZE_OPTIMIZED=ON \
  -DBUILD_TESTING=OFF

echo "==> Building aria2-next (jobs=${JOBS}) ..."
"${PREFIX[@]}" cmake --build "$BUILD_DIR" --parallel "$JOBS"

cp "$BUILD_DIR/aria2-next" "$OUT_PATH"
chmod 0755 "$OUT_PATH"

# 5. ABI 便携性自检（架构 / 零 libstdc++ / GLIBC 版本上限）
echo "==> Verifying output binary: ${OUT_PATH}"
file "$OUT_PATH" || true
if command -v objdump >/dev/null 2>&1; then
  NEEDED="$(objdump -p "$OUT_PATH" | awk '/NEEDED/{print $2}')"
  echo "  NEEDED libraries:"
  printf '    %s\n' $NEEDED
  if printf '%s\n' "$NEEDED" | grep -q "libstdc++"; then
    echo "Error: unexpected dynamic libstdc++ dependency!" >&2
    exit 1
  fi
  python3 - "$OUT_PATH" "$GLIBC_VER" <<'PY'
import re, subprocess, sys
path, max_ver = sys.argv[1], tuple(int(x) for x in sys.argv[2].split("."))
out = subprocess.check_output(["objdump", "-T", path], text=True, errors="replace")
vers = sorted({tuple(int(x) for x in m.group(1).split(".")) for m in re.finditer(r"GLIBC_(\d+\.\d+(?:\.\d+)?)", out)})
if not vers:
    print("  GLIBC: none")
else:
    hi = vers[-1]
    hi_s = ".".join(str(x) for x in hi)
    print(f"  GLIBC: max observed=GLIBC_{hi_s}, limit={sys.argv[2]}")
    if hi[:2] > max_ver[:2]:
        raise SystemExit(f"Error: GLIBC_{hi_s} exceeds limit {sys.argv[2]}")
PY
fi

ls -lh "$OUT_PATH"
echo "=== Done: ${OUT_PATH} ==="
