//! 跨平台显示名、堆内存回收、macOS Dock 显隐/前置激活、关窗快捷键与静默启动护栏。
//! 严禁修改内部稳定标识 `APP_ID` / `APP_NAME` / `MACOS_LAUNCH_AGENT_LABEL`。

#[cfg(any(target_os = "macos", test))]
use std::path::{Path, PathBuf};

#[cfg(not(target_os = "macos"))]
use cpui::Key;
use cpui::{Shortcut, Ui};

/// 内部稳定标识：Wayland GlobalShortcuts Portal、SingleInstance、`.desktop` 文件名、图标名共用。
pub const APP_ID: &str = "yunx-desktop";
/// 英文内部名：Windows 注册表 Run 值名、Linux `.desktop` 回退名、内部协议识别共用。
#[cfg(any(not(target_os = "macos"), test))]
pub const APP_NAME: &str = "YunX";
/// 中文显示名：窗口标题、托盘 Tooltip、通知来源名、侧栏品牌抬头与本地化快捷方式统一出口。
pub const APP_DISPLAY_NAME: &str = "云析";
/// macOS `LaunchAgents` plist label，与 `CFBundleIdentifier` 对齐。
#[cfg(any(target_os = "macos", test))]
pub const MACOS_LAUNCH_AGENT_LABEL: &str = "com.yunx.desktop";

#[inline]
pub fn app_display_name() -> &'static str {
    APP_DISPLAY_NAME
}

/// 将关窗销毁渲染器/字体缓存及 UI 派生缓存后释放的堆内存归还操作系统。
/// 必须在 CPUI `Runner::remove` 销毁 `View`/`Renderer`/`FontSystem` 之后的 `App::update` 调用。
pub fn trim_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        unsafe {
            let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }
}

/// 从可执行文件路径反推 macOS `.app` bundle 目录（`.../YunX.app/Contents/MacOS/yunx`）。
#[cfg(any(target_os = "macos", test))]
pub fn app_bundle_from_exe(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    if macos.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents = macos.parent()?;
    if contents.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let bundle = contents.parent()?;
    bundle
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        .then(|| bundle.to_path_buf())
}

/// macOS 动态切换 Dock 图标显隐：`Regular(0)` / `Accessory(1)`（`Info.plist` 不写死 `LSUIElement`）。
/// 仅在主事件循环线程调用，且先比对 `current != target` 保证幂等。
pub fn set_dock_visible(visible: bool) {
    #[cfg(target_os = "macos")]
    {
        use objc2::runtime::{AnyObject, Bool};
        use objc2::{class, msg_send};
        let target: isize = if visible { 0 } else { 1 };
        unsafe {
            let ns_app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            if ns_app.is_null() {
                return;
            }
            let current: isize = msg_send![ns_app, activationPolicy];
            if current != target {
                let _: Bool = msg_send![ns_app, setActivationPolicy: target];
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = visible;
    }
}

/// macOS 唤窗前置激活（仅在主事件循环调用）。
/// 协作式激活下先切回 `Regular(0)`，禁止在 `prev_policy != 0` 时因 `isActive == YES` 早退；
/// 以 2s 节流 `/usr/bin/open -a <App>.app` 应对 macOS 14+ 拦截。
pub fn activate_app_foreground() {
    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        use objc2::runtime::{AnyObject, Bool};
        use objc2::{class, msg_send};

        static LAST_OPEN_SECS: AtomicU64 = AtomicU64::new(0);

        let already_active = unsafe {
            let ns_app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            if ns_app.is_null() {
                return;
            }
            let prev_policy: isize = msg_send![ns_app, activationPolicy];
            if prev_policy != 0 {
                let _: Bool = msg_send![ns_app, setActivationPolicy: 0_isize];
            }
            let active: Bool = msg_send![ns_app, isActive];
            if prev_policy == 0 && active.as_bool() {
                true
            } else {
                let _: () = msg_send![ns_app, unhide: std::ptr::null::<AnyObject>()];
                let running: *mut AnyObject =
                    msg_send![class!(NSRunningApplication), currentApplication];
                if !running.is_null() {
                    // NSApplicationActivateAllWindows | NSApplicationActivateIgnoringOtherApps = 3
                    let _: Bool = msg_send![running, activateWithOptions: 3_usize];
                }
                let _: Bool = msg_send![ns_app, activateIgnoringOtherApps: Bool::YES];
                false
            }
        };
        if already_active {
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let prev = LAST_OPEN_SECS.load(Ordering::Relaxed);
        if now.saturating_sub(prev) < 2 {
            return;
        }
        let bundle = std::env::current_exe().ok().and_then(|exe| {
            app_bundle_from_exe(&exe)
                .filter(|p| p.exists())
                .or_else(|| {
                    std::fs::canonicalize(&exe)
                        .ok()
                        .and_then(|canon| app_bundle_from_exe(&canon))
                        .filter(|p| p.exists())
                })
        });
        if let Some(bundle_path) = bundle {
            LAST_OPEN_SECS.store(now, Ordering::Relaxed);
            let _ = Command::new("/usr/bin/open")
                .arg("-a")
                .arg(bundle_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }
}

/// 跨平台关闭窗口快捷键：macOS `⌘W`，Windows / Linux `Alt+F4`（不误绑 `Ctrl+W`）。
pub fn close_window_shortcut() -> Shortcut {
    #[cfg(target_os = "macos")]
    {
        Shortcut::command('w')
    }
    #[cfg(not(target_os = "macos"))]
    {
        Shortcut::new(Key::F4).alt()
    }
}

pub fn close_window_key_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "⌘W"
    } else {
        "Alt+F4"
    }
}

/// 必须在 `App::ui` 顶部所有页面/弹窗分支之前调用；
/// 统一走 `ui.request_close()`（严禁 `ui.close_window()`），确保触发 `close_requested`。
pub fn handle_close_window_shortcut(ui: &mut Ui<'_>) -> bool {
    if ui.shortcut_pressed(close_window_shortcut()) {
        ui.request_close();
        true
    } else {
        false
    }
}

pub fn has_background_flag<S: AsRef<str>>(args: &[S]) -> bool {
    args.iter()
        .any(|a| matches!(a.as_ref(), "--background" | "--minimized"))
}

pub fn has_show_flag<S: AsRef<str>>(args: &[S]) -> bool {
    args.iter()
        .any(|a| matches!(a.as_ref(), "--show" | "--foreground"))
}

/// 静默启动护栏：显式 `--background`/`--minimized` 始终静默；
/// 偏好开关仅在非首次运行且未传 `--show`/`--foreground` 逃生参数时生效。
pub fn should_start_silent<S: AsRef<str>>(
    args: &[S],
    launch_minimized: bool,
    first_run: bool,
) -> bool {
    has_background_flag(args) || (launch_minimized && !first_run && !has_show_flag(args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_window_shortcut_requests_close_per_platform() {
        struct CloseApp(bool);
        impl cpui::App for CloseApp {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                // ctx.frame 单帧多 pass，首 pass 后清空输入，必须用 `|=` 累加
                self.0 |= handle_close_window_shortcut(ui);
            }
        }
        let mut target = cpui::Offscreen::new(320.0, 120.0, 1.0).expect("offscreen");
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut app = CloseApp(false);
        ctx.input.push_shortcut(close_window_shortcut());
        let out = ctx.frame(&mut target, &mut app);
        assert!(app.0 && out.request_close && !out.close_window);
    }

    #[test]
    fn app_bundle_from_exe_handles_valid_and_invalid_paths() {
        assert_eq!(
            app_bundle_from_exe(Path::new("/Applications/YunX.app/Contents/MacOS/yunx")),
            Some(PathBuf::from("/Applications/YunX.app"))
        );
        assert_eq!(
            app_bundle_from_exe(Path::new("/tmp/test/YunX.APP/Contents/MacOS/yunx")),
            Some(PathBuf::from("/tmp/test/YunX.APP"))
        );
        assert_eq!(
            app_bundle_from_exe(Path::new("/usr/local/bin/yunx")),
            None
        );
        assert_eq!(
            app_bundle_from_exe(Path::new("/Applications/YunX/Contents/MacOS/yunx")),
            None
        );
    }

    #[test]
    fn should_start_silent_respects_first_run_and_escape_flags() {
        let empty: [&str; 0] = [];
        assert!(!should_start_silent(&empty, false, false));
        assert!(should_start_silent(&["--background"], false, true));
        assert!(should_start_silent(&["--minimized"], false, true));
        assert!(!should_start_silent(&empty, true, true), "首次运行绝不能静默隐身");
        assert!(should_start_silent(&empty, true, false));
        assert!(!should_start_silent(&["--show"], true, false));
        assert!(!should_start_silent(&["--foreground"], true, false));
    }
}
