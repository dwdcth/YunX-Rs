//! 下载调试日志（DownloadDebugLog.kt 的 Rust 移植）。
//!
//! ⚠️ 本文件签名已冻结（engine.rs 与 download/mod.rs 依赖）。
//!
//! 按任务记录事件流：序号、网络环境与切换、worker 编号、抢占编号与结果、合并阶段。
//! 三条硬约束（对齐 Kotlin）：
//! 1. **关闭即清空**：`set_enabled(false)` 会把所有任务的事件全部丢掉；
//! 2. **只在开启时记录**：`log` 第一行短路，关闭时零开销；
//! 3. **只活在内存**：不落盘（导出除外，按需写到 `<缓存目录>/logs`）。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;

/// 单任务最多保留的事件条数：超出丢最旧的（调试只关心「最近发生了什么」）。
const MAX_ENTRIES_PER_TASK: usize = 2000;

/// 最多保留多少个任务的事件：超出丢最早登记的那个。
const MAX_TASKS: usize = 50;

/// 导出文件的目录（用户可直接在资源管理器里打开）。
const EXPORT_DIR: &str = "logs";

struct State {
    enabled: bool,
    /// taskId → 事件行（时间戳已格式化，直接可读、可直接导出）。
    logs: HashMap<i64, VecDeque<String>>,
    /// taskId → 该任务的事件序号（自增，从 1 开始）。
    seqs: HashMap<i64, i32>,
    /// 任务登记顺序：超过 MAX_TASKS 时按此丢最早的。
    order: VecDeque<i64>,
}

fn state() -> &'static Mutex<State> {
    static STATE: std::sync::OnceLock<Mutex<State>> = std::sync::OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(State {
            enabled: false,
            logs: HashMap::new(),
            seqs: HashMap::new(),
            order: VecDeque::new(),
        })
    })
}

fn now_hms() -> String {
    chrono::Local::now().format("%H:%M:%S%.3f").to_string()
}

/// 开关（开启即开始记录；关闭即清空全部日志）。
pub fn set_enabled(enabled: bool) {
    if let Ok(mut s) = state().lock() {
        s.enabled = enabled;
        if !enabled {
            s.logs.clear();
            s.seqs.clear();
            s.order.clear();
        }
    }
}

/// 启动时按持久化开关装上（必须在任何下载开始前调用）。
pub(crate) fn install() {
    set_enabled(crate::settings::SettingsRepository::new().download_debug());
}

pub fn is_enabled() -> bool {
    state().lock().map(|s| s.enabled).unwrap_or(false)
}

/// 记一条事件（未开启时零开销短路）。
pub fn log(task_id: i64, event: &str, detail: &str) {
    if !is_enabled() {
        return;
    }
    if let Ok(mut s) = state().lock() {
        let seq = s.seqs.entry(task_id).or_insert(0);
        *seq += 1;
        let seq_no = *seq;
        let head = format!("#{seq_no} {} | {event}", now_hms());
        let line = if detail.is_empty() { head } else { format!("{head} | {detail}") };
        if !s.logs.contains_key(&task_id) {
            s.order.push_back(task_id);
            while s.order.len() > MAX_TASKS {
                if let Some(oldest) = s.order.pop_front() {
                    s.logs.remove(&oldest);
                    s.seqs.remove(&oldest);
                }
            }
        }
        let deque = s.logs.entry(task_id).or_default();
        deque.push_back(line);
        while deque.len() > MAX_ENTRIES_PER_TASK {
            deque.pop_front();
        }
    }
}

/// 某任务全部日志行（时间正序），供调试页实时跟随。
pub fn entries(task_id: i64) -> Vec<String> {
    state()
        .lock()
        .ok()
        .and_then(|s| s.logs.get(&task_id).map(|d| d.iter().cloned().collect()))
        .unwrap_or_default()
}

/// 任务被删除时丢掉它的事件（留着也永远不会再被查看）。
pub fn drop(task_id: i64) {
    if let Ok(mut s) = state().lock() {
        s.logs.remove(&task_id);
        s.seqs.remove(&task_id);
        s.order.retain(|id| *id != task_id);
    }
}

/// 清空全部日志。
pub fn clear() {
    if let Ok(mut s) = state().lock() {
        s.logs.clear();
        s.seqs.clear();
        s.order.clear();
    }
}

/// 网络特征串（便宜）：当前代理模式 + 活动网卡名。变化即说明换了网络。
pub fn network_signature() -> String {
    environment_snapshot()
}

/// 环境快照文本（版本 / 平台 / 代理；不含直链与 Cookie）。
pub fn environment_snapshot() -> String {
    let settings = crate::settings::SettingsRepository::new();
    let proxy_text = match settings.proxy_mode().as_str() {
        crate::settings::PROXY_MODE_SYSTEM => "系统代理".to_string(),
        crate::settings::PROXY_MODE_MANUAL => {
            format!("手动 {}:{}", settings.proxy_host(), settings.proxy_port())
        }
        _ => "直连".to_string(),
    };
    format!(
        "版本={} 系统={} {} 代理={}",
        crate::APP_VERSION,
        std::env::consts::OS,
        std::env::consts::ARCH,
        proxy_text
    )
}

/// 该任务的**完整下载日志**文本：应用信息 + 任务原始字段（直链不写入）+ 事件流。
fn build_export_text(task: &crate::db::DownloadTaskEntity) -> String {
    let mut out = String::new();
    out.push_str("云析 YunX-Desktop 下载调试日志\n");
    out.push_str(&format!("导出时间：{}\n", chrono::Local::now().format("%Y-%m-%d %H:%M:%S")));
    out.push_str(&format!("应用版本：{}\n", crate::APP_VERSION));
    out.push_str(&format!("系统：{} {} ({})\n", std::env::consts::OS, std::env::consts::FAMILY, std::env::consts::ARCH));
    out.push('\n');
    out.push_str("========== 任务信息 ==========\n");
    out.push_str(&format!("任务 id：{}\n", task.id));
    out.push_str(&format!("文件名：{}\n", task.file_name));
    out.push_str(&format!("状态：{}\n", crate::db::DownloadTaskEntity::status_text(task.status)));
    out.push_str(&format!("平台：{}\n", if task.platform.is_empty() { "-" } else { &task.platform }));
    out.push_str(&format!("总大小：{} 字节\n", task.total_size));
    out.push_str(&format!("已下载：{} 字节\n", task.downloaded_size));
    out.push_str(&format!("平均速度：{} B/s\n", task.avg_speed));
    out.push_str(&format!("执行器：{}\n", if task.engine_task_id.is_empty() { "内置分片下载器" } else { &task.engine_task_id }));
    // 直链与 Cookie 绝不写入导出文本
    out.push_str(&format!("保存路径：{}\n", if task.save_path.is_empty() { "-" } else { &task.save_path }));
    if !task.error_msg.is_empty() {
        out.push_str(&format!("失败原因：{}\n", task.error_msg));
    }
    out.push('\n');
    out.push_str("========== 事件流（主要变更节点 / 错误节点）==========\n");
    let list = entries(task.id);
    if list.is_empty() {
        out.push_str("（无：任务创建时「下载调试」未开启）\n");
    } else {
        for line in list {
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

/// 导出某任务完整日志到 `<缓存目录>/logs`；返回写出的文件路径。
pub fn export_to_file(task_id: i64) -> Option<PathBuf> {
    let task = crate::db::global().task_get(task_id).ok().flatten()?;
    let dir = crate::context::cache_dir().join(EXPORT_DIR);
    std::fs::create_dir_all(&dir).ok()?;
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let file = dir.join(format!("yunx_download_debug_{task_id}_{stamp}.txt"));
    std::fs::write(&file, build_export_text(&task)).ok()?;
    Some(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 全局状态测试必须串行。
    static LOG_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn record_and_entries() {
        let _guard = LOG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_enabled(true);
        log(1, "入队", "平台=quark 文件名=a.bin");
        log(1, "分片规划", "分片数=8");
        log(2, "开始/恢复", "");
        let entries1 = entries(1);
        assert_eq!(entries1.len(), 2);
        assert!(entries1[0].contains("#1") && entries1[0].contains("入队"));
        assert!(entries1[0].contains("平台=quark"));
        assert!(entries1[1].contains("#2") && entries1[1].contains("分片规划"));
        assert_eq!(entries(2).len(), 1);
        assert_eq!(entries(999).len(), 0);
        // 删除任务丢事件
        drop(1);
        assert_eq!(entries(1).len(), 0);
        // 关闭即清空且不再记录
        set_enabled(false);
        assert!(entries(2).is_empty());
        log(2, "暂停", "");
        assert!(entries(2).is_empty());
        assert!(!is_enabled());
    }

    #[test]
    fn bounded_ring_buffer() {
        let _guard = LOG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_enabled(true);
        for i in 0..(MAX_ENTRIES_PER_TASK + 50) {
            log(77, "事件", &format!("i={i}"));
        }
        let list = entries(77);
        assert_eq!(list.len(), MAX_ENTRIES_PER_TASK);
        // 丢最旧：第一条应是第 51 条之后的事件
        assert!(list[0].contains(&format!("i={}", 50)));
        set_enabled(false);
    }

    #[test]
    fn environment_snapshot_has_proxy() {
        let snapshot = environment_snapshot();
        assert!(snapshot.contains("代理="));
        assert!(snapshot.contains(crate::APP_VERSION));
    }
}
