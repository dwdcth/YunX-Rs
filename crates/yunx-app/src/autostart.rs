//! 跨平台开机自启动管理：
//! - Linux: `~/.config/autostart/yunx-desktop.desktop`（0o644，带 `Name[zh_CN]=云析`）
//! - macOS: `~/Library/LaunchAgents/com.yunx.desktop.plist`（限定 `Aqua` 图形会话）
//! - Windows: `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`（`CREATE_NO_WINDOW`，参数数组）

static AUTOSTART_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn with_lock<T>(f: impl FnOnce() -> T) -> T {
    let _guard = AUTOSTART_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn escape_desktop_exec_arg(arg: &str) -> Result<String, String> {
    if arg.contains('\r') || arg.contains('\n') {
        return Err("可执行文件路径包含非法换行字符".to_string());
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for ch in arg.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '`' => out.push_str("\\`"),
            '$' => out.push_str("\\$"),
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    Ok(out)
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn render_autostart_desktop(exe: &str, minimized: bool) -> Result<String, String> {
    use crate::platform::{APP_DISPLAY_NAME, APP_ID, APP_NAME};
    let quoted = escape_desktop_exec_arg(exe)?;
    let exec = if minimized {
        format!("{quoted} --background")
    } else {
        quoted
    };
    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name={APP_NAME}\n\
         Name[zh_CN]={APP_DISPLAY_NAME}\n\
         Name[zh]={APP_DISPLAY_NAME}\n\
         Exec={exec}\n\
         Icon={APP_ID}\n\
         Terminal=false\n\
         Categories=Network;FileTransfer;Utility;\n\
         StartupWMClass={APP_ID}\n\
         X-GNOME-Autostart-enabled=true\n"
    ))
}

#[cfg(any(target_os = "macos", test))]
fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn render_launch_agent_plist(exe: &str, minimized: bool) -> Result<String, String> {
    use crate::platform::MACOS_LAUNCH_AGENT_LABEL;
    if exe.contains('\r') || exe.contains('\n') {
        return Err("可执行文件路径包含非法换行字符".to_string());
    }
    let escaped = xml_escape(exe);
    let bg_arg = if minimized {
        "        <string>--background</string>\n"
    } else {
        ""
    };
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
             <key>Label</key>\n\
             <string>{MACOS_LAUNCH_AGENT_LABEL}</string>\n\
             <key>ProgramArguments</key>\n\
             <array>\n\
                 <string>{escaped}</string>\n\
         {bg_arg}\
             </array>\n\
             <key>RunAtLoad</key>\n\
             <true/>\n\
             <key>LimitLoadToSessionType</key>\n\
             <string>Aqua</string>\n\
         </dict>\n\
         </plist>\n"
    ))
}

#[cfg(target_os = "linux")]
fn autostart_path() -> Result<std::path::PathBuf, String> {
    use crate::platform::APP_ID;
    let base = dirs::config_dir().ok_or_else(|| "无法定位用户配置目录".to_string())?;
    Ok(base.join("autostart").join(format!("{APP_ID}.desktop")))
}

#[cfg(target_os = "macos")]
fn autostart_path() -> Result<std::path::PathBuf, String> {
    use crate::platform::MACOS_LAUNCH_AGENT_LABEL;
    let home = dirs::home_dir().ok_or_else(|| "无法定位用户主目录".to_string())?;
    Ok(home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{MACOS_LAUNCH_AGENT_LABEL}.plist")))
}

/// 纯文件系统状态检查，仅限 Unix，可安全在渲染期首帧同步一次；
/// Windows 下严禁在 `ui()` 内调用 `reg.exe query`（会闪黑窗/卡帧）。
#[cfg(unix)]
pub fn is_enabled() -> bool {
    autostart_path().is_ok_and(|p| p.is_file())
}

pub fn set_enabled(enabled: bool, minimized: bool) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = autostart_path()?;
        if !enabled {
            if path.exists() {
                std::fs::remove_file(&path).map_err(|e| format!("移除自启项失败：{e}"))?;
            }
            return Ok(());
        }
        let exe = std::env::current_exe().map_err(|e| format!("获取当前可执行文件失败：{e}"))?;
        let exe_s = exe.to_string_lossy();
        let content = render_autostart_desktop(&exe_s, minimized)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建自启目录失败：{e}"))?;
        }
        std::fs::write(&path, content).map_err(|e| format!("写入自启项失败：{e}"))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .map_err(|e| format!("设置自启项权限失败：{e}"))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        let path = autostart_path()?;
        if !enabled {
            if path.exists() {
                std::fs::remove_file(&path).map_err(|e| format!("移除 LaunchAgent 失败：{e}"))?;
            }
            return Ok(());
        }
        let exe = std::env::current_exe().map_err(|e| format!("获取当前可执行文件失败：{e}"))?;
        let exe_s = exe.to_string_lossy();
        let content = render_launch_agent_plist(&exe_s, minimized)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建 LaunchAgents 目录失败：{e}"))?;
        }
        std::fs::write(&path, content).map_err(|e| format!("写入 LaunchAgent 失败：{e}"))?;
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use crate::platform::APP_NAME;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        if !enabled {
            let out = Command::new("reg.exe")
                .args(["delete", RUN_KEY, "/v", APP_NAME, "/f"])
                .creation_flags(CREATE_NO_WINDOW)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|e| format!("调用 reg.exe 失败：{e}"))?;
            // 项不存在时 reg delete 返回非 0，视作已禁用
            let _ = out;
            return Ok(());
        }
        let exe = std::env::current_exe().map_err(|e| format!("获取当前可执行文件失败：{e}"))?;
        let exe_s = exe.to_string_lossy();
        if exe_s.contains('\r') || exe_s.contains('\n') {
            return Err("可执行文件路径包含非法换行字符".to_string());
        }
        let value = if minimized {
            format!("\"{exe_s}\" --background")
        } else {
            format!("\"{exe_s}\"")
        };
        let status = Command::new("reg.exe")
            .args(["add", RUN_KEY, "/v", APP_NAME, "/t", "REG_SZ", "/d", &value, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("调用 reg.exe 失败：{e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err("写入注册表自启动项失败".to_string())
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (enabled, minimized);
        Err("当前平台暂不支持开机自启".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_entry_escapes_special_chars_and_rejects_newlines() {
        let ok = render_autostart_desktop("/opt/My App/$100%`x\"y", true).unwrap();
        assert!(ok.contains("Name=YunX\n"));
        assert!(ok.contains("Name[zh_CN]=云析\n"));
        assert!(ok.contains("Name[zh]=云析\n"));
        assert!(ok.contains("Exec=\"/opt/My App/\\$100%%\\`x\\\"y\" --background\n"));
        assert!(render_autostart_desktop("/bad\npath", false).is_err());
        assert!(render_autostart_desktop("/bad\rpath", false).is_err());
    }

    #[test]
    fn launch_agent_plist_includes_aqua_and_escapes_xml() {
        let plist = render_launch_agent_plist("/Applications/A&B/YunX.app/Contents/MacOS/yunx", true).unwrap();
        assert!(plist.contains("<key>LimitLoadToSessionType</key>"));
        assert!(plist.contains("<string>Aqua</string>"));
        assert!(plist.contains("A&amp;B"));
        assert!(plist.contains("<string>--background</string>"));
        let fg = render_launch_agent_plist("/Applications/YunX.app/Contents/MacOS/yunx", false).unwrap();
        assert!(!fg.contains("--background"));
        assert!(render_launch_agent_plist("/bad\nexe", false).is_err());
    }
}
