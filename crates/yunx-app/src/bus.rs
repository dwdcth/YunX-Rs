use std::collections::VecDeque;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use cpui::Waker;
use yunx_core::{
    AccountEntry, AnnouncementDetailResult, AnnouncementItem, AppSettings, BatchTask, BookmarkItem,
    CloudListResult, CloudQuota, DebugInfo, DirectLinkResult, DownloadTask, GithubResolveResult,
    LinkHistoryItem, ShareDetail, ShareFile, StorageMigrateResult, UpdateInfo, VideoAccount,
    VideoParseResult,
};
use yunx_downloadd::{Aria2StatusInfo, MagnetInfo, SubmitResult, Task as NormalTask};
use yunx_host::{HookRequest, ImportResult, ImportStatus};
use yunx_pluginsys::{ParseResult as PluginParseResult, Plugin};

#[derive(Clone)]
pub struct UiBus {
    tx: mpsc::Sender<AppMsg>,
    waker: Waker,
}

/// #9：共享任务池常驻工作线程数（6–8 区间取上限——1s 级下载状态轮询等高频短任务
/// 密集时留足并发余量，个别慢任务（网络抖动）也不至于饿死队列）
const POOL_WORKERS: usize = 8;

/// 装箱的后台作业（闭包捕获各自需要的 UiBus 克隆等状态）
type Job = Box<dyn FnOnce() + Send + 'static>;

/// 任务池共享状态（FIFO 队列 + 关停标记，配 Condvar 通知取活）
struct PoolState {
    jobs: VecDeque<Job>,
    shutdown: bool,
}

struct PoolInner {
    state: Mutex<PoolState>,
    cv: Condvar,
}

/// 常驻有界后台任务池：固定数量工作线程共享一条任务队列，
/// 替代旧的「每次 spawn 新建 OS 线程」（1s 轮询期每秒建/销毁一个 OS 线程）。
struct TaskPool {
    inner: Arc<PoolInner>,
}

impl TaskPool {
    /// 进程级单例（首次投递任务时建池；工作线程随进程退出一并回收）
    fn global() -> &'static TaskPool {
        static POOL: OnceLock<TaskPool> = OnceLock::new();
        POOL.get_or_init(|| {
            let inner = Arc::new(PoolInner {
                state: Mutex::new(PoolState {
                    jobs: VecDeque::new(),
                    shutdown: false,
                }),
                cv: Condvar::new(),
            });
            for _ in 0..POOL_WORKERS {
                let worker_inner = inner.clone();
                // 单个线程创建失败仅降级并发度，不影响正确性（任务仍会被其余线程取走）
                let _ = std::thread::Builder::new()
                    .name("yunx-ui-worker".to_string())
                    .spawn(move || worker_loop(worker_inner));
            }
            TaskPool { inner }
        })
    }

    /// 投递任务（队列不设上限：本应用投递速率远低于消费速率，无需背压）
    fn submit(&self, job: Job) {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.shutdown {
            return;
        }
        st.jobs.push_back(job);
        drop(st);
        self.inner.cv.notify_one();
    }
}

/// 工作线程主循环：取活 → 执行 → 循环；队列空则挂起在 Condvar 上（零 CPU 占用）
fn worker_loop(inner: Arc<PoolInner>) {
    loop {
        let job = {
            let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = st.jobs.pop_front() {
                    break job;
                }
                if st.shutdown {
                    return;
                }
                st = inner.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        };
        // 捕获单个任务 panic，防止常驻工作线程异常退出导致池缩容
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
    }
}

impl UiBus {
    pub fn new(tx: mpsc::Sender<AppMsg>, waker: Waker) -> Self {
        Self { tx, waker }
    }

    pub fn send(&self, msg: AppMsg) {
        if self.tx.send(msg).is_ok() {
            self.waker.wake();
        }
    }

    /// 投递后台任务到常驻任务池（#9：签名与语义保持不变，零调用点改动）。
    /// 池内 8 个工作线程共享 FIFO 队列；已知会长时间阻塞的任务请改用
    /// [`UiBus::spawn_dedicated`]，避免占住池内线程饿死高频短任务。
    pub fn spawn<F>(&self, f: F)
    where
        F: FnOnce(UiBus) + Send + 'static,
    {
        let bus = self.clone();
        TaskPool::global().submit(Box::new(move || f(bus)));
    }

    /// #9：已知长阻塞任务（浏览器交互登录、原版数据迁移导入）走独立 OS 线程，
    /// 不占用共享池；公共 [`UiBus::spawn`] 语义保持不变。
    pub fn spawn_dedicated<F>(&self, f: F)
    where
        F: FnOnce(UiBus) + Send + 'static,
    {
        let bus = self.clone();
        let _ = std::thread::Builder::new()
            .name("yunx-ui-dedicated".to_string())
            .spawn(move || f(bus));
    }
}

pub enum AppMsg {
    Toast { text: String, kind: ToastKind },
    LegacyStatus(ImportStatus),
    LegacyDecided(ImportResult),
    VersionLoaded(String),
    SettingsLoaded(AppSettings),
    /// KV 持久化的 UI 偏好（紧凑密度 / Esc 隐藏到托盘 / 自启动 / 静默启动 / 桌面快捷方式），随 load_settings 一并读回
    UiPrefsLoaded {
        compact: bool,
        esc_hide: bool,
        launch_at_login: bool,
        launch_minimized: bool,
        desktop_shortcut: bool,
    },
    AutostartSetDone {
        seq: u64,
        enabled: bool,
        result: Result<(), String>,
    },
    #[cfg(not(target_os = "macos"))]
    DesktopShortcutSetDone {
        seq: u64,
        enabled: bool,
        result: Result<(), String>,
    },
    DownloadsLoaded {
        cloud: Vec<DownloadTask>,
        normal: Vec<NormalTask>,
        merge_percent: i32,
        aria2: Aria2StatusInfo,
        batches: Vec<BatchTask>,
    },
    NormalSubmitResult {
        source: String,
        save_dir: String,
        result: Result<SubmitResult, String>,
    },
    DebugInfoLoaded(Result<DebugInfo, String>),
    DebugExported(Result<String, String>),
    DirectLinkLoaded(Result<DirectLinkResult, String>),
    ShareResolved(Result<ShareDetail, String>),
    ShareSubdirLoaded {
        dir_fid: String,
        name: String,
        files: Result<Vec<ShareFile>, String>,
    },
    ShareTransferDone(Result<String, String>),
    GithubResolved(Result<GithubResolveResult, String>),
    PluginParseDone {
        plugin_name: String,
        result: Result<PluginParseResult, String>,
    },
    PluginsLoaded {
        plugins: Vec<Plugin>,
        warnings: Vec<String>,
    },
    MagnetResolved(Result<MagnetInfo, String>),
    MagnetSubmitted(Result<String, String>),
    HistoryLoaded(Vec<LinkHistoryItem>),
    BookmarksLoaded(Vec<BookmarkItem>),
    AccountsLoaded(Vec<AccountEntry>),
    QuotasLoaded(std::collections::HashMap<String, Option<CloudQuota>>),
    CloudListLoaded {
        platform: String,
        push_crumb: Option<(String, String)>,
        result: Result<CloudListResult, String>,
    },
    DirPickerLoaded {
        push_crumb: Option<(String, String)>,
        result: Result<CloudListResult, String>,
    },
    CloudShareCreated(Result<String, String>),
    CloudActionDone(Result<String, String>),
    VideoAccountsLoaded(Vec<VideoAccount>),
    VideoParsed(Result<VideoParseResult, String>),
    AnnouncementsLoaded {
        items: Vec<AnnouncementItem>,
    },
    AnnouncementDetail(Result<AnnouncementDetailResult, String>),
    UpdateChecked(Result<UpdateInfo, String>),
    HostStatusLoaded(serde_json::Value),
    TrackersFetched(Result<String, String>),
    StorageMigrated(StorageMigrateResult),
    EncryptionApplied(Result<String, String>),
    AuthBackupDone(Result<String, String>),
    BrowserLoginStatus {
        status: String,
    },
    BrowserLoginDone {
        platform: String,
        is_video: bool,
        result: Result<String, String>,
    },
    AccountVerifyDone {
        platform: String,
        is_video: bool,
        result: Result<(), String>,
    },
    ClipboardLink(String),
    DownloadCompleted(String),
    BridgeHook(HookRequest),
    BridgePort(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warning,
    Error,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// 测试用空 UiBus（Waker 空实现；测试闭包不依赖 send 回包）
    fn noop_bus() -> UiBus {
        let (tx, _rx) = mpsc::channel();
        UiBus::new(tx, Waker::new(|| {}))
    }

    /// #9：并发投递 N 个任务必须全部被执行且仅执行一次
    #[test]
    fn pool_completes_all_enqueued_tasks() {
        let bus = noop_bus();
        let total = 64usize;
        let ran = Arc::new(AtomicUsize::new(0));
        let (done_tx, done_rx) = mpsc::channel::<()>();
        for _ in 0..total {
            let ran = ran.clone();
            let tx = done_tx.clone();
            bus.spawn(move |_b| {
                ran.fetch_add(1, Ordering::Relaxed);
                tx.send(()).ok();
            });
        }
        drop(done_tx);
        for _ in 0..total {
            done_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("并发任务应全部完成");
        }
        assert_eq!(ran.load(Ordering::Relaxed), total, "每个任务应恰好执行一次");
    }

    /// #9：一个长阻塞任务占住池内一个线程时，后续短任务不应被饿死
    #[test]
    fn long_running_task_does_not_starve_short_tasks() {
        let bus = noop_bus();
        // 长任务：先上报「已被某工作线程取走」，再等待释放信号（模拟浏览器交互登录）
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        bus.spawn(move |_b| {
            started_tx.send(()).ok();
            let _ = release_rx.recv_timeout(Duration::from_secs(30));
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("长任务应已被某个工作线程取走并开始执行");
        // 同池随后投递的短任务应立即被其余线程执行
        let (short_tx, short_rx) = mpsc::channel::<()>();
        bus.spawn(move |_b| {
            short_tx.send(()).ok();
        });
        short_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("一个长阻塞任务不应饿死后续短任务");
        release_tx.send(()).ok();
    }
}
