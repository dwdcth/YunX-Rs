#!/usr/bin/env python3
"""Zero-dependency portability auditor for ELF (Linux), PE (Windows), and Mach-O64 (macOS) binaries."""

import argparse
import re
import shutil
import struct
import subprocess
import sys
from pathlib import Path

GLIBC_RE = re.compile(r"GLIBC_(\d+)\.(\d+)(?:\.(\d+))?")
DLL_NAME_RE = re.compile(r"DLL Name:\s*(.+)", re.IGNORECASE)
FORBIDDEN_WIN_DLLS = ("libwinpthread", "libgcc", "libstdc++", "msys-")
ALLOWED_MAC_PREFIXES = (
    "/System/Library/Frameworks/",
    "/usr/lib/",
    "@rpath/",
    "@loader_path/",
)
ELF_MACHINES = {
    0x3E: "x86_64",
    0xB7: "aarch64",
    0x102: "loongarch64",
    0xF3: "riscv64",
}
MACHO64_CPUTYPES = {
    0x0100000C: "arm64",
    0x01000007: "x86_64",
}
MACHO_DYLIB_CMDS = {
    0xC,         # LC_LOAD_DYLIB
    0x80000018,  # LC_LOAD_WEAK_DYLIB
    0x8000001F,  # LC_REEXPORT_DYLIB
}
LC_CODE_SIGNATURE = 0x1D


def _parse_version(text: str) -> tuple[int, ...]:
    parts = [int(p) for p in text.strip().split(".")]
    while len(parts) < 3:
        parts.append(0)
    return tuple(parts[:3])


def _fmt_version(ver: tuple[int, ...]) -> str:
    return f"{ver[0]}.{ver[1]}" if ver[2] == 0 else f"{ver[0]}.{ver[1]}.{ver[2]}"


def _require_objdump() -> str:
    exe = shutil.which("objdump")
    if not exe:
        print("FAIL: 'objdump' not found in PATH (install binutils)", file=sys.stderr)
        sys.exit(1)
    return exe


def audit_linux(path: Path, max_glibc: str, expected_arch: str | None = None) -> int:
    if not path.is_file():
        print(f"FAIL: {path} not found", file=sys.stderr)
        return 1
    head = path.read_bytes()[:20]
    if len(head) < 20 or head[:4] != b"\x7fELF":
        print(f"FAIL: {path} is not an ELF binary", file=sys.stderr)
        return 1

    endian = "<" if head[5] == 1 else ">"
    e_machine = struct.unpack_from(f"{endian}H", head, 18)[0]
    arch = ELF_MACHINES.get(e_machine, f"0x{e_machine:04x}")
    if expected_arch and arch != expected_arch:
        print(f"FAIL: {path} ELF arch mismatch (got {arch}, expected {expected_arch})", file=sys.stderr)
        return 1

    objdump = _require_objdump()
    proc = subprocess.run([objdump, "-T", str(path)], capture_output=True, text=True)
    if proc.returncode != 0:
        print(f"FAIL: objdump -T failed on {path}: {proc.stderr.strip()}", file=sys.stderr)
        return 1

    limit = _parse_version(max_glibc)
    seen: set[tuple[int, ...]] = set()
    exceeding: set[tuple[int, ...]] = set()
    for match in GLIBC_RE.finditer(proc.stdout):
        ver = (int(match.group(1)), int(match.group(2)), int(match.group(3) or 0))
        seen.add(ver)
        if ver > limit:
            exceeding.add(ver)

    if exceeding:
        bad = ", ".join(f"GLIBC_{_fmt_version(v)}" for v in sorted(exceeding))
        print(f"FAIL: {path} requires GLIBC > {max_glibc}: {bad}", file=sys.stderr)
        return 1

    highest = f"GLIBC_{_fmt_version(max(seen))}" if seen else "none"
    print(f"OK [linux]: {path} (ELF {arch}, max observed={highest}, limit={max_glibc})")
    return 0


def audit_windows(path: Path) -> int:
    if not path.is_file():
        print(f"FAIL: {path} not found", file=sys.stderr)
        return 1
    data = path.read_bytes()
    if len(data) < 0x40 or data[:2] != b"MZ":
        print(f"FAIL: {path} is not a PE binary (missing MZ header)", file=sys.stderr)
        return 1
    pe_off = struct.unpack_from("<I", data, 0x3C)[0]
    if pe_off + 24 > len(data) or data[pe_off:pe_off + 4] != b"PE\x00\x00":
        print(f"FAIL: {path} has invalid PE signature", file=sys.stderr)
        return 1
    machine = struct.unpack_from("<H", data, pe_off + 4)[0]
    arch_map = {0x8664: "x86_64", 0xAA64: "arm64", 0x014C: "x86"}
    arch = arch_map.get(machine, f"0x{machine:04x}")

    objdump = _require_objdump()
    proc = subprocess.run([objdump, "-p", str(path)], capture_output=True, text=True)
    if proc.returncode != 0:
        print(f"FAIL: objdump -p failed on {path}: {proc.stderr.strip()}", file=sys.stderr)
        return 1

    dlls = [m.group(1).strip() for m in DLL_NAME_RE.finditer(proc.stdout)]
    bad = [d for d in dlls if any(tok in d.lower() for tok in FORBIDDEN_WIN_DLLS)]
    if bad:
        print(f"FAIL: {path} imports non-system MinGW/MSYS DLL(s): {', '.join(bad)}", file=sys.stderr)
        return 1

    print(f"OK [windows]: {path} (PE {arch}, {len(dlls)} imported DLLs, no MinGW/MSYS runtime DLLs)")
    return 0


def audit_macos(path: Path, expected_arch: str | None = None) -> int:
    if not path.is_file():
        print(f"FAIL: {path} not found", file=sys.stderr)
        return 1
    data = path.read_bytes()
    if len(data) < 32:
        print(f"FAIL: {path} is too small to be a Mach-O64 binary", file=sys.stderr)
        return 1
    magic, cputype, _cpusub, _filetype, ncmds, sizeofcmds, _flags, _res = struct.unpack_from("<IIIIIIII", data, 0)
    if magic != 0xFEEDFACF:
        print(f"FAIL: {path} is not a little-endian Mach-O64 binary (magic=0x{magic:08x})", file=sys.stderr)
        return 1
    arch = MACHO64_CPUTYPES.get(cputype)
    if not arch:
        print(f"FAIL: {path} has unsupported cputype 0x{cputype:08x}", file=sys.stderr)
        return 1
    if expected_arch and arch != expected_arch:
        print(f"FAIL: {path} arch mismatch (got {arch}, expected {expected_arch})", file=sys.stderr)
        return 1

    end = min(len(data), 32 + sizeofcmds)
    off = 32
    has_sig = False
    dylibs: list[str] = []
    bad: list[str] = []
    for _ in range(ncmds):
        if off + 8 > end:
            print(f"FAIL: {path} truncated Mach-O load commands", file=sys.stderr)
            return 1
        cmd, cmdsize = struct.unpack_from("<II", data, off)
        if cmdsize < 8 or off + cmdsize > end:
            print(f"FAIL: {path} invalid load command size {cmdsize} at offset {off}", file=sys.stderr)
            return 1
        if cmd in MACHO_DYLIB_CMDS:
            if cmdsize < 12:
                print(f"FAIL: {path} malformed dylib load command at offset {off}", file=sys.stderr)
                return 1
            str_off = struct.unpack_from("<I", data, off + 8)[0]
            name = data[off + str_off:off + cmdsize].split(b"\x00", 1)[0].decode("utf-8", errors="replace")
            dylibs.append(name)
            if not name.startswith(ALLOWED_MAC_PREFIXES):
                bad.append(name)
        elif cmd == LC_CODE_SIGNATURE:
            has_sig = True
        off += cmdsize

    if not has_sig and arch == "arm64":
        print(f"FAIL: {path} missing LC_CODE_SIGNATURE (required on Apple Silicon)", file=sys.stderr)
        return 1
    if bad:
        print(f"FAIL: {path} links non-system dylib(s): {', '.join(bad)}", file=sys.stderr)
        return 1
    counts: dict[str, int] = {}
    for name in dylibs:
        counts[name] = counts.get(name, 0) + 1
    dups = {name: count for name, count in counts.items() if count > 1}
    if dups:
        detail = ", ".join(f"{name} (x{count})" for name, count in sorted(dups.items()))
        print(
            f"FAIL: {path} has duplicate linked dylib(s) (macOS dyld aborts at launch): "
            f"{detail}. Pass -C link-arg=-Wl,-dead_strip_dylibs to fix.",
            file=sys.stderr,
        )
        return 1

    sig_status = "yes" if has_sig else "no (optional on x86_64)"
    print(f"OK [macos]: {path} (Mach-O64 {arch}, LC_CODE_SIGNATURE={sig_status}, {len(dylibs)} unique allowed dylibs)")
    return 0


def audit_auto(path: Path, max_glibc: str, expected_arch: str | None) -> int:
    if not path.is_file():
        print(f"FAIL: {path} not found", file=sys.stderr)
        return 1
    with path.open("rb") as fh:
        magic = fh.read(4)
    if magic == b"\x7fELF":
        return audit_linux(path, max_glibc, expected_arch)
    if magic[:2] == b"MZ":
        return audit_windows(path)
    if magic == b"\xcf\xfa\xed\xfe":
        mac_arch = "arm64" if expected_arch == "aarch64" else expected_arch
        return audit_macos(path, mac_arch)
    print(f"FAIL: unrecognized binary format for {path} (magic={magic.hex()})", file=sys.stderr)
    return 1


def main() -> int:
    parser = argparse.ArgumentParser(description="Audit ELF, PE, and Mach-O64 binary portability.")
    sub = parser.add_subparsers(dest="mode", required=True)

    p_linux = sub.add_parser("linux", help="Audit Linux ELF architecture and GLIBC symbol requirements")
    p_linux.add_argument("path", type=Path)
    p_linux.add_argument("--max-glibc", default="2.35")
    p_linux.add_argument("--arch", choices=("x86_64", "aarch64", "loongarch64", "riscv64"), default=None)

    p_win = sub.add_parser("windows", help="Audit Windows PE headers and DLL imports")
    p_win.add_argument("path", type=Path)

    p_mac = sub.add_parser("macos", help="Audit macOS Mach-O64 arch, signature, and dylibs")
    p_mac.add_argument("path", type=Path)
    p_mac.add_argument("--arch", choices=("arm64", "x86_64"), default=None)

    p_auto = sub.add_parser("auto", help="Auto-detect ELF/PE/Mach-O64 and run matching checks")
    p_auto.add_argument("path", type=Path)
    p_auto.add_argument("--max-glibc", default="2.35")
    p_auto.add_argument("--arch", choices=("x86_64", "arm64", "aarch64", "loongarch64", "riscv64"), default=None)

    args = parser.parse_args()
    if args.mode == "linux":
        return audit_linux(args.path, args.max_glibc, args.arch)
    if args.mode == "windows":
        return audit_windows(args.path)
    if args.mode == "macos":
        return audit_macos(args.path, args.arch)
    return audit_auto(args.path, args.max_glibc, args.arch)


if __name__ == "__main__":
    sys.exit(main())
