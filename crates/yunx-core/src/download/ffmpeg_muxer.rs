//! ffmpeg 合轨（FfmpegMuxer.kt + FfmpegLocator.kt 的 Rust 移植）。
//!
//! ⚠️ `locate_ffmpeg` / `locate_ffprobe` / `mux_av` / `set_external_ffmpeg` / `invalidate`
//! 签名已冻结。
//!
//! 定位顺序（对齐 FfmpegLocator，Rust 核心跨平台生效）：
//! 1. 宿主注入的外部路径（`set_external_ffmpeg`，不受平台限制）；
//! 2. 应用私有目录 `<dataDir>/tools/ffmpeg/bin`；
//! 3. 系统 PATH；
//! 4. 常见安装目录（Windows ProgramFiles / WinGet / C:\ffmpeg\bin；Unix /usr/local/bin 等）。
//!
//! 合轨参数与 Kotlin 一致：`-hide_banner -loglevel error -nostats -progress pipe:1 -y
//! -i 视频 -i 音频 -map 0:v:0 -map 1:a:0 -c copy -movflags +faststart 输出`；
//! 进度通过 `-progress pipe:1` 的 `out_time_us` / `out_time_ms`（历史命名问题，都是微秒）
//! 与 ffprobe 测得的视频总时长换算。超时 10 分钟。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

/// 合轨超时（10 分钟；`-c copy` 只是重封装，正常远小于此）。
const MUX_TIMEOUT_SECONDS: u64 = 600;

static EXTERNAL: RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);
static CACHE: Mutex<Option<Option<PathBuf>>> = Mutex::new(None);

/// `host_set_ffmpeg` 注入的外部 ffmpeg 路径（空 = 清除，恢复自动发现）。
pub fn set_external_ffmpeg(path: Option<PathBuf>) {
    if let Ok(mut guard) = EXTERNAL.write() {
        *guard = path;
    }
    invalidate();
}

/// 清缓存（外部路径变更、引擎导入完成后调用，下次 locate 重新发现磁盘事实）。
pub fn invalidate() {
    if let Ok(mut cache) = CACHE.lock() {
        *cache = None;
    }
}

fn exe_name(base: &str) -> String {
    if cfg!(windows) {
        format!("{base}.exe")
    } else {
        base.to_string()
    }
}

/// 应用私有 ffmpeg 目录：<dataDir>/tools/ffmpeg/bin（不污染系统）。
fn private_bin(name: &str) -> PathBuf {
    crate::context::data_dir().join("tools/ffmpeg/bin").join(exe_name(name))
}

/// 常见安装目录（PATH 未命中时兜底；跨平台）。
fn common_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if cfg!(windows) {
        for key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(v) = std::env::var_os(key) {
                dirs.push(PathBuf::from(&v).join("ffmpeg/bin"));
            }
        }
        if let Some(v) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(PathBuf::from(&v).join("Microsoft/WinGet/Links"));
            dirs.push(PathBuf::from(&v).join("Programs/ffmpeg/bin"));
        }
        dirs.push(PathBuf::from("C:/ffmpeg/bin"));
    } else {
        dirs.push(PathBuf::from("/usr/local/bin"));
        dirs.push(PathBuf::from("/usr/bin"));
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(PathBuf::from(&home).join(".local/bin"));
        }
    }
    dirs
}

/// 在给定 PATH 变量值里搜可执行文件（独立出来便于测试注入）。
fn search_in_path(name: &str, path_value: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let path = path_value?;
    for dir in std::env::split_paths(&path) {
        let trimmed = dir.as_os_str().to_string_lossy().trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        let candidate = PathBuf::from(trimmed).join(exe_name(name));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn detect(name: &str) -> Option<PathBuf> {
    let private = private_bin(name);
    if private.is_file() {
        return Some(private);
    }
    if let Some(found) = search_in_path(name, std::env::var_os("PATH")) {
        return Some(found);
    }
    for dir in common_dirs() {
        let candidate = dir.join(exe_name(name));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// 定位 ffmpeg 可执行文件（外部注入 > 私有目录 > PATH > 常见安装位置；结果带缓存）。
pub fn locate_ffmpeg() -> Option<PathBuf> {
    if let Ok(guard) = EXTERNAL.read()
        && let Some(path) = guard.as_ref()
        && path.is_file()
    {
        return Some(path.clone());
    }
    if let Ok(mut cache) = CACHE.lock() {
        if let Some(cached) = cache.as_ref() {
            return cached.clone();
        }
        let found = detect("ffmpeg");
        *cache = Some(found.clone());
        return found;
    }
    detect("ffmpeg")
}

/// 定位 ffprobe（与 locate_ffmpeg 同目录优先；不带长缓存，避免 ffmpeg 缓存掩盖探测）。
pub fn locate_ffprobe() -> Option<PathBuf> {
    if let Ok(guard) = EXTERNAL.read()
        && let Some(path) = guard.as_ref()
    {
        let probe = path.parent()?.join(exe_name("ffprobe"));
        if probe.is_file() {
            return Some(probe);
        }
    }
    detect("ffprobe")
}

/// 把视频轨与音轨合并为一个 mp4（ffmpeg `-c copy`；带 `-progress pipe:1` 进度解析）。
/// `progress`: 每收到一段进度（out_time_us / 总时长）时的回调（0.0-1.0）。
pub async fn mux_av(
    video: &Path,
    audio: &Path,
    out: &Path,
    progress: Option<Arc<dyn Fn(f64) + Send + Sync>>,
) -> crate::ApiResult<()> {
    let Some(exe) = locate_ffmpeg() else {
        return Err("本机没有可用的 ffmpeg".into());
    };
    let video_len = video.metadata().map(|m| m.len()).unwrap_or(0);
    let audio_len = audio.metadata().map(|m| m.len()).unwrap_or(0);
    if video_len == 0 || audio_len == 0 {
        return Err("合轨输入缺失或为空".into());
    }
    let video = video.to_path_buf();
    let audio = audio.to_path_buf();
    let out = out.to_path_buf();
    let total_us = probe_duration_us(&exe, &video);
    let result = tokio::task::spawn_blocking(move || {
        run_ffmpeg(&exe, &video, &audio, &out, total_us, &progress, "合轨")
    })
    .await
    .map_err(|e| format!("ffmpeg 合轨任务异常：{e}"))??;
    Ok(result)
}

/// 单输入重封装：把 HLS 分片合并出的 TS 转封装成 MP4（`-c copy`，不重编码）。
pub(crate) async fn remux_to_mp4(
    input: &Path,
    out: &Path,
    progress: Option<Arc<dyn Fn(f64) + Send + Sync>>,
) -> bool {
    let Some(exe) = locate_ffmpeg() else {
        return false;
    };
    let input_len = input.metadata().map(|m| m.len()).unwrap_or(0);
    if input_len == 0 {
        return false;
    }
    let input = input.to_path_buf();
    let out = out.to_path_buf();
    let total_us = probe_duration_us(&exe, &input);
    tokio::task::spawn_blocking(move || {
        run_ffmpeg(&exe, &input, &input, &out, total_us, &progress, "重封装").is_ok()
    })
    .await
    .unwrap_or(false)
}

/// 统一执行一次 `-c copy` 重封装：进度读取 / 超时 / 失败判定都收敛在这里。
/// `video`/`audio` 相同时是单输入重封装（只带一个 -i）。
fn run_ffmpeg(
    exe: &Path,
    video: &Path,
    audio: &Path,
    out: &Path,
    total_us: i64,
    progress: &Option<Arc<dyn Fn(f64) + Send + Sync>>,
    label: &str,
) -> crate::ApiResult<()> {
    if let Some(cb) = progress {
        cb(0.0);
    }
    if let Some(parent) = out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(out);

    let mut cmd = std::process::Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostats", "-progress", "pipe:1", "-y"]);
    cmd.arg("-i").arg(video);
    let single_input = video == audio;
    if !single_input {
        cmd.arg("-i").arg(audio);
        cmd.args(["-map", "0:v:0", "-map", "1:a:0"]);
    }
    cmd.args(["-c", "copy", "-movflags", "+faststart"]).arg(out);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());

    let mut proc = cmd
        .spawn()
        .map_err(|e| format!("ffmpeg {label} 启动失败：{e}"))?;
    // 单独线程读 stdout：ffmpeg 的进度行是边跑边输出的，主线程要能继续等超时
    let stdout = proc.stdout.take();
    let progress_thread = {
        let progress = progress.clone();
        std::thread::spawn(move || {
            let Some(stdout) = stdout else { return };
            use std::io::BufRead;
            let reader = std::io::BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if !line.starts_with("out_time_us=") && !line.starts_with("out_time_ms=") {
                    continue;
                }
                // ffmpeg 的 out_time_us / out_time_ms 都是微秒（历史命名问题）
                let Some(us) = line.split('=').nth(1).and_then(|v| v.trim().parse::<i64>().ok())
                else {
                    continue;
                };
                if total_us > 0 && us > 0 {
                    if let Some(cb) = progress.as_ref() {
                        cb((us as f64 / total_us as f64).clamp(0.0, 1.0));
                    }
                }
            }
        })
    };
    // stderr 必须有人读：管道缓冲（~64KB）写满后 ffmpeg 会阻塞写入 → 整个合轨死锁到超时。
    // 排空线程只保留末尾 8KB，失败时拼进错误信息方便定位。
    let stderr_handle = proc.stderr.take();
    const STDERR_TAIL: usize = 8 * 1024;
    let stderr_thread = std::thread::spawn(move || -> Vec<u8> {
        let Some(stderr) = stderr_handle else { return Vec::new() };
        use std::io::Read;
        let mut tail = std::collections::VecDeque::with_capacity(STDERR_TAIL);
        let mut buf = [0u8; 4096];
        let mut reader = std::io::BufReader::new(stderr);
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    for &b in &buf[..n] {
                        if tail.len() == STDERR_TAIL {
                            tail.pop_front();
                        }
                        tail.push_back(b);
                    }
                }
            }
        }
        tail.into_iter().collect()
    });
    // 轮询等待（std Command 没有原生超时；500ms 步进）
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(MUX_TIMEOUT_SECONDS);
    let status = loop {
        match proc.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = proc.kill();
                    let _ = proc.wait();
                    break None;
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            Err(_) => break None,
        }
    };
    let _ = progress_thread.join();
    let stderr_tail = stderr_thread.join().unwrap_or_default();
    let stderr_text = String::from_utf8_lossy(&stderr_tail).trim().to_string();
    match status {
        None => Err(format!(
            "ffmpeg {label} 超时（{MUX_TIMEOUT_SECONDS}s）{}",
            if stderr_text.is_empty() { String::new() } else { format!("：{stderr_text}") }
        )),
        Some(status) if !status.success() => {
            let hint = if stderr_text.is_empty() {
                String::new()
            } else {
                format!("：{}", stderr_text.chars().rev().take(400).collect::<Vec<_>>().into_iter().rev().collect::<String>())
            };
            Err(format!("ffmpeg {label} 失败 code={status}{hint}"))
        }
        Some(_) => {
            let size = out.metadata().map(|m| m.len()).unwrap_or(0);
            if size == 0 {
                return Err(format!("ffmpeg {label} 产物为空"));
            }
            if let Some(cb) = progress.as_ref() {
                cb(1.0);
            }
            Ok(())
        }
    }
}

/// 用 ffmpeg 同目录的 ffprobe 取视频总时长（微秒）；没有 ffprobe / 取不到返回 0。
fn probe_duration_us(ffmpeg: &Path, video: &Path) -> i64 {
    let Some(parent) = ffmpeg.parent() else { return 0 };
    let probe = parent.join(exe_name("ffprobe"));
    if !probe.is_file() {
        return 0;
    }
    let mut probe_cmd = std::process::Command::new(&probe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        probe_cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = probe_cmd
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1"])
        .arg(video)
        .stderr(std::process::Stdio::null())
        .output();
    let Ok(output) = output else { return 0 };
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .map(str::trim)
        .find_map(|l| l.parse::<f64>().ok())
        .map(|seconds| (seconds * 1_000_000.0) as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// 测试（PATH 注入的定位发现逻辑）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_search_finds_executable() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join(exe_name("ffmpeg"));
        std::fs::write(&exe, b"#!/bin/sh\nexit 0\n").unwrap();
        let path_value =
            std::env::join_paths([dir.path().join("nonexistent"), bin.clone()]).unwrap();
        let found = search_in_path("ffmpeg", Some(path_value));
        assert_eq!(found, Some(exe), "应能在注入的 PATH 里发现 ffmpeg");
        // 命中不了的目录列表
        let path_value = std::env::join_paths([dir.path().join("nonexistent")]).unwrap();
        assert!(search_in_path("ffmpeg", Some(path_value)).is_none());
        // 空 PATH
        assert!(search_in_path("ffmpeg", None).is_none());
    }

    #[test]
    fn external_override_wins_and_invalidate_resets() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join(exe_name("ffmpeg"));
        std::fs::write(&exe, b"stub").unwrap();
        set_external_ffmpeg(Some(exe.clone()));
        assert_eq!(locate_ffmpeg(), Some(exe.clone()));
        // 清除后恢复自动发现（不抛错即可）
        set_external_ffmpeg(None);
        let _ = locate_ffmpeg();
    }
}
