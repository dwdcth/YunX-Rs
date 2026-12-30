//! 跨平台桌面快捷方式管理（macOS 由 `main.rs` 在编译期隐藏）：
//! - Linux：写入图标（0o644）、`applications/<app_id>.desktop`（0o644，保护 Wayland Portal）
//!   及 `<Desktop>/<app_id>.desktop`（0o755）；关闭时仅删除桌面副本。
//! - Windows：`powershell.exe` + `CREATE_NO_WINDOW` + 环境变量传参创建 `.lnk`，零命令注入。

static DESKTOP_SHORTCUT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn with_lock<T>(f: impl FnOnce() -> T) -> T {
    let _guard = DESKTOP_SHORTCUT_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    f()
}

#[cfg(any(target_os = "linux", test))]
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
const ICON_BYTES: &[u8] = include_bytes!("../assets/appicon.png");

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_xdg_desktop_dir(content: &str, home: &Path) -> Option<PathBuf> {
    let home_str = home.to_string_lossy();
    for line in content.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("XDG_DESKTOP_DIR=") else {
            continue;
        };
        let raw = rest.trim().trim_matches('"');
        if raw.is_empty() || raw.contains('\r') || raw.contains('\n') {
            return None;
        }
        let expanded = raw
            .replace("${HOME}", &home_str)
            .replace("$HOME", &home_str);
        if expanded.starts_with('/') {
            return Some(PathBuf::from(expanded));
        }
    }
    None
}

#[cfg(any(target_os = "linux", all(unix, test)))]
pub(crate) fn render_shortcut_desktop(exe: &str) -> Result<String, String> {
    use crate::autostart::escape_desktop_exec_arg;
    use crate::platform::{APP_DISPLAY_NAME, APP_ID, APP_NAME};
    let exec = escape_desktop_exec_arg(exe)?;
    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name={APP_NAME}\n\
         Name[zh_CN]={APP_DISPLAY_NAME}\n\
         Name[zh]={APP_DISPLAY_NAME}\n\
         GenericName=Cloud Drive & Video Downloader\n\
         GenericName[zh_CN]=网盘与视频下载器\n\
         Comment=Native Rust desktop client for cloud drives & video downloads\n\
         Comment[zh_CN]=云析原生桌面版（CPUI + Rust + 系统浏览器 CDP）\n\
         Exec={exec}\n\
         Icon={APP_ID}\n\
         Terminal=false\n\
         Categories=Network;FileTransfer;Utility;\n\
         StartupWMClass={APP_ID}\n"
    ))
}

#[cfg(target_os = "linux")]
fn resolve_linux_desktop_dir() -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    if let Ok(content) = std::fs::read_to_string(config_home.join("user-dirs.dirs"))
        && let Some(dir) = parse_xdg_desktop_dir(&content, &home)
    {
        return dir;
    }
    for name in ["Desktop", "桌面"] {
        let p = home.join(name);
        if p.is_dir() {
            return p;
        }
    }
    home.join("Desktop")
}

#[cfg(any(target_os = "linux", all(unix, test)))]
fn apply_linux_shortcut(
    enabled: bool,
    exe: &str,
    icon_bytes: &[u8],
    data_dir: &Path,
    desktop_dir: &Path,
) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    use crate::platform::APP_ID;

    let desktop_file = desktop_dir.join(format!("{APP_ID}.desktop"));
    if !enabled {
        // 仅删除桌面副本，保留 applications/<app_id>.desktop 以免破坏 Wayland 热键 Portal
        if desktop_file.exists() {
            std::fs::remove_file(&desktop_file)
                .map_err(|e| format!("移除桌面快捷方式失败：{e}"))?;
        }
        return Ok(());
    }

    let content = render_shortcut_desktop(exe)?;
    let icon_path = data_dir
        .join("icons")
        .join("hicolor")
        .join("512x512")
        .join("apps")
        .join(format!("{APP_ID}.png"));
    let apps_file = data_dir
        .join("applications")
        .join(format!("{APP_ID}.desktop"));

    if let Some(p) = icon_path.parent() {
        std::fs::create_dir_all(p).map_err(|e| format!("创建图标目录失败：{e}"))?;
    }
    std::fs::write(&icon_path, icon_bytes).map_err(|e| format!("写入图标失败：{e}"))?;
    std::fs::set_permissions(&icon_path, std::fs::Permissions::from_mode(0o644))
        .map_err(|e| format!("设置图标权限失败：{e}"))?;

    if let Some(p) = apps_file.parent() {
        std::fs::create_dir_all(p).map_err(|e| format!("创建应用菜单目录失败：{e}"))?;
    }
    std::fs::write(&apps_file, &content).map_err(|e| format!("写入菜单快捷方式失败：{e}"))?;
    std::fs::set_permissions(&apps_file, std::fs::Permissions::from_mode(0o644))
        .map_err(|e| format!("设置菜单快捷方式权限失败：{e}"))?;

    std::fs::create_dir_all(desktop_dir).map_err(|e| format!("创建桌面目录失败：{e}"))?;
    std::fs::write(&desktop_file, &content).map_err(|e| format!("写入桌面快捷方式失败：{e}"))?;
    std::fs::set_permissions(&desktop_file, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("设置桌面快捷方式权限失败：{e}"))?;
    Ok(())
}

pub fn is_enabled() -> bool {
    #[cfg(target_os = "linux")]
    {
        use crate::platform::APP_ID;
        resolve_linux_desktop_dir()
            .join(format!("{APP_ID}.desktop"))
            .is_file()
    }
    #[cfg(windows)]
    {
        use crate::platform::{APP_DISPLAY_NAME, APP_NAME};
        let Some(desktop) = dirs::desktop_dir() else {
            return false;
        };
        desktop.join(format!("{APP_DISPLAY_NAME}.lnk")).is_file()
            || desktop.join(format!("{APP_NAME}.lnk")).is_file()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        false
    }
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let exe = std::env::current_exe().map_err(|e| format!("获取当前可执行文件失败：{e}"))?;
        let data_dir = dirs::data_dir().ok_or_else(|| "无法定位 XDG 数据目录".to_string())?;
        let desktop_dir = resolve_linux_desktop_dir();
        apply_linux_shortcut(enabled, &exe.to_string_lossy(), ICON_BYTES, &data_dir, &desktop_dir)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use crate::platform::{APP_DISPLAY_NAME, APP_NAME};
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let ps = std::env::var_os("WINDIR")
            .map(|w| {
                std::path::PathBuf::from(w)
                    .join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
            })
            .unwrap_or_else(|| std::path::PathBuf::from("powershell.exe"));
        if !enabled {
            let script = "\
                $d=[Environment]::GetFolderPath('Desktop'); \
                foreach($n in @($env:APP_LNK_ZH, $env:APP_LNK_EN)){ \
                  $old=Join-Path $d $n; \
                  if(Test-Path -LiteralPath $old){Remove-Item -LiteralPath $old -Force} \
                }";
            let st = Command::new(ps)
                .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", script])
                .env("APP_LNK_ZH", format!("{APP_DISPLAY_NAME}.lnk"))
                .env("APP_LNK_EN", format!("{APP_NAME}.lnk"))
                .creation_flags(CREATE_NO_WINDOW)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|e| format!("启动 powershell.exe 失败：{e}"))?;
            return if st.success() {
                Ok(())
            } else {
                Err("移除桌面快捷方式失败".to_string())
            };
        }
        let exe = std::env::current_exe().map_err(|e| format!("获取当前可执行文件失败：{e}"))?;
        let script = "\
            $d=[Environment]::GetFolderPath('Desktop'); \
            foreach($n in @($env:APP_LNK_ZH, $env:APP_LNK_EN)){ \
              $old=Join-Path $d $n; \
              if($n -ne $env:APP_LNK_NAME -and (Test-Path -LiteralPath $old)){Remove-Item -LiteralPath $old -Force} \
            }; \
            $w=New-Object -ComObject WScript.Shell; \
            $s=$w.CreateShortcut((Join-Path $d $env:APP_LNK_NAME)); \
            $s.TargetPath=$env:APP_LNK_EXE; \
            $s.WorkingDirectory=(Split-Path -Parent $env:APP_LNK_EXE); \
            $s.IconLocation=($env:APP_LNK_EXE + ',0'); \
            $s.Save()";
        let st = Command::new(ps)
            .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", script])
            .env("APP_LNK_EXE", exe)
            .env("APP_LNK_NAME", format!("{APP_DISPLAY_NAME}.lnk"))
            .env("APP_LNK_ZH", format!("{APP_DISPLAY_NAME}.lnk"))
            .env("APP_LNK_EN", format!("{APP_NAME}.lnk"))
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("启动 powershell.exe 失败：{e}"))?;
        if st.success() {
            Ok(())
        } else {
            Err("创建桌面快捷方式失败".to_string())
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = enabled;
        Err("当前平台暂不支持创建桌面快捷方式".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xdg_desktop_dir_variants() {
        let home = Path::new("/home/demo");
        assert_eq!(
            parse_xdg_desktop_dir("XDG_DESKTOP_DIR=\"$HOME/桌面\"\n", home),
            Some(PathBuf::from("/home/demo/桌面"))
        );
        assert_eq!(
            parse_xdg_desktop_dir("XDG_DESKTOP_DIR=\"${HOME}/Desktop\"\n", home),
            Some(PathBuf::from("/home/demo/Desktop"))
        );
        assert_eq!(
            parse_xdg_desktop_dir("XDG_DESKTOP_DIR=\"/mnt/desk\"\n", home),
            Some(PathBuf::from("/mnt/desk"))
        );
        assert_eq!(parse_xdg_desktop_dir("XDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\n", home), None);
    }

    #[cfg(unix)]
    #[test]
    fn linux_shortcut_sets_0755_and_disable_keeps_applications_entry() {
        use std::os::unix::fs::PermissionsExt;
        use crate::platform::APP_ID;

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("share");
        let desktop_dir = tmp.path().join("Desktop");

        apply_linux_shortcut(true, "/opt/yunx/yunx", b"png", &data_dir, &desktop_dir).unwrap();
        let icon = data_dir.join("icons/hicolor/512x512/apps").join(format!("{APP_ID}.png"));
        let apps = data_dir.join("applications").join(format!("{APP_ID}.desktop"));
        let desk = desktop_dir.join(format!("{APP_ID}.desktop"));
        assert_eq!(std::fs::metadata(&icon).unwrap().permissions().mode() & 0o777, 0o644);
        assert_eq!(std::fs::metadata(&apps).unwrap().permissions().mode() & 0o777, 0o644);
        assert_eq!(std::fs::metadata(&desk).unwrap().permissions().mode() & 0o777, 0o755);
        let text = std::fs::read_to_string(&desk).unwrap();
        assert!(text.contains("Name=YunX\n") && text.contains("Name[zh_CN]=云析\n"));

        apply_linux_shortcut(false, "/opt/yunx/yunx", b"png", &data_dir, &desktop_dir).unwrap();
        assert!(!desk.exists(), "关闭开关应移除桌面副本");
        assert!(apps.exists(), "关闭开关必须保留 applications/<app_id>.desktop");
        assert!(icon.exists());
    }
}
