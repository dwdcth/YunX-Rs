use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/appicon.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico_path = manifest_dir.join("assets").join("appicon.ico");
    if !ico_path.is_file() {
        panic!("missing Windows icon: {}", ico_path.display());
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc_path = out_dir.join("yunx-appicon.rc");
    let res_path = out_dir.join("yunx-appicon.res");

    // Forward slashes work cleanly across zig rc / rc.exe / windres.
    let ico_str = ico_path.to_string_lossy().replace('\\', "/");
    let rc_content = format!("1 ICON \"{ico_str}\"\n");
    std::fs::write(&rc_path, rc_content).expect("write yunx-appicon.rc");

    let rc_s = rc_path.to_string_lossy().into_owned();
    let res_s = res_path.to_string_lossy().into_owned();

    // 1. Prefer `zig rc` (Zig-First cross-compilation; works cleanly on Linux/macOS/Windows).
    let ok = Command::new("zig")
        .args(["rc", "/fo", &res_s, "--", &rc_s])
        .status()
        .is_ok_and(|s| s.success());

    // 2. Fallbacks for native Windows / MinGW environments without Zig.
    let ok = ok
        || Command::new("x86_64-w64-mingw32-windres")
            .args([&rc_s, "-O", "coff", "-o", &res_s])
            .status()
            .is_ok_and(|s| s.success())
        || Command::new("windres")
            .args([&rc_s, "-O", "coff", "-o", &res_s])
            .status()
            .is_ok_and(|s| s.success())
        || Command::new("rc.exe")
            .args(["/nologo", &format!("/fo{res_s}"), &rc_s])
            .status()
            .is_ok_and(|s| s.success());

    if !ok {
        println!(
            "cargo:warning=failed to compile Windows icon resource (install zig, windres, or rc.exe)"
        );
        return;
    }

    println!("cargo:rustc-link-arg-bins={res_s}");
}
