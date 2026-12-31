use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::time::{Duration, Instant};

use cpui::{
    App, AppControl, IconName, Key, Locale, Options, Shortcut, Sizing, Style, ToastPosition, Ui,
    Window,
};
use cpui_desktop::{SingleInstance, Tray, TrayEvent, TrayItem, TrayMenu};
use cpui_notify::{Notification, Notifications};
use yunx_core::{
    AccountEntry, AnnouncementDetailResult, AnnouncementItem, AppSettings, BatchTask, BookmarkItem,
    CloudQuota, CoreClient, DebugInfo, DirectLinkResult, DownloadTask, GithubAsset,
    GithubResolveResult, LinkHistoryItem, ShareDetail, ShareFile, UpdateInfo, VideoAccount,
    VideoParseResult, json_error, json_ok,
};
use yunx_downloadd::{Aria2StatusInfo, IfExists, MagnetInfo, Manager as NormalManager, Task as NormalTask};
use yunx_host::{BrowserBridge, HookRequest, ImportStatus};
use yunx_pluginsys::{Manager as PluginManager, ParseResult as PluginParseResult, Plugin};

use crate::bus::{AppMsg, ToastKind, UiBus};
use crate::platform;
pub use crate::platform::APP_ID;
use crate::theme::{
    brand_logo, build_theme, fallback_tray_icon, fmt_speed, load_app_icon,
};
use crate::views;

/// 全应用所有对话框 key（#16 Esc 隐藏判定：任一打开或本帧刚被 Esc 关闭时绝不隐藏主窗口）
const DIALOG_KEYS: &[&str] = &[
    "add_bookmark_modal",
    "add_normal_dl_modal",
    "announcements_modal",
    "bridge_hook_modal",
    "clear_completed_dialog",
    "created_share_modal",
    "debug_modal",
    "delete_task_confirm",
    "direct_link_modal",
    "dir_picker_modal",
    "dl_conflict_modal",
    "drive_delete_confirm",
    "drive_mkdir_modal",
    "drive_rename_modal",
    "drive_share_modal",
    "history_modal",
    "legacy_import_modal",
    "login_modal",
    "magnet_picker_modal",
    "shutdown_modal",
    "video_accounts_modal",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Resolve,
    Drive,
    Video,
    Download,
    Bookmarks,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadFilter {
    All,
    Active,
    Done,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    Appearance,
    Download,
    Network,
    Accounts,
    Plugins,
    Storage,
    About,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginTab {
    BrowserCdp,
    Cookie,
    Password,
}

#[derive(Debug, Clone)]
pub struct PendingNormalSubmit {
    pub source: String,
    pub save_dir: String,
    pub existing_path: String,
}

/// 「删除」二次确认框挂起的任务（#4：仅移除记录 / 连同本地文件删除）
#[derive(Debug, Clone)]
pub struct PendingTaskDelete {
    pub is_cloud: bool,
    pub id: i64,
    pub name: String,
    pub save_path: String,
}

/// #9：refresh_downloads 在飞标记的 panic 安全复位守卫（任务闭包任何退出路径都清标记）
struct RefreshGuard(Arc<AtomicBool>);

impl Drop for RefreshGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// #9：DownloadsLoaded 数据摘要——任务 id/status/进度/速度等 UI 可见字段的 64 位
/// 指纹（DefaultHasher，仅进程内比较用）。摘要未变化则不递增缓存版本，
/// 避免静止状态下的轮询回包引起视图缓存重建与 UI 状态抖动。
fn downloads_digest(
    cloud: &[DownloadTask],
    normal: &[NormalTask],
    merge_percent: i32,
    aria2: &Aria2StatusInfo,
    batches: &[BatchTask],
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    cloud.len().hash(&mut h);
    for c in cloud {
        (
            c.task_id,
            &c.file_name,
            c.status,
            &c.status_text,
            c.total,
            c.downloaded,
            c.speed,
            c.remain_millis,
            &c.save_path,
            &c.platform,
            &c.error,
        )
            .hash(&mut h);
    }
    normal.len().hash(&mut h);
    for n in normal {
        (
            n.id,
            &n.engine,
            &n.url,
            &n.name,
            &n.save_path,
            n.size,
            n.downloaded,
            n.speed,
            &n.status,
            &n.err,
        )
            .hash(&mut h);
    }
    merge_percent.hash(&mut h);
    (aria2.running, &aria2.version, aria2.port, &aria2.bin_path, aria2.found).hash(&mut h);
    batches.len().hash(&mut h);
    for b in batches {
        (&b.id, &b.title, b.total, b.done, b.failed).hash(&mut h);
    }
    h.finish()
}

/// #5：托盘 Tooltip 纯函数——空闲 / 进行中任务数 + 总速度 / 自动关机倒计时。
/// 只读内存统计拼串（速度复用 [`fmt_speed`] 的 1024 进制格式），无任何 I/O。
/// update() 每轮调用，仅当返回值与上次不同才真正下发 `set_tooltip`。
fn format_tray_tooltip(active: usize, speed_bps: i64, shutdown_left_secs: Option<i64>) -> String {
    let app_name = platform::app_display_name();
    let mut tip = if active == 0 {
        format!("{app_name} · 空闲")
    } else if speed_bps > 0 {
        format!("{app_name} · {active} 个进行中 · {}", fmt_speed(speed_bps))
    } else {
        // 有进行中任务但暂无速度（等待/排队中）：省略速度段，避免「· —」噪音
        format!("{app_name} · {active} 个进行中")
    };
    if let Some(left) = shutdown_left_secs
        && left > 0
    {
        // 倒计时自适应粒度：现有自动关机倒计时最长 60s，秒级展示才诚实；
        // 更长（未来扩展）时升为「M 分」（向上取整）/「H 时 M 分」
        let eta = if left >= 3600 {
            format!("{} 时 {} 分", left / 3600, (left % 3600) / 60)
        } else if left >= 60 {
            format!("{} 分", (left + 59) / 60)
        } else {
            format!("{left} 秒")
        };
        tip.push_str(&format!(" · 将在 {eta}后关机"));
    }
    tip
}

pub struct YunxApp {
    // Runtime handles (None in headless Offscreen demo mode)
    pub core: Option<CoreClient>,
    pub normal_dl: Option<Arc<NormalManager>>,
    pub plugins: Option<Arc<Mutex<PluginManager>>>,
    pub browser_path_shared: Option<Arc<RwLock<Option<String>>>>,
    pub web_server: Option<yunx_web::WebServerHandle>,
    single_instance: Option<SingleInstance>,
    tray: Option<Tray>,
    tray_tried: bool,
    /// #5：最近一次下发到托盘的 Tooltip 文本——update() 每轮重算，
    /// 仅当新串与上次不同才真正调用 `tray.set_tooltip`（静止状态零系统调用）
    last_tray_tooltip: String,
    notifications: Option<Notifications>,
    bridge: Option<Arc<BrowserBridge>>,
    pub bus: Option<UiBus>,
    rx: Option<mpsc::Receiver<AppMsg>>,
    bg_started: bool,
    main_closed_to_tray: bool,
    pub background_hold: bool,
    should_quit: bool,
    trim_heap_pending: bool,
    esc_hide_pending: bool,
    reopen_main: bool,
    reopen_main_token: Option<String>,
    last_theme_key: Option<(bool, u32, bool)>,
    last_refresh: Instant,
    last_countdown_tick: Instant,
    was_downloading: bool,

    // ---- #9/#10 性能：轮询防重入 + 数据版本/视图缓存 ----
    /// refresh_downloads 在飞标记（上一轮未回包前跳过新一轮，防重入堆积）
    downloads_refresh_inflight: Arc<AtomicBool>,
    /// 上一次 DownloadsLoaded 的数据摘要（64 位指纹），未变化则不递增缓存版本
    downloads_digest: u64,

    // Navigation & UI state
    pub active_tab: Tab,
    pub settings_tab: SettingsTab,
    pub compact_mode: bool,
    /// #16：按 Esc 隐藏到托盘（KV ui.escHideToTray，默认开）
    pub esc_hide_to_tray: bool,
    /// #16：本帧是否有文本输入聚焦（各视图上报，Esc 判定用；每帧开头清零）
    pub text_editing: bool,
    pub launch_at_login: bool,
    pub launch_minimized: bool,
    ui_prefs_loaded: bool,
    autostart_seq: u64,
    autostart_committed: bool,
    autostart_pending_toggle: bool,
    autostart_desired: Arc<std::sync::Mutex<(u64, bool, bool)>>,
    #[cfg(not(target_os = "macos"))]
    pub desktop_shortcut_enabled: bool,
    #[cfg(not(target_os = "macos"))]
    pub desktop_shortcut_synced: bool,
    #[cfg(not(target_os = "macos"))]
    desktop_shortcut_seq: u64,
    #[cfg(not(target_os = "macos"))]
    desktop_shortcut_committed: bool,
    #[cfg(not(target_os = "macos"))]
    desktop_shortcut_desired: Arc<std::sync::Mutex<(u64, bool)>>,
    #[cfg(unix)]
    pub autostart_synced: bool,
    pub drive_table_selected: Option<usize>,
    pub share_table_selected: Option<usize>,
    pub version: String,
    pub busy: bool,
    pub pending_toasts: Vec<(String, ToastKind)>,

    // Core data
    pub settings: AppSettings,
    pub host_status: serde_json::Value,
    pub bridge_port: u16,
    pub accounts: Vec<AccountEntry>,
    /// 轨道C：百度 Cookie 凭证健康度（BDUSS 存在, STOKEN 存在）——只读存在性布尔缓存，
    /// 绝不保存/输出 Cookie 原文；None = 尚未探测（或核心未初始化/未登录）。
    pub baidu_cred_health: Option<(bool, bool)>,
    pub quotas: HashMap<String, Option<CloudQuota>>,
    pub video_accounts: Vec<VideoAccount>,
    pub plugins_list: Vec<Plugin>,
    /// 插件列表数据版本：PluginsLoaded 替换列表时 +1（resolve 路由识别缓存键，#10）
    pub plugins_version: u64,
    /// 解析输入识别缓存（#10：键命中免每帧重跑 detect_route）
    pub(crate) resolve_route_cache: views::resolve::RouteCache,

    // Resolve page state
    pub resolve_input: String,
    pub resolve_pwd: String,
    pub clipboard_suggestion: Option<String>,
    pub share_detail: Option<ShareDetail>,
    pub share_files: Vec<ShareFile>,
    pub share_crumbs: Vec<(String, String)>,
    pub share_selected: HashSet<usize>,
    pub share_filter: String,
    pub share_sort: Option<cpui::Sort>,
    pub share_files_version: u64,
    pub(crate) share_view_cache: views::resolve::ShareViewCache,
    pub github_result: Option<GithubResolveResult>,
    pub plugin_result: Option<(String, PluginParseResult)>,
    pub direct_link_result: Option<DirectLinkResult>,
    pub history: Vec<LinkHistoryItem>,
    pub magnet_resolving: bool,
    pub magnet_info: Option<MagnetInfo>,
    pub magnet_selected: HashSet<i32>,
    pub show_magnet_modal: bool,

    // Drive page state
    pub drive_platform: String,
    pub drive_dir_fid: String,
    pub drive_crumbs: Vec<(String, String)>,
    pub drive_files: Vec<ShareFile>,
    pub drive_selected: HashSet<usize>,
    pub drive_filter: String,
    pub drive_sort: Option<cpui::Sort>,
    pub drive_loading: bool,
    /// 网盘目录数据版本：CloudListLoaded 替换文件列表时 +1（视图过滤缓存键，#10）
    pub drive_files_version: u64,
    /// 网盘目录过滤结果缓存（#10：键命中整帧复用）
    pub(crate) drive_view_cache: views::drive::DriveViewCache,
    pub mkdir_name: String,
    pub rename_target: Option<ShareFile>,
    pub rename_new_name: String,
    pub share_create_title: String,
    pub share_create_pass: String,
    pub created_share_url: Option<String>,
    pub show_created_share_modal: bool,

    // Video page state
    pub video_input: String,
    pub video_busy: bool,
    pub video_quality: String,
    pub video_mode: String,
    pub video_result: Option<VideoParseResult>,

    // Download page state
    pub download_filter: DownloadFilter,
    pub cloud_tasks: Vec<DownloadTask>,
    pub normal_tasks: Vec<NormalTask>,
    pub merge_percent: i32,
    pub aria2_status: Aria2StatusInfo,
    pub batches: Vec<BatchTask>,
    /// 下载数据版本：DownloadsLoaded 摘要变化时 +1（视图缓存键之一，#10）
    pub downloads_cache_version: u64,
    /// 下载页合并/排序/过滤结果缓存（#10：键命中整帧复用）
    pub(crate) dl_view_cache: views::download::DownloadViewCache,
    pub normal_dl_input: String,
    pub normal_dl_dir: String,
    pub pending_normal_conflict: Option<PendingNormalSubmit>,
    pub show_conflict_modal: bool,
    pub debug_info: Option<DebugInfo>,
    pub debug_export_path: String,
    pub shutdown_countdown: Option<i32>,
    pub show_shutdown_modal: bool,
    /// 任务名模糊过滤（云盘 + 普通下载共用，#7）
    pub download_search: String,
    /// 「删除」二次确认挂起任务（#4）
    pub pending_task_delete: Option<PendingTaskDelete>,

    // Bookmarks page state
    pub bookmarks: Vec<BookmarkItem>,
    pub bm_filter_cat: String,
    pub bm_search: String,
    pub bm_new_link: String,
    pub bm_new_title: String,
    pub bm_new_pwd: String,
    pub bm_new_cat: String,
    /// 收藏数据版本：BookmarksLoaded 替换列表时 +1（视图过滤缓存键，#10）
    pub bookmarks_version: u64,
    /// 收藏分类/过滤结果缓存（#10：键命中整帧复用）
    pub(crate) bm_view_cache: views::bookmarks::BmViewCache,

    // Settings draft state
    pub aria2_path_draft: String,
    pub aria2_path_autofilled: bool,
    pub ffmpeg_path_draft: String,
    pub ffmpeg_path_autofilled: bool,
    pub ffplay_path_draft: String,
    pub ffplay_path_autofilled: bool,
    pub browser_path_draft: String,
    pub browser_path_autofilled: bool,
    /// 默认保存目录草稿（#1：持久绑定输入框，防每帧重建弹回输入）
    pub download_dir_draft: String,
    pub download_dir_autofilled: bool,
    /// 手动代理端口草稿（#2：可自由删空，应用时再解析）
    pub proxy_port_draft: String,
    pub proxy_port_synced: bool,
    /// 全局限速自定义输入草稿，单位 MB/s（#8）
    pub speed_limit_draft: String,
    pub speed_limit_synced: bool,
    pub migrate_target_dir: String,
    pub auth_backup_path: String,
    pub auth_backup_pwd: String,
    pub plugin_url_draft: String,
    pub update_info: Option<UpdateInfo>,

    // Embedded remote WebUI state
    pub web_bind_draft: String,
    pub web_password_draft: String,
    pub web_download_root_draft: String,
    pub web_running_url: Option<String>,
    pub web_effective_password: Option<String>,

    // Global modals state
    pub show_login_modal: bool,
    pub close_login_modal: bool,
    pub login_platform: String,
    pub login_is_video: bool,
    pub login_new_account: bool,
    pub login_tab: LoginTab,
    pub login_in_progress: bool,
    pub login_failed: bool,
    pub login_status: String,
    pub login_cancel: Option<Arc<AtomicBool>>,
    pub login_cookie_input: String,
    pub login_account_input: String,
    pub login_password_input: String,

    pub legacy_status: Option<ImportStatus>,
    pub show_legacy_modal: bool,

    pub bridge_hook_queue: Vec<HookRequest>,
    pub show_bridge_modal: bool,

    pub dir_picker_for_share: bool,
    pub dir_picker_platform: String,
    pub dir_picker_fid: String,
    pub dir_picker_crumbs: Vec<(String, String)>,
    pub dir_picker_files: Vec<ShareFile>,

    pub announcements: Vec<AnnouncementItem>,
    pub announcement_detail: Option<AnnouncementDetailResult>,
}

impl YunxApp {
    pub fn new(
        core: CoreClient,
        normal_dl: Arc<NormalManager>,
        plugins: Arc<Mutex<PluginManager>>,
        browser_path_shared: Arc<RwLock<Option<String>>>,
        single_instance: Option<SingleInstance>,
    ) -> Self {
        let mut app = Self::base_empty();
        app.core = Some(core);
        app.normal_dl = Some(normal_dl);
        app.plugins = Some(plugins);
        app.browser_path_shared = Some(browser_path_shared);
        app.single_instance = single_instance;
        app
    }

    pub fn base_empty() -> Self {
        Self {
            core: None,
            normal_dl: None,
            plugins: None,
            browser_path_shared: None,
            web_server: None,
            single_instance: None,
            tray: None,
            tray_tried: false,
            last_tray_tooltip: String::new(),
            notifications: None,
            bridge: None,
            bus: None,
            rx: None,
            bg_started: false,
            main_closed_to_tray: false,
            background_hold: false,
            should_quit: false,
            trim_heap_pending: false,
            esc_hide_pending: false,
            reopen_main: false,
            reopen_main_token: None,
            last_theme_key: None,
            last_refresh: Instant::now() - Duration::from_secs(10),
            last_countdown_tick: Instant::now(),
            was_downloading: false,
            downloads_refresh_inflight: Arc::new(AtomicBool::new(false)),
            // 初值 MAX：保证首次 DownloadsLoaded 必然递增数据版本
            downloads_digest: u64::MAX,
            active_tab: Tab::Resolve,
            settings_tab: SettingsTab::Appearance,
            compact_mode: false,
            esc_hide_to_tray: true,
            text_editing: false,
            launch_at_login: false,
            launch_minimized: false,
            ui_prefs_loaded: false,
            autostart_seq: 0,
            autostart_committed: false,
            autostart_pending_toggle: false,
            autostart_desired: Arc::new(std::sync::Mutex::new((0, false, false))),
            #[cfg(not(target_os = "macos"))]
            desktop_shortcut_enabled: false,
            #[cfg(not(target_os = "macos"))]
            desktop_shortcut_synced: false,
            #[cfg(not(target_os = "macos"))]
            desktop_shortcut_seq: 0,
            #[cfg(not(target_os = "macos"))]
            desktop_shortcut_committed: false,
            #[cfg(not(target_os = "macos"))]
            desktop_shortcut_desired: Arc::new(std::sync::Mutex::new((0, false))),
            #[cfg(unix)]
            autostart_synced: false,
            drive_table_selected: None,
            share_table_selected: None,
            version: env!("CARGO_PKG_VERSION").to_string(),
            busy: false,
            pending_toasts: Vec::new(),
            settings: AppSettings::default(),
            host_status: serde_json::json!({}),
            bridge_port: 0,
            accounts: Vec::new(),
            baidu_cred_health: None,
            quotas: HashMap::new(),
            video_accounts: Vec::new(),
            plugins_list: Vec::new(),
            plugins_version: 0,
            resolve_route_cache: views::resolve::RouteCache::default(),
            resolve_input: String::new(),
            resolve_pwd: String::new(),
            clipboard_suggestion: None,
            share_detail: None,
            share_files: Vec::new(),
            share_crumbs: Vec::new(),
            share_selected: HashSet::new(),
            share_filter: String::new(),
            share_sort: Some(cpui::Sort::ascending(views::drive::COL_NAME)),
            share_files_version: 0,
            share_view_cache: views::resolve::ShareViewCache::default(),
            github_result: None,
            plugin_result: None,
            direct_link_result: None,
            history: Vec::new(),
            magnet_resolving: false,
            magnet_info: None,
            magnet_selected: HashSet::new(),
            show_magnet_modal: false,
            drive_platform: "quark".to_string(),
            drive_dir_fid: "0".to_string(),
            drive_crumbs: Vec::new(),
            drive_files: Vec::new(),
            drive_selected: HashSet::new(),
            drive_filter: String::new(),
            drive_sort: Some(cpui::Sort::ascending(views::drive::COL_NAME)),
            drive_loading: false,
            drive_files_version: 0,
            drive_view_cache: views::drive::DriveViewCache::default(),
            mkdir_name: String::new(),
            rename_target: None,
            rename_new_name: String::new(),
            share_create_title: String::new(),
            share_create_pass: String::new(),
            created_share_url: None,
            show_created_share_modal: false,
            video_input: String::new(),
            video_busy: false,
            video_quality: String::new(),
            video_mode: "merge".to_string(),
            video_result: None,
            download_filter: DownloadFilter::All,
            cloud_tasks: Vec::new(),
            normal_tasks: Vec::new(),
            merge_percent: 0,
            aria2_status: Aria2StatusInfo::default(),
            batches: Vec::new(),
            downloads_cache_version: 0,
            dl_view_cache: views::download::DownloadViewCache::default(),
            normal_dl_input: String::new(),
            normal_dl_dir: String::new(),
            pending_normal_conflict: None,
            show_conflict_modal: false,
            debug_info: None,
            debug_export_path: String::new(),
            shutdown_countdown: None,
            show_shutdown_modal: false,
            download_search: String::new(),
            pending_task_delete: None,
            bookmarks: Vec::new(),
            bm_filter_cat: String::new(),
            bm_search: String::new(),
            bm_new_link: String::new(),
            bm_new_title: String::new(),
            bm_new_pwd: String::new(),
            bm_new_cat: String::new(),
            bookmarks_version: 0,
            bm_view_cache: views::bookmarks::BmViewCache::default(),
            aria2_path_draft: String::new(),
            aria2_path_autofilled: false,
            ffmpeg_path_draft: String::new(),
            ffmpeg_path_autofilled: false,
            ffplay_path_draft: String::new(),
            ffplay_path_autofilled: false,
            browser_path_draft: String::new(),
            browser_path_autofilled: false,
            download_dir_draft: String::new(),
            download_dir_autofilled: false,
            proxy_port_draft: String::new(),
            proxy_port_synced: false,
            speed_limit_draft: String::new(),
            speed_limit_synced: false,
            migrate_target_dir: String::new(),
            auth_backup_path: String::new(),
            auth_backup_pwd: String::new(),
            plugin_url_draft: String::new(),
            update_info: None,
            web_bind_draft: "127.0.0.1:8787".to_string(),
            web_password_draft: String::new(),
            web_download_root_draft: String::new(),
            web_running_url: None,
            web_effective_password: None,
            show_login_modal: false,
            close_login_modal: false,
            login_platform: "quark".to_string(),
            login_is_video: false,
            login_new_account: false,
            login_tab: LoginTab::BrowserCdp,
            login_in_progress: false,
            login_failed: false,
            login_status: String::new(),
            login_cancel: None,
            login_cookie_input: String::new(),
            login_account_input: String::new(),
            login_password_input: String::new(),
            legacy_status: None,
            show_legacy_modal: false,
            bridge_hook_queue: Vec::new(),
            show_bridge_modal: false,
            dir_picker_for_share: false,
            dir_picker_platform: String::new(),
            dir_picker_fid: "0".to_string(),
            dir_picker_crumbs: Vec::new(),
            dir_picker_files: Vec::new(),
            announcements: Vec::new(),
            announcement_detail: None,
        }
    }

    pub fn main_window_options() -> Options {
        let mut opts = Options::new(platform::app_display_name())
            .app_id(APP_ID)
            .size(1240, 800)
            .min_size(960, 620)
            .locale(Locale::zh_cn());
        if let Some(icon) = load_app_icon() {
            opts = opts.icon(icon);
        }
        opts
    }

    pub fn set_closed_to_tray(&mut self, closed: bool) {
        self.main_closed_to_tray = closed;
    }

    /// 关窗驻留时无条件释放纯 UI 派生缓存与瞬态大对象，下次唤窗自动按源数据重建。
    pub fn clear_ui_caches(&mut self) {
        self.drive_view_cache.clear();
        self.dl_view_cache.clear();
        self.bm_view_cache.clear();
        self.share_view_cache.clear();
        self.resolve_route_cache.clear();
        self.debug_info = None;
        self.announcement_detail = None;
        self.direct_link_result = None;
        self.github_result = None;
        self.plugin_result = None;
        self.magnet_info = None;
        self.magnet_selected.clear();
        self.magnet_selected.shrink_to_fit();
        self.show_magnet_modal = false;
        self.video_result = None;
        self.clipboard_suggestion = None;
        self.announcements.clear();
        self.announcements.shrink_to_fit();
        self.drive_table_selected = None;
        self.share_table_selected = None;
    }

    fn request_open_main(&mut self, token: Option<String>) {
        self.reopen_main = true;
        self.background_hold = false;
        if token.is_some() {
            self.reopen_main_token = token;
        }
    }

    fn sync_tray_residence(&mut self, windows_empty: bool, quit_now: bool) {
        if !windows_empty {
            self.trim_heap_pending = false;
            platform::set_dock_visible(true);
        } else if !quit_now {
            platform::set_dock_visible(false);
            if !self.pending_toasts.is_empty() {
                self.pending_toasts.clear();
                self.pending_toasts.shrink_to_fit();
            }
            if self.trim_heap_pending {
                self.trim_heap_pending = false;
                platform::trim_heap();
            }
        }
    }

    pub fn push_toast(&mut self, text: impl Into<String>, kind: ToastKind) {
        self.pending_toasts.push((text.into(), kind));
    }

    pub fn is_dark(&self, ui: &Ui<'_>) -> bool {
        match self.settings.dark_mode {
            1 => false,
            2 => true,
            _ => ui.theme().is_dark(),
        }
    }

    pub fn download_kpis(&self) -> (usize, usize, usize, i64) {
        let mut active = 0usize;
        let mut done = 0usize;
        let mut fail = 0usize;
        let mut speed = 0i64;
        for c in &self.cloud_tasks {
            match c.status {
                0 | 1 => {
                    active += 1;
                    speed += c.speed.max(0);
                }
                3 => done += 1,
                2 => {}
                _ => fail += 1,
            }
        }
        for n in &self.normal_tasks {
            match n.status.as_str() {
                "active" | "pending" | "queued" => {
                    active += 1;
                    speed += n.speed.max(0);
                }
                "done" | "completed" => done += 1,
                "paused" => {}
                _ => fail += 1,
            }
        }
        (active, done, fail, speed)
    }

    pub fn has_account(&self, platform: &str) -> bool {
        self.accounts
            .iter()
            .any(|a| a.platform.eq_ignore_ascii_case(platform))
    }

    pub fn accounts_for(&self, platform: &str) -> Vec<AccountEntry> {
        self.accounts
            .iter()
            .filter(|a| a.platform.eq_ignore_ascii_case(platform))
            .cloned()
            .collect()
    }

    pub fn default_save_dir(&self) -> String {
        if let Some(ref d) = self.settings.download_dir_uri
            && !d.trim().is_empty()
        {
            return d.trim_start_matches("file://").to_string();
        }
        if let Some(ref nd) = self.normal_dl {
            return nd.default_dir();
        }
        dirs::download_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn init_runtime_once(&mut self, app: &mut AppControl<'_>) {
        if self.bg_started || self.core.is_none() {
            return;
        }
        self.bg_started = true;

        let (tx, rx) = mpsc::channel();
        let waker = app.waker();
        if let Some(ref inst) = self.single_instance {
            inst.wake_with(waker.clone());
        }
        let bus = UiBus::new(tx, waker.clone());
        self.bus = Some(bus.clone());
        self.rx = Some(rx);

        // System tray
        self.tray_tried = true;
        let tray_icon = load_app_icon().unwrap_or_else(fallback_tray_icon);
        if let Ok(tray) = Tray::new(APP_ID, &tray_icon) {
            // #5：初始即用统一格式的空闲态；后续 update() 只在内容变化时刷新
            let tip = format_tray_tooltip(0, 0, None);
            tray.set_tooltip(&tip);
            self.last_tray_tooltip = tip;
            let menu = TrayMenu::new()
                .item(TrayItem::new("open", "打开主界面"))
                .item(TrayItem::new("downloads", "下载管理"))
                .separator()
                // #5：托盘快捷「全部暂停/全部继续」——分发复用下载页同一逻辑
                .item(TrayItem::new("pause_all", "全部暂停"))
                .item(TrayItem::new("resume_all", "全部继续"))
                .separator()
                .item(TrayItem::new("quit", "退出"));
            tray.set_menu(&menu);
            tray.wake_with(waker.clone());
            self.tray = Some(tray);
        }

        // Desktop notifications
        if let Ok(n) = Notifications::new(platform::app_display_name(), waker) {
            self.notifications = Some(n);
        }

        let Some(core) = self.core.clone() else {
            return;
        };

        // Start browser extension bridge (127.0.0.1:37021..=37030)
        let b_hook = bus.clone();
        if let Some(bridge) = BrowserBridge::start(core.clone(), move |req| {
            b_hook.send(AppMsg::BridgeHook(req));
        }) {
            bus.send(AppMsg::BridgePort(bridge.port()));
            self.bridge = Some(bridge);
        }

        // Start background watchers
        let b_clip = bus.clone();
        yunx_host::start_clipboard_watcher(core.clone(), move |link| {
            b_clip.send(AppMsg::ClipboardLink(link));
        });
        let b_done = bus.clone();
        yunx_host::start_keep_awake_watcher(core.clone(), move |name| {
            b_done.send(AppMsg::DownloadCompleted(name));
        });

        // Initial check for legacy ~/.yunx-desktop import gate
        let gate = core.gate().clone();
        bus.spawn(move |b| {
            let st = yunx_host::legacy_import_status(Some(&gate));
            b.send(AppMsg::LegacyStatus(st));
        });

        // Kick off initial reads (will wait seamlessly if legacy import gate is armed)
        self.load_plugins();
        self.load_version();
        self.load_settings();
        self.load_host_status();
        self.load_accounts();
        self.load_video_accounts();
        self.load_bookmarks();
        self.load_history();
        self.refresh_downloads();
        self.load_cloud_list("quark", "0", None);
        self.load_quotas();
    }

    fn drain_messages(&mut self) {
        let Some(rx) = self.rx.take() else {
            return;
        };
        let mut disconnected = false;
        loop {
            match rx.try_recv() {
                Ok(msg) => self.handle_msg(msg),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if disconnected {
            // 通道断连后丢弃接收端并复位全部进行中标记，防止 spinner 永久卡死
            self.busy = false;
            self.drive_loading = false;
            self.video_busy = false;
            self.magnet_resolving = false;
            self.login_in_progress = false;
        } else {
            self.rx = Some(rx);
        }
    }

    fn handle_msg(&mut self, msg: AppMsg) {
        match msg {
            AppMsg::Toast { text, kind } => self.push_toast(text, kind),
            AppMsg::LegacyStatus(st) => {
                if st.available {
                    self.show_legacy_modal = true;
                }
                self.legacy_status = Some(st);
            }
            AppMsg::LegacyDecided(res) => {
                if res.ok {
                    self.push_toast(
                        if res.imported {
                            "已从原版导入数据"
                        } else {
                            "已跳过原版数据导入"
                        },
                        ToastKind::Success,
                    );
                    self.load_settings();
                    self.load_accounts();
                    self.load_bookmarks();
                    self.refresh_downloads();
                } else {
                    self.push_toast(format!("导入失败：{}", res.error), ToastKind::Error);
                }
            }
            AppMsg::VersionLoaded(v) => self.version = v,
            AppMsg::SettingsLoaded(s) => {
                self.sync_ignore_ssl_to_subsystems(s.ignore_ssl_cert);
                self.settings = s;
                // #1：默认保存目录草稿一次性回填（守卫防每次刷新弹回用户输入）
                if !self.download_dir_autofilled {
                    self.download_dir_draft = self
                        .settings
                        .download_dir_uri
                        .clone()
                        .unwrap_or_default();
                    self.download_dir_autofilled = true;
                }
                // #2：手动代理端口草稿一次性同步
                if !self.proxy_port_synced {
                    self.proxy_port_draft = if self.settings.proxy_port > 0 {
                        self.settings.proxy_port.to_string()
                    } else {
                        String::new()
                    };
                    self.proxy_port_synced = true;
                }
                // #8：限速自定义输入一次性同步（字节 → MB/s）
                if !self.speed_limit_synced {
                    self.speed_limit_draft = if self.settings.download_speed_limit > 0 {
                        format!(
                            "{:.0}",
                            self.settings.download_speed_limit as f64 / 1_048_576.0
                        )
                    } else {
                        String::new()
                    };
                    self.speed_limit_synced = true;
                }
            }
            AppMsg::UiPrefsLoaded {
                compact,
                esc_hide,
                launch_at_login,
                launch_minimized,
                desktop_shortcut,
            } => {
                self.ui_prefs_loaded = true;
                self.compact_mode = compact;
                self.esc_hide_to_tray = esc_hide;
                if self.autostart_seq == 0 {
                    self.launch_at_login = launch_at_login;
                    self.autostart_committed = launch_at_login;
                }
                self.launch_minimized = launch_minimized;
                #[cfg(not(target_os = "macos"))]
                if self.desktop_shortcut_seq == 0 {
                    self.desktop_shortcut_enabled = desktop_shortcut;
                    self.desktop_shortcut_committed = desktop_shortcut;
                }
                #[cfg(target_os = "macos")]
                let _ = desktop_shortcut;
            }
            AppMsg::AutostartSetDone {
                seq,
                enabled,
                result,
            } => {
                if seq != self.autostart_seq {
                    return;
                }
                let was_toggle = std::mem::take(&mut self.autostart_pending_toggle);
                match result {
                    Ok(()) => {
                        self.launch_at_login = enabled;
                        self.autostart_committed = enabled;
                        self.put_kv_quiet(
                            "ui.launchAtLogin",
                            if enabled { "true" } else { "false" },
                        );
                        if was_toggle {
                            self.push_toast(
                                if enabled {
                                    "已开启开机自启动"
                                } else {
                                    "已关闭开机自启动"
                                },
                                ToastKind::Success,
                            );
                        }
                    }
                    Err(e) => {
                        if was_toggle {
                            self.launch_at_login = self.autostart_committed;
                            self.push_toast(format!("设置开机自启动失败：{e}"), ToastKind::Error);
                        } else {
                            self.push_toast(
                                format!("更新自启动参数失败：{e}"),
                                ToastKind::Warning,
                            );
                        }
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            AppMsg::DesktopShortcutSetDone {
                seq,
                enabled,
                result,
            } => {
                if seq != self.desktop_shortcut_seq {
                    return;
                }
                match result {
                    Ok(()) => {
                        self.desktop_shortcut_enabled = enabled;
                        self.desktop_shortcut_committed = enabled;
                        self.put_kv_quiet(
                            "ui.desktopShortcut",
                            if enabled { "true" } else { "false" },
                        );
                        self.push_toast(
                            if enabled {
                                "已创建桌面快捷方式"
                            } else {
                                "已移除桌面快捷方式"
                            },
                            ToastKind::Success,
                        );
                    }
                    Err(e) => {
                        self.desktop_shortcut_enabled = self.desktop_shortcut_committed;
                        self.push_toast(format!("更新桌面快捷方式失败：{e}"), ToastKind::Error);
                    }
                }
            }
            AppMsg::HostStatusLoaded(v) => {
                self.host_status = v;
                let detected = self.detected_ffmpeg_path();
                if !self.ffmpeg_path_autofilled
                    && self.ffmpeg_path_draft.is_empty()
                    && !detected.is_empty()
                {
                    self.ffmpeg_path_draft = detected;
                    self.ffmpeg_path_autofilled = true;
                }
                let ffplay = self.detected_ffplay_path();
                if !self.ffplay_path_autofilled
                    && self.ffplay_path_draft.is_empty()
                    && !ffplay.is_empty()
                {
                    self.ffplay_path_draft = ffplay;
                    self.ffplay_path_autofilled = true;
                }
                let browser = self
                    .host_status
                    .get("browserPath")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if !self.browser_path_autofilled
                    && self.browser_path_draft.is_empty()
                    && !browser.is_empty()
                {
                    self.browser_path_draft = browser;
                    self.browser_path_autofilled = true;
                }
            }
            AppMsg::BridgePort(p) => self.bridge_port = p,
            AppMsg::DownloadsLoaded {
                cloud,
                normal,
                merge_percent,
                aria2,
                batches,
            } => {
                if !self.aria2_path_autofilled
                    && self.aria2_path_draft.is_empty()
                    && aria2.found
                    && !aria2.bin_path.is_empty()
                {
                    self.aria2_path_draft = aria2.bin_path.clone();
                    self.aria2_path_autofilled = true;
                }
                // #9：仅在任务列表/状态确实变化（id/status/进度/速度等摘要指纹改变）时
                // 递增数据版本，减少下游视图缓存重建与 UI 状态抖动
                let digest = downloads_digest(&cloud, &normal, merge_percent, &aria2, &batches);
                if digest != self.downloads_digest {
                    self.downloads_digest = digest;
                    self.downloads_cache_version += 1;
                }
                self.cloud_tasks = cloud;
                self.normal_tasks = normal;
                self.merge_percent = merge_percent;
                self.aria2_status = aria2;
                self.batches = batches;

                let (active, _, _, _) = self.download_kpis();
                if self.was_downloading
                    && active == 0
                    && self.settings.shutdown_when_downloads_complete
                    && self.shutdown_countdown.is_none()
                {
                    self.shutdown_countdown = Some(60);
                    self.show_shutdown_modal = true;
                    self.last_countdown_tick = Instant::now();
                }
                self.was_downloading = active > 0;
            }
            AppMsg::NormalSubmitResult {
                source,
                save_dir,
                result,
            } => match result {
                Ok(r) if r.exists => {
                    self.pending_normal_conflict = Some(PendingNormalSubmit {
                        source,
                        save_dir,
                        existing_path: r.existing_path,
                    });
                    self.show_conflict_modal = true;
                }
                Ok(r) if r.skipped => {
                    self.push_toast("文件已存在，已跳过", ToastKind::Info);
                }
                Ok(r) => {
                    self.push_toast(format!("已加入下载：{}", r.name), ToastKind::Success);
                    self.refresh_downloads();
                }
                Err(e) => self.push_toast(format!("提交下载失败：{e}"), ToastKind::Error),
            },
            AppMsg::DebugInfoLoaded(res) => match res {
                Ok(info) => self.debug_info = Some(info),
                Err(e) => self.push_toast(format!("加载调试信息失败：{e}"), ToastKind::Error),
            },
            AppMsg::DebugExported(res) => match res {
                Ok(path) => {
                    self.debug_export_path = path.clone();
                    self.push_toast(format!("诊断报告已导出：{path}"), ToastKind::Success);
                }
                Err(e) => self.push_toast(format!("导出失败：{e}"), ToastKind::Error),
            },
            AppMsg::DirectLinkLoaded(res) => match res {
                Ok(r) if r.ok => self.direct_link_result = Some(r),
                Ok(r) => self.push_toast(r.error.unwrap_or_else(|| "取直链失败".into()), ToastKind::Error),
                Err(e) => self.push_toast(e, ToastKind::Error),
            },
            AppMsg::ShareResolved(res) => {
                self.busy = false;
                match res {
                    Ok(detail) if detail.ok => {
                        self.share_files = detail.files.clone();
                        self.share_files_version += 1;
                        self.share_filter.clear();
                        self.share_crumbs.clear();
                        self.share_selected.clear();
                        self.share_table_selected = None;
                        self.github_result = None;
                        self.plugin_result = None;
                        self.share_detail = Some(detail);
                        self.load_history();
                    }
                    Ok(detail) => {
                        self.push_toast(
                            detail.error.unwrap_or_else(|| "分享解析失败".into()),
                            ToastKind::Error,
                        );
                    }
                    Err(e) => self.push_toast(e, ToastKind::Error),
                }
            }
            AppMsg::ShareSubdirLoaded {
                dir_fid,
                name,
                files,
            } => match files {
                Ok(list) => {
                    self.share_files = list;
                    self.share_files_version += 1;
                    self.share_filter.clear();
                    self.share_selected.clear();
                    self.share_table_selected = None;
                    if !name.is_empty() {
                        self.share_crumbs.push((dir_fid, name));
                    }
                }
                Err(e) => self.push_toast(format!("加载子目录失败：{e}"), ToastKind::Error),
            },
            AppMsg::ShareTransferDone(res) => match res {
                Ok(m) => self.push_toast(m, ToastKind::Success),
                Err(e) => self.push_toast(e, ToastKind::Error),
            },
            AppMsg::GithubResolved(res) => {
                self.busy = false;
                match res {
                    Ok(g) if g.ok => {
                        self.share_detail = None;
                        self.plugin_result = None;
                        self.github_result = Some(g);
                    }
                    Ok(g) => self.push_toast(g.error.unwrap_or_else(|| "GitHub 解析失败".into()), ToastKind::Error),
                    Err(e) => self.push_toast(e, ToastKind::Error),
                }
            }
            AppMsg::PluginParseDone {
                plugin_name,
                result,
            } => {
                self.busy = false;
                match result {
                    Ok(pr) if pr.ok => {
                        self.share_detail = None;
                        self.github_result = None;
                        self.plugin_result = Some((plugin_name, pr));
                    }
                    Ok(pr) => self.push_toast(
                        if pr.error.is_empty() {
                            "插件未返回有效结果".into()
                        } else {
                            pr.error
                        },
                        ToastKind::Error,
                    ),
                    Err(e) => self.push_toast(format!("插件执行失败：{e}"), ToastKind::Error),
                }
            }
            AppMsg::PluginsLoaded { plugins, warnings } => {
                self.plugins_list = plugins;
                // #10：插件列表版本递增，resolve 输入识别缓存失效
                self.plugins_version += 1;
                for w in warnings {
                    self.push_toast(format!("插件警告：{w}"), ToastKind::Warning);
                }
            }
            AppMsg::MagnetResolved(res) => {
                self.magnet_resolving = false;
                match res {
                    Ok(info) => {
                        self.magnet_selected = info.files.iter().map(|f| f.index).collect();
                        self.magnet_info = Some(info);
                        self.show_magnet_modal = true;
                    }
                    Err(e) => self.push_toast(format!("磁力解析失败：{e}"), ToastKind::Error),
                }
            }
            AppMsg::MagnetSubmitted(res) => match res {
                Ok(n) => {
                    self.push_toast(format!("已提交磁力任务：{n}"), ToastKind::Success);
                    self.refresh_downloads();
                }
                Err(e) => self.push_toast(format!("提交失败：{e}"), ToastKind::Error),
            },
            AppMsg::HistoryLoaded(h) => self.history = h,
            AppMsg::BookmarksLoaded(b) => {
                self.bookmarks = b;
                // #10：收藏数据版本递增，视图过滤缓存失效
                self.bookmarks_version += 1;
            }
            AppMsg::AccountsLoaded(a) => {
                self.accounts = a;
                // 账号列表变更（重新登录/切换主账号/移除账号）时重置百度凭证健康度缓存
                self.baidu_cred_health = None;
            }
            AppMsg::QuotasLoaded(q) => self.quotas = q,
            AppMsg::CloudListLoaded {
                platform,
                push_crumb,
                result,
            } => {
                self.drive_loading = false;
                if platform != self.drive_platform {
                    return;
                }
                match result {
                    Ok(r) if r.ok => {
                        self.drive_files = r.files;
                        // #10：目录数据版本递增，视图过滤缓存失效
                        self.drive_files_version += 1;
                        self.drive_table_selected = None;
                        self.drive_dir_fid = r.dir_fid;
                        if let Some(c) = push_crumb {
                            self.drive_filter.clear();
                            self.drive_crumbs.push(c);
                        }
                    }
                    Ok(r) => self.push_toast(
                        r.error.unwrap_or_else(|| "加载网盘目录失败".into()),
                        ToastKind::Error,
                    ),
                    Err(e) => self.push_toast(e, ToastKind::Error),
                }
            }
            AppMsg::DirPickerLoaded { push_crumb, result } => match result {
                Ok(r) if r.ok => {
                    self.dir_picker_files = r.files;
                    self.dir_picker_fid = r.dir_fid;
                    if let Some(c) = push_crumb {
                        self.dir_picker_crumbs.push(c);
                    }
                }
                Ok(r) => self.push_toast(r.error.unwrap_or_else(|| "加载目录失败".into()), ToastKind::Error),
                Err(e) => self.push_toast(e, ToastKind::Error),
            },
            AppMsg::CloudShareCreated(res) => match res {
                Ok(url) => {
                    self.created_share_url = Some(url);
                    self.show_created_share_modal = true;
                }
                Err(e) => self.push_toast(e, ToastKind::Error),
            },
            AppMsg::CloudActionDone(res) => match res {
                Ok(m) => {
                    self.push_toast(m, ToastKind::Success);
                    let plat = self.drive_platform.clone();
                    let dir = self.drive_dir_fid.clone();
                    self.load_cloud_list(&plat, &dir, None);
                    self.refresh_downloads();
                }
                Err(e) => self.push_toast(e, ToastKind::Error),
            },
            AppMsg::VideoAccountsLoaded(a) => self.video_accounts = a,
            AppMsg::VideoParsed(res) => {
                self.video_busy = false;
                match res {
                    Ok(v) if v.ok => {
                        if self.video_quality.is_empty()
                            && let Some(q) = v.qualities.first()
                        {
                            self.video_quality = q.id.clone();
                        }
                        self.video_result = Some(v);
                    }
                    Ok(v) => self.push_toast(
                        v.error.unwrap_or_else(|| "视频解析失败".into()),
                        ToastKind::Error,
                    ),
                    Err(e) => self.push_toast(e, ToastKind::Error),
                }
            }
            AppMsg::AnnouncementsLoaded { items } => self.announcements = items,
            AppMsg::AnnouncementDetail(res) => match res {
                Ok(d) if d.ok => self.announcement_detail = Some(d),
                Ok(d) => self.push_toast(d.error.unwrap_or_else(|| "读取公告失败".into()), ToastKind::Error),
                Err(e) => self.push_toast(e, ToastKind::Error),
            },
            AppMsg::UpdateChecked(res) => match res {
                Ok(u) => {
                    let msg = if u.has_update {
                        format!("发现新版本 {}", u.latest)
                    } else {
                        "当前已是最新版本".into()
                    };
                    self.update_info = Some(u);
                    self.push_toast(msg, ToastKind::Info);
                }
                Err(e) => self.push_toast(format!("检查更新失败：{e}"), ToastKind::Error),
            },
            AppMsg::TrackersFetched(res) => match res {
                Ok(tr) => {
                    self.settings.bt_trackers = tr.clone();
                    self.update_setting("btTrackers", &tr);
                    self.reapply_aria2_options();
                    self.push_toast("已更新推荐 BT Tracker 列表", ToastKind::Success);
                }
                Err(e) => self.push_toast(format!("获取 Tracker 失败：{e}"), ToastKind::Error),
            },
            AppMsg::StorageMigrated(r) => {
                if r.ok {
                    self.push_toast(
                        format!(
                            "已迁移 {} 个文件{}",
                            r.copied_files,
                            if r.restart_required { "（请重启生效）" } else { "" }
                        ),
                        ToastKind::Success,
                    );
                } else {
                    self.push_toast(
                        r.error.unwrap_or_else(|| "迁移失败".into()),
                        ToastKind::Error,
                    );
                }
            }
            AppMsg::EncryptionApplied(res) => match res {
                Ok(m) => self.push_toast(m, ToastKind::Success),
                Err(e) => self.push_toast(e, ToastKind::Error),
            },
            AppMsg::AuthBackupDone(res) => match res {
                Ok(m) => {
                    self.push_toast(m, ToastKind::Success);
                    self.load_accounts();
                }
                Err(e) => self.push_toast(e, ToastKind::Error),
            },
            AppMsg::BrowserLoginStatus { status } => {
                self.login_status = status;
            }
            AppMsg::BrowserLoginDone {
                platform,
                is_video,
                result,
            } => {
                self.login_in_progress = false;
                self.login_cancel = None;
                match result {
                    Ok(m) => {
                        self.login_failed = false;
                        self.login_status = m.clone();
                        self.close_login_modal = true;
                        self.push_toast(m, ToastKind::Success);
                        if is_video {
                            self.load_video_accounts();
                        } else {
                            self.load_accounts();
                            self.load_quotas();
                            if self.drive_platform.eq_ignore_ascii_case(&platform) {
                                self.load_cloud_list(&platform, "0", None);
                            }
                        }
                    }
                    Err(e) => {
                        self.login_failed = true;
                        self.login_status = format!("失败：{e}");
                        self.push_toast(format!("登录失败：{e}"), ToastKind::Error);
                    }
                }
            }
            AppMsg::AccountVerifyDone {
                platform,
                is_video,
                result,
            } => match result {
                Ok(()) => {
                    self.push_toast("凭证已保存", ToastKind::Success);
                    if is_video {
                        self.load_video_accounts();
                    } else {
                        self.load_accounts();
                        self.load_quotas();
                        if self.drive_platform.eq_ignore_ascii_case(&platform) {
                            self.load_cloud_list(&platform, "0", None);
                        }
                    }
                }
                Err(e) => self.push_toast(e, ToastKind::Error),
            },
            AppMsg::ClipboardLink(link) => {
                if self.clipboard_suggestion.as_deref() != Some(link.as_str()) {
                    self.clipboard_suggestion = Some(link);
                }
            }
            AppMsg::DownloadCompleted(name) => {
                self.push_toast(format!("下载完成：{name}"), ToastKind::Success);
                if let Some(ref n) = self.notifications {
                    let _ = n.send(
                        "dl-done",
                        Notification::new(format!("{} · 下载完成", platform::app_display_name()))
                            .body(name),
                    );
                }
            }
            AppMsg::BridgeHook(req) => {
                self.bridge_hook_queue.push(req);
                self.show_bridge_modal = true;
            }
        }
    }

    // ---- Async action helpers ----

    pub fn load_version(&self) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                if let Ok(v) = c.version() {
                    b.send(AppMsg::VersionLoaded(v.version));
                }
            });
        }
    }

    pub fn load_settings(&self) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let shared = self.browser_path_shared.clone();
            b.spawn(move |b| {
                if let Ok(s) = c.settings_list() {
                    let bp = c.kv_get("settings.browserPath");
                    if let Some(sh) = shared
                        && let Ok(mut g) = sh.write()
                    {
                        *g = bp;
                    }
                    // KV 持久化的 UI 偏好（#11 紧凑密度 / #16 Esc 隐藏到托盘）
                    let compact = c.kv_get("ui.compactMode").as_deref() == Some("true");
                    let esc_hide = c
                        .kv_get("ui.escHideToTray")
                        .map(|v| v != "false")
                        .unwrap_or(true);
                    let launch_at_login = c.kv_get("ui.launchAtLogin").as_deref() == Some("true");
                    let launch_minimized = c.kv_get("ui.launchMinimized").as_deref() == Some("true");
                    let desktop_shortcut = c.kv_get("ui.desktopShortcut").as_deref() == Some("true");
                    b.send(AppMsg::UiPrefsLoaded {
                        compact,
                        esc_hide,
                        launch_at_login,
                        launch_minimized,
                        desktop_shortcut,
                    });
                    b.send(AppMsg::SettingsLoaded(s));
                }
            });
        }
    }

    pub fn load_host_status(&self) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                let v = yunx_host::host_status(&c);
                b.send(AppMsg::HostStatusLoaded(v));
            });
        }
    }

    pub fn refresh_downloads(&self) {
        if let (Some(c), Some(nd), Some(b)) = (
            self.core.clone(),
            self.normal_dl.clone(),
            self.bus.clone(),
        ) {
            // #9：在飞防重入——上一轮刷新未回包前跳过本轮（1s 级定时轮询与
            // 用户操作触发的刷新共用此闸门，避免慢回包时任务堆积）
            if self
                .downloads_refresh_inflight
                .swap(true, Ordering::AcqRel)
            {
                return;
            }
            let inflight = self.downloads_refresh_inflight.clone();
            b.spawn(move |b| {
                // #9：闭包任何退出路径（含 panic 展开）都复位在飞标记
                let _guard = RefreshGuard(inflight);
                let (cloud, merge_percent) = c
                    .download_list()
                    .map(|r| (r.tasks, r.stats.merge_percent))
                    .unwrap_or_default();
                let batches = c.batch_list().unwrap_or_default();
                let normal = nd.list().unwrap_or_default();
                let aria2 = nd.aria2_status();
                b.send(AppMsg::DownloadsLoaded {
                    cloud,
                    normal,
                    merge_percent,
                    aria2,
                    batches,
                });
            });
        }
    }

    pub fn load_accounts(&self) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                if let Ok(list) = c.accounts_list() {
                    b.send(AppMsg::AccountsLoaded(list));
                }
            });
        }
    }

    /// 轨道C：只读探测百度主账号 Cookie 字段完备性——仅输出 (BDUSS 存在, STOKEN 存在) 布尔，
    /// Cookie 原文读完即弃，绝不进入 UI/日志。仅在核心已初始化时读库（离屏 demo 不触库）。
    pub fn refresh_baidu_cred_health(&mut self) {
        if self.core.is_none() {
            return;
        }
        self.baidu_cred_health = yunx_core::db::global()
            .baidu_accounts()
            .ok()
            .and_then(|list| {
                list.iter()
                    .find(|a| a.is_primary)
                    .or_else(|| list.first())
                    .map(|a| (a.cookie.contains("BDUSS="), a.cookie.contains("STOKEN=")))
            });
    }

    pub fn load_quotas(&self) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                if let Ok(q) = c.cloud_quota() {
                    b.send(AppMsg::QuotasLoaded(q));
                }
            });
        }
    }

    pub fn load_video_accounts(&self) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                if let Ok(list) = c.video_accounts_list() {
                    b.send(AppMsg::VideoAccountsLoaded(list));
                }
            });
        }
    }

    pub fn load_history(&self) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                if let Ok(h) = c.link_history_list() {
                    b.send(AppMsg::HistoryLoaded(h));
                }
            });
        }
    }

    pub fn load_bookmarks(&self) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                if let Ok(list) = c.bookmark_list() {
                    b.send(AppMsg::BookmarksLoaded(list));
                }
            });
        }
    }

    pub fn load_plugins(&self) {
        if let (Some(pm), Some(b)) = (self.plugins.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                let (plugins, warnings) = pm
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .list();
                b.send(AppMsg::PluginsLoaded { plugins, warnings });
            });
        }
    }

    pub fn sync_ignore_ssl_to_subsystems(&self, enabled: bool) {
        yunx_host::set_ignore_ssl_cert(enabled);
        if let Some(ref nd) = self.normal_dl {
            nd.set_ignore_ssl(enabled);
        }
        if let Some(ref pm) = self.plugins
            && let Ok(m) = pm.lock()
        {
            m.set_ignore_ssl(enabled);
        }
    }

    pub fn set_ignore_ssl_cert(&mut self, enabled: bool) {
        self.settings.ignore_ssl_cert = enabled;
        self.update_setting("ignoreSslCert", if enabled { "true" } else { "false" });
        self.sync_ignore_ssl_to_subsystems(enabled);
        self.reapply_aria2_options();
    }

    pub fn start_web_server(&mut self) {
        if self.web_server.is_some() {
            return;
        }
        let (Some(core), Some(normal_dl), Some(plugins), Some(bp)) = (
            self.core.clone(),
            self.normal_dl.clone(),
            self.plugins.clone(),
            self.browser_path_shared.clone(),
        ) else {
            self.push_toast("核心尚未初始化", ToastKind::Error);
            return;
        };
        let rt = yunx_web::WebRuntime {
            core,
            normal_dl,
            plugins,
            browser_path: bp,
            data_dir: yunx_host::default_data_dir(),
        };
        let cfg = yunx_web::WebConfig {
            bind: self.web_bind_draft.trim().to_string(),
            password: if self.web_password_draft.trim().is_empty() {
                None
            } else {
                Some(self.web_password_draft.trim().to_string())
            },
            no_auth: false,
            download_root: if self.web_download_root_draft.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(self.web_download_root_draft.trim()))
            },
            cli_bin: None,
            cli_dir: None,
            data_dir: None,
        };
        match yunx_web::WebServerHandle::start(rt, cfg) {
            Ok(handle) => {
                let url = handle.url();
                self.web_effective_password = handle.password.clone();
                self.web_running_url = Some(url.clone());
                self.web_server = Some(handle);
                self.push_toast(format!("远程 WebUI 已启动：{url}"), ToastKind::Success);
            }
            Err(e) => {
                self.push_toast(format!("启动 WebUI 失败：{e}"), ToastKind::Error);
            }
        }
    }

    pub fn stop_web_server(&mut self) {
        if let Some(mut handle) = self.web_server.take() {
            handle.stop();
        }
        self.web_running_url = None;
        self.web_effective_password = None;
        self.push_toast("远程 WebUI 已停止", ToastKind::Info);
    }

    pub fn update_setting(&self, key: &str, value: &str) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let k = key.to_string();
            let v = value.to_string();
            b.spawn(move |b| {
                if let Err(e) = c.settings_set(&k, &v) {
                    b.send(AppMsg::Toast {
                        text: format!("保存设置失败：{e}"),
                        kind: ToastKind::Error,
                    });
                }
            });
        }
    }

    pub fn save_kv(&self, key: &str, value: &str) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let k = key.to_string();
            let v = value.to_string();
            b.spawn(move |b| match c.kv_put(&k, &v) {
                Ok(()) => b.send(AppMsg::Toast {
                    text: "已保存".into(),
                    kind: ToastKind::Success,
                }),
                Err(e) => b.send(AppMsg::Toast {
                    text: format!("保存失败：{e}"),
                    kind: ToastKind::Error,
                }),
            });
        }
    }

    /// 静默写 KV（不弹 Toast），用于 UI 偏好类的频繁开关持久化
    pub fn put_kv_quiet(&self, key: &str, value: &str) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let k = key.to_string();
            let v = value.to_string();
            b.spawn(move |_| {
                let _ = c.kv_put(&k, &v);
            });
        }
    }

    /// #11：切换紧凑密度并持久化到 KV ui.compactMode
    pub fn set_compact_mode(&mut self, on: bool) {
        self.compact_mode = on;
        self.put_kv_quiet("ui.compactMode", if on { "true" } else { "false" });
    }

    /// #16：切换「按 Esc 隐藏到托盘」并持久化到 KV ui.escHideToTray
    pub fn set_esc_hide(&mut self, on: bool) {
        self.esc_hide_to_tray = on;
        self.put_kv_quiet("ui.escHideToTray", if on { "true" } else { "false" });
    }

    pub fn sync_platform_toggles_once(&mut self) {
        if self.core.is_none() || !self.ui_prefs_loaded {
            return;
        }
        #[cfg(unix)]
        if !self.autostart_synced {
            self.autostart_synced = true;
            let actual = crate::autostart::is_enabled();
            if self.autostart_seq == 0 {
                if actual != self.launch_at_login {
                    self.launch_at_login = actual;
                    self.put_kv_quiet("ui.launchAtLogin", if actual { "true" } else { "false" });
                }
                self.autostart_committed = actual;
            }
        }
        #[cfg(not(target_os = "macos"))]
        if !self.desktop_shortcut_synced {
            self.desktop_shortcut_synced = true;
            let actual = crate::desktop_shortcut::is_enabled();
            if self.desktop_shortcut_seq == 0 {
                if actual != self.desktop_shortcut_enabled {
                    self.desktop_shortcut_enabled = actual;
                    self.put_kv_quiet(
                        "ui.desktopShortcut",
                        if actual { "true" } else { "false" },
                    );
                }
                self.desktop_shortcut_committed = actual;
            }
        }
    }

    fn dispatch_autostart_apply(&mut self, is_toggle: bool) {
        if is_toggle {
            self.autostart_pending_toggle = true;
        }
        let mut seq = self.autostart_seq.wrapping_add(1);
        if seq == 0 {
            seq = 1;
        }
        self.autostart_seq = seq;
        let enabled = self.launch_at_login;
        let minimized = self.launch_minimized;
        *self
            .autostart_desired
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = (seq, enabled, minimized);
        if let Some(bus) = self.bus.clone() {
            let desired = self.autostart_desired.clone();
            bus.spawn(move |b| {
                crate::autostart::with_lock(|| {
                    let (cur_seq, cur_enabled, cur_minimized) =
                        *desired.lock().unwrap_or_else(|e| e.into_inner());
                    if cur_seq != seq {
                        return;
                    }
                    let result = crate::autostart::set_enabled(cur_enabled, cur_minimized);
                    b.send(AppMsg::AutostartSetDone {
                        seq: cur_seq,
                        enabled: cur_enabled,
                        result,
                    });
                });
            });
        } else {
            self.autostart_committed = enabled;
            self.autostart_pending_toggle = false;
            if is_toggle {
                self.put_kv_quiet("ui.launchAtLogin", if enabled { "true" } else { "false" });
            }
        }
    }

    pub fn set_launch_at_login(&mut self, on: bool) {
        self.launch_at_login = on;
        self.dispatch_autostart_apply(true);
    }

    pub fn set_launch_minimized(&mut self, on: bool) {
        self.launch_minimized = on;
        self.put_kv_quiet("ui.launchMinimized", if on { "true" } else { "false" });
        if self.launch_at_login {
            self.dispatch_autostart_apply(false);
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn set_desktop_shortcut(&mut self, on: bool) {
        self.desktop_shortcut_enabled = on;
        let mut seq = self.desktop_shortcut_seq.wrapping_add(1);
        if seq == 0 {
            seq = 1;
        }
        self.desktop_shortcut_seq = seq;
        *self
            .desktop_shortcut_desired
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = (seq, on);
        if let Some(bus) = self.bus.clone() {
            let desired = self.desktop_shortcut_desired.clone();
            bus.spawn(move |b| {
                crate::desktop_shortcut::with_lock(|| {
                    let (cur_seq, cur_enabled) =
                        *desired.lock().unwrap_or_else(|e| e.into_inner());
                    if cur_seq != seq {
                        return;
                    }
                    let result = crate::desktop_shortcut::set_enabled(cur_enabled);
                    b.send(AppMsg::DesktopShortcutSetDone {
                        seq: cur_seq,
                        enabled: cur_enabled,
                        result,
                    });
                });
            });
        } else {
            self.desktop_shortcut_committed = on;
            self.put_kv_quiet("ui.desktopShortcut", if on { "true" } else { "false" });
        }
    }

    /// #6/#13：预置「新建下载」弹窗状态（调用方负责 ui.open_dialog）
    pub fn prepare_add_download(&mut self) {
        self.normal_dl_input.clear();
        self.normal_dl_dir = self.default_save_dir();
    }

    /// #6：多行批量提交普通下载。逐行 trim / 跳空行 / 解码 thunder:// 等专用链，
    /// 每行独立投递（冲突由 NormalSubmitResult 弹窗处理）。返回有效行数。
    pub fn submit_normal_batch(&mut self, lines: Vec<String>, save_dir: String) -> usize {
        let mut count = 0usize;
        for line in lines {
            let mut src = line.trim().to_string();
            if src.is_empty() {
                continue;
            }
            match yunx_downloadd::decode_private_link(&src) {
                Ok(Some(unwrapped)) => src = unwrapped,
                Ok(None) => {}
                Err(e) => {
                    self.push_toast(e, ToastKind::Error);
                    continue;
                }
            }
            if src.is_empty() {
                continue;
            }
            let dir = if save_dir.trim().is_empty() {
                self.default_save_dir()
            } else {
                save_dir.clone()
            };
            self.submit_normal_download(src, dir, IfExists::Ask);
            count += 1;
        }
        count
    }

    /// #8：应用全局限速（MB/s；0 = 不限速），写 settings 后对 aria2 即时生效
    pub fn apply_speed_limit_mb(&mut self, mb: f64) {
        let bytes = if mb <= 0.0 {
            0
        } else {
            (mb * 1_048_576.0).round() as i64
        };
        self.settings.download_speed_limit = bytes;
        self.update_setting("downloadSpeedLimit", &bytes.to_string());
        self.reapply_aria2_options();
        self.speed_limit_draft = if mb <= 0.0 {
            String::new()
        } else {
            format!("{mb:.0}")
        };
        self.push_toast(
            if bytes > 0 {
                format!("已限速 {mb:.0} MB/s")
            } else {
                "已解除限速".into()
            },
            ToastKind::Success,
        );
    }

    pub fn save_browser_path(&mut self, path: &str) {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            self.browser_path_autofilled = false;
        } else {
            self.browser_path_autofilled = true;
        }
        if let Some(sh) = self.browser_path_shared.clone()
            && let Ok(mut g) = sh.write()
        {
            *g = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        self.save_kv("settings.browserPath", trimmed);
        // 路径保存后立即失效 host_status 外部探测缓存，下一次读取反映新配置（不被 30s TTL 拖住）
        yunx_host::invalidate_host_status_cache();
        self.load_host_status();
    }

    pub fn detected_ffmpeg_path(&self) -> String {
        for key in ["ffmpegDetected", "ffmpegPath", "ffmpegAuto"] {
            if let Some(p) = self.host_status.get(key).and_then(|v| v.as_str()) {
                let p = p.trim();
                if !p.is_empty() {
                    return p.to_string();
                }
            }
        }
        String::new()
    }

    pub fn detected_ffplay_path(&self) -> String {
        for key in ["ffplayDetected", "ffplayPath", "ffplayAuto"] {
            if let Some(p) = self.host_status.get(key).and_then(|v| v.as_str()) {
                let p = p.trim();
                if !p.is_empty() {
                    return p.to_string();
                }
            }
        }
        String::new()
    }

    pub fn save_aria2_path(&mut self, path: &str) {
        let trimmed = path.trim().to_string();
        if trimmed.is_empty() {
            self.aria2_path_autofilled = false;
        } else {
            self.aria2_path_autofilled = true;
        }
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let nd = self.normal_dl.clone();
            b.spawn(move |b| {
                let res = c.kv_put("settings.aria2Path", &trimmed);
                let _ = c.kv_put("aria2.binPath", "");
                match res {
                    Ok(()) => {
                        if let Some(nd) = nd {
                            let (cloud, merge_percent) = c
                                .download_list()
                                .map(|r| (r.tasks, r.stats.merge_percent))
                                .unwrap_or_default();
                            let batches = c.batch_list().unwrap_or_default();
                            let normal = nd.list().unwrap_or_default();
                            let aria2 = nd.aria2_status();
                            b.send(AppMsg::DownloadsLoaded {
                                cloud,
                                normal,
                                merge_percent,
                                aria2,
                                batches,
                            });
                        }
                        b.send(AppMsg::Toast {
                            text: if trimmed.is_empty() {
                                "已恢复自动查找 aria2".into()
                            } else {
                                "aria2 路径已保存".into()
                            },
                            kind: ToastKind::Success,
                        });
                    }
                    Err(e) => b.send(AppMsg::Toast {
                        text: format!("保存 aria2 路径失败：{e}"),
                        kind: ToastKind::Error,
                    }),
                }
            });
        }
    }

    pub fn apply_ffmpeg_path(&mut self, path: &str) {
        let p = path.trim().to_string();
        if p.is_empty() {
            self.ffmpeg_path_autofilled = false;
        } else {
            self.ffmpeg_path_autofilled = true;
        }
        if self.ffplay_path_draft.trim().is_empty() {
            self.ffplay_path_autofilled = false;
        }
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| match yunx_host::set_ffmpeg(&c, &p) {
                Ok(_) => {
                    // 保存后失效探测缓存，host_status 立即反映新路径（含同级 ffplay）
                    yunx_host::invalidate_host_status_cache();
                    let v = yunx_host::host_status(&c);
                    b.send(AppMsg::HostStatusLoaded(v));
                    b.send(AppMsg::Toast {
                        text: "ffmpeg 路径已生效".into(),
                        kind: ToastKind::Success,
                    });
                }
                Err(e) => b.send(AppMsg::Toast {
                    text: format!("设置 ffmpeg 失败：{e}"),
                    kind: ToastKind::Error,
                }),
            });
        }
    }

    pub fn apply_ffplay_path(&mut self, path: &str) {
        let p = path.trim().to_string();
        if p.is_empty() {
            self.ffplay_path_autofilled = false;
        } else {
            self.ffplay_path_autofilled = true;
        }
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| match yunx_host::set_ffplay(&c, &p) {
                Ok(_) => {
                    let v = yunx_host::host_status(&c);
                    b.send(AppMsg::HostStatusLoaded(v));
                    b.send(AppMsg::Toast {
                        text: if p.is_empty() {
                            "已恢复自动查找 ffplay".into()
                        } else {
                            "ffplay 路径已生效".into()
                        },
                        kind: ToastKind::Success,
                    });
                }
                Err(e) => b.send(AppMsg::Toast {
                    text: format!("设置 ffplay 失败：{e}"),
                    kind: ToastKind::Error,
                }),
            });
        }
    }

    pub fn apply_proxy_settings(&self) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let mode = self.settings.proxy_mode.clone();
            let host = self.settings.proxy_host.clone();
            let port = self.settings.proxy_port;
            b.spawn(move |b| match yunx_host::set_proxy(&c, &mode, &host, port) {
                Ok(_) => b.send(AppMsg::Toast {
                    text: "代理设置已应用".into(),
                    kind: ToastKind::Success,
                }),
                Err(e) => b.send(AppMsg::Toast {
                    text: format!("应用代理失败：{e}"),
                    kind: ToastKind::Error,
                }),
            });
        }
    }

    pub fn reapply_aria2_options(&self) {
        if let (Some(nd), Some(b)) = (self.normal_dl.clone(), self.bus.clone()) {
            b.spawn(move |_| {
                let _ = nd.apply_global_options();
            });
        }
    }

    pub fn submit_resolve(&mut self) {
        let mut raw = self.resolve_input.trim().to_string();
        if raw.is_empty() {
            return;
        }
        match yunx_downloadd::decode_private_link(&raw) {
            Ok(Some(unwrapped)) => raw = unwrapped,
            Ok(None) => {}
            Err(e) => {
                self.push_toast(e, ToastKind::Error);
                return;
            }
        }
        let lower = raw.to_ascii_lowercase();
        let pwd = self.resolve_pwd.trim().to_string();

        // Video URL -> switch seamlessly to Video tab
        if [
            "bilibili.com",
            "b23.tv",
            "douyin.com",
            "xiaohongshu.com",
            "xhslink.com",
            "weibo.com",
            "kuaishou.com",
            "acfun.cn",
            "pixiv.net",
        ]
        .iter()
        .any(|d| lower.contains(d))
        {
            self.video_input = raw;
            self.active_tab = Tab::Video;
            self.submit_video_parse("");
            return;
        }

        // Magnet -> 2-step metadata resolve
        if lower.starts_with("magnet:?") {
            if let (Some(nd), Some(b)) = (self.normal_dl.clone(), self.bus.clone()) {
                self.magnet_resolving = true;
                b.spawn(move |b| {
                    let res = nd.magnet_resolve(&raw);
                    b.send(AppMsg::MagnetResolved(res));
                });
            }
            return;
        }

        // Direct P2P / FTP / FTPS / SFTP / torrent / metalink
        if lower.starts_with("ed2k://")
            || lower.starts_with("ftp://")
            || lower.starts_with("ftps://")
            || lower.starts_with("sftp://")
            || lower.ends_with(".torrent")
            || lower.ends_with(".metalink")
            || lower.ends_with(".meta4")
        {
            let dir = self.default_save_dir();
            self.submit_normal_download(raw, dir, IfExists::Ask);
            return;
        }

        // GitHub release
        if lower.contains("github.com/") {
            if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
                self.busy = true;
                b.spawn(move |b| {
                    let res = c.github_resolve(&raw).map_err(|e| e.to_string());
                    b.send(AppMsg::GithubResolved(res));
                });
            }
            return;
        }

        // Matching UserScript plugin
        if let Some(p) = self
            .plugins_list
            .iter()
            .find(|p| p.enabled && p.matches.iter().any(|m| yunx_pluginsys::glob_match(m, &raw)))
            .cloned()
        {
            if let (Some(pm), Some(b)) = (self.plugins.clone(), self.bus.clone()) {
                self.busy = true;
                let pid = p.id.clone();
                let pname = p.name.clone();
                b.spawn(move |b| {
                    let res = pm
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .parse(&pid, &raw);
                    b.send(AppMsg::PluginParseDone {
                        plugin_name: pname,
                        result: res,
                    });
                });
            }
            return;
        }

        // 普通 HTTP(S) 直链：不再走网盘分享解析报错，直接投递普通下载队列。
        // 注意上方分支已消化视频站点 / GitHub / 插件 / 磁力 / ed2k / FTP / 种子，
        // 这里直接复用 yunx_core::share_link::parse_share 判定（单一真相源，绝不误伤 123865/115cdn/蓝奏等变体域名）。
        let is_cloud_share = yunx_core::share_link::parse_share(&raw).is_some();
        if (lower.starts_with("http://") || lower.starts_with("https://")) && !is_cloud_share {
            let dir = self.default_save_dir();
            self.submit_normal_download(raw, dir, IfExists::Ask);
            return;
        }

        // Default: cloud share resolve
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            self.busy = true;
            b.spawn(move |b| {
                let res = c.share_resolve(&raw, &pwd).map_err(|e| e.to_string());
                b.send(AppMsg::ShareResolved(res));
            });
        }
    }

    /// #12/#13：把检测到的剪贴板链接填入解析中心并自动开始解析
    pub fn resolve_clipboard_link(&mut self, link: String) {
        self.clipboard_suggestion = None;
        self.resolve_input = link;
        self.active_tab = Tab::Resolve;
        self.submit_resolve();
    }

    /// #12：提示条「下载」动作——磁力 / ed2k / FTP / HTTP 直链直接投递普通下载
    pub fn download_clipboard_link(&mut self, link: String) {
        self.clipboard_suggestion = None;
        let dir = self.default_save_dir();
        self.submit_normal_download(link, dir, IfExists::Ask);
    }

    pub fn open_share_subdir(&self, dir: ShareFile) {
        // 防目录自引用无限循环（#115）
        let current_dir_fid = self
            .share_crumbs
            .last()
            .map(|(fid, _)| fid.as_str())
            .or_else(|| self.share_detail.as_ref().map(|d| d.dir_fid.as_str()))
            .unwrap_or("0");
        if dir.fid == current_dir_fid {
            return;
        }
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let fid = dir.fid.clone();
            let name = dir.fname.clone();
            b.spawn(move |b| {
                let files = c.share_list(&fid).map_err(|e| e.to_string());
                b.send(AppMsg::ShareSubdirLoaded {
                    dir_fid: fid,
                    name,
                    files,
                });
            });
        }
    }

    pub fn navigate_share_crumb(&mut self, depth: usize) {
        if depth == 0 {
            let root = self
                .share_detail
                .as_ref()
                .map(|d| d.dir_fid.clone())
                .unwrap_or_else(|| "0".to_string());
            self.share_crumbs.clear();
            if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
                b.spawn(move |b| {
                    let files = c.share_list(&root).map_err(|e| e.to_string());
                    b.send(AppMsg::ShareSubdirLoaded {
                        dir_fid: root,
                        name: String::new(),
                        files,
                    });
                });
            }
        } else if depth <= self.share_crumbs.len() {
            let (fid, _) = self.share_crumbs[depth - 1].clone();
            self.share_crumbs.truncate(depth);
            if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
                b.spawn(move |b| {
                    let files = c.share_list(&fid).map_err(|e| e.to_string());
                    b.send(AppMsg::ShareSubdirLoaded {
                        dir_fid: fid,
                        name: String::new(),
                        files,
                    });
                });
            }
        }
    }

    pub fn download_share_file(&self, f: ShareFile) {
        let dir = self.default_save_dir();
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| match c.share_download(&f, &dir) {
                Ok(v) if json_ok(&v) => b.send(AppMsg::Toast {
                    text: format!("已加入下载：{}", f.fname),
                    kind: ToastKind::Success,
                }),
                Ok(v) => b.send(AppMsg::Toast {
                    text: json_error(&v),
                    kind: ToastKind::Error,
                }),
                Err(e) => b.send(AppMsg::Toast {
                    text: e.to_string(),
                    kind: ToastKind::Error,
                }),
            });
        }
    }

    pub fn download_selected_share_files(&self) {
        let selected: Vec<ShareFile> = self
            .share_selected
            .iter()
            .filter_map(|&i| self.share_files.get(i).cloned())
            .collect();
        for f in selected {
            if f.isdir {
                self.download_share_folder(f);
            } else {
                self.download_share_file(f);
            }
        }
    }

    pub fn download_share_folder(&self, f: ShareFile) {
        let dir = self.default_save_dir();
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| match c.share_folder_download(&f.fid, &f.fname, &dir) {
                Ok(v) if json_ok(&v) => b.send(AppMsg::Toast {
                    text: format!("已发起整夹下载：{}", f.fname),
                    kind: ToastKind::Success,
                }),
                Ok(v) => b.send(AppMsg::Toast {
                    text: json_error(&v),
                    kind: ToastKind::Error,
                }),
                Err(e) => b.send(AppMsg::Toast {
                    text: e.to_string(),
                    kind: ToastKind::Error,
                }),
            });
        }
    }

    pub fn fetch_share_direct_link(&mut self, f: ShareFile) {
        self.direct_link_result = None;
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                let res = c.share_link(&f).map_err(|e| e.to_string());
                b.send(AppMsg::DirectLinkLoaded(res));
            });
        }
    }

    pub fn bookmark_current_share(&self, detail: &ShareDetail) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let link = self.resolve_input.clone();
            let title = detail.title.clone();
            let plat = detail.platform.clone();
            let pwd = self.resolve_pwd.clone();
            b.spawn(move |b| match c.bookmark_add(&link, &title, &plat, &pwd, "分享") {
                Ok(v) if json_ok(&v) => {
                    b.send(AppMsg::Toast {
                        text: "已加入收藏夹".into(),
                        kind: ToastKind::Success,
                    });
                    if let Ok(list) = c.bookmark_list() {
                        b.send(AppMsg::BookmarksLoaded(list));
                    }
                }
                Ok(v) => b.send(AppMsg::Toast {
                    text: json_error(&v),
                    kind: ToastKind::Error,
                }),
                Err(e) => b.send(AppMsg::Toast {
                    text: e.to_string(),
                    kind: ToastKind::Error,
                }),
            });
        }
    }

    pub fn download_github_asset(&self, asset: GithubAsset) {
        let dir = self.default_save_dir();
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| match c.github_download(&asset.url, &asset.name, &dir) {
                Ok(v) if json_ok(&v) => b.send(AppMsg::Toast {
                    text: format!("已加入下载：{}", asset.name),
                    kind: ToastKind::Success,
                }),
                Ok(v) => b.send(AppMsg::Toast {
                    text: json_error(&v),
                    kind: ToastKind::Error,
                }),
                Err(e) => b.send(AppMsg::Toast {
                    text: e.to_string(),
                    kind: ToastKind::Error,
                }),
            });
        }
    }

    pub fn delete_history(&self, id: i64) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                let _ = c.link_history_delete(id);
                if let Ok(h) = c.link_history_list() {
                    b.send(AppMsg::HistoryLoaded(h));
                }
            });
        }
    }

    pub fn clear_history(&self) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                let _ = c.link_history_clear();
                b.send(AppMsg::HistoryLoaded(Vec::new()));
            });
        }
    }

    // ---- Cloud Drive helpers ----

    pub fn load_cloud_list(&mut self, platform: &str, dir_fid: &str, push_crumb: Option<(String, String)>) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            self.drive_loading = true;
            let p = platform.to_string();
            let d = dir_fid.to_string();
            b.spawn(move |b| {
                let res = c.cloud_list(&p, &d).map_err(|e| e.to_string());
                b.send(AppMsg::CloudListLoaded {
                    platform: p,
                    push_crumb,
                    result: res,
                });
            });
        }
    }

    pub fn navigate_drive_crumb(&mut self, depth: usize) {
        let plat = self.drive_platform.clone();
        self.drive_selected.clear();
        self.drive_filter.clear();
        if depth == 0 {
            self.drive_crumbs.clear();
            self.load_cloud_list(&plat, "0", None);
        } else if depth <= self.drive_crumbs.len() {
            let (fid, _) = self.drive_crumbs[depth - 1].clone();
            self.drive_crumbs.truncate(depth);
            self.load_cloud_list(&plat, &fid, None);
        }
    }

    pub fn cloud_mkdir(&self, platform: &str, name: &str) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let p = platform.to_string();
            let n = name.to_string();
            let d = self.drive_dir_fid.clone();
            b.spawn(move |b| match c.cloud_mkdir(&p, &n, &d) {
                Ok(v) if json_ok(&v) => b.send(AppMsg::CloudActionDone(Ok("文件夹已创建".into()))),
                Ok(v) => b.send(AppMsg::CloudActionDone(Err(json_error(&v)))),
                Err(e) => b.send(AppMsg::CloudActionDone(Err(e.to_string()))),
            });
        }
    }

    pub fn cloud_rename(&self, platform: &str, f: ShareFile, new_name: &str) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let p = platform.to_string();
            let nn = new_name.to_string();
            b.spawn(move |b| match c.cloud_rename(&p, &f, &nn) {
                Ok(v) if json_ok(&v) => b.send(AppMsg::CloudActionDone(Ok("重命名成功".into()))),
                Ok(v) => b.send(AppMsg::CloudActionDone(Err(json_error(&v)))),
                Err(e) => b.send(AppMsg::CloudActionDone(Err(e.to_string()))),
            });
        }
    }

    pub fn cloud_delete_selected(&mut self, platform: &str) {
        let files: Vec<ShareFile> = self
            .drive_selected
            .iter()
            .filter_map(|&i| self.drive_files.get(i).cloned())
            .collect();
        self.drive_selected.clear();
        if files.is_empty() {
            return;
        }
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let p = platform.to_string();
            b.spawn(move |b| match c.cloud_delete(&p, &files) {
                Ok(v) if json_ok(&v) => b.send(AppMsg::CloudActionDone(Ok("已删除选中项目".into()))),
                Ok(v) => b.send(AppMsg::CloudActionDone(Err(json_error(&v)))),
                Err(e) => b.send(AppMsg::CloudActionDone(Err(e.to_string()))),
            });
        }
    }

    pub fn cloud_download_file(&self, platform: &str, f: ShareFile) {
        let dir = self.default_save_dir();
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let p = platform.to_string();
            b.spawn(move |b| match c.cloud_download(&p, &f, &dir) {
                Ok(v) if json_ok(&v) => b.send(AppMsg::Toast {
                    text: format!("已加入下载：{}", f.fname),
                    kind: ToastKind::Success,
                }),
                Ok(v) => b.send(AppMsg::Toast {
                    text: json_error(&v),
                    kind: ToastKind::Error,
                }),
                Err(e) => b.send(AppMsg::Toast {
                    text: e.to_string(),
                    kind: ToastKind::Error,
                }),
            });
        }
    }

    pub fn cloud_download_selected(&mut self, platform: &str) {
        let (files, skipped_dirs) = partition_downloadable_files(&self.drive_files, &self.drive_selected);
        self.drive_selected.clear();
        if files.is_empty() {
            if skipped_dirs > 0 {
                self.push_toast("选中的均是文件夹，请进入文件夹后选择文件下载", ToastKind::Warning);
            }
            return;
        }
        let dir = self.default_save_dir();
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let p = platform.to_string();
            b.spawn(move |b| {
                let mut ok_cnt = 0usize;
                let mut err_cnt = 0usize;
                let mut first_err = String::new();
                for f in files {
                    match c.cloud_download(&p, &f, &dir) {
                        Ok(v) if json_ok(&v) => ok_cnt += 1,
                        Ok(v) => {
                            err_cnt += 1;
                            if first_err.is_empty() {
                                first_err = json_error(&v);
                            }
                        }
                        Err(e) => {
                            err_cnt += 1;
                            if first_err.is_empty() {
                                first_err = e.to_string();
                            }
                        }
                    }
                }
                let mut msg = format!("已加入下载 {ok_cnt} 个文件");
                if skipped_dirs > 0 {
                    msg.push_str(&format!("（跳过 {skipped_dirs} 个文件夹）"));
                }
                let kind = if err_cnt > 0 {
                    msg.push_str(&format!("，失败 {err_cnt} 个：{first_err}"));
                    if ok_cnt > 0 {
                        ToastKind::Warning
                    } else {
                        ToastKind::Error
                    }
                } else {
                    ToastKind::Success
                };
                b.send(AppMsg::Toast { text: msg, kind });
            });
        }
    }

    pub fn refresh_settings_status(&mut self) {
        if self.aria2_path_draft.trim().is_empty() {
            self.aria2_path_autofilled = false;
        }
        if self.ffmpeg_path_draft.trim().is_empty() {
            self.ffmpeg_path_autofilled = false;
        }
        if self.ffplay_path_draft.trim().is_empty() {
            self.ffplay_path_autofilled = false;
        }
        if self.browser_path_draft.trim().is_empty() {
            self.browser_path_autofilled = false;
        }
        yunx_host::invalidate_host_status_cache();
        self.baidu_cred_health = None;
        self.load_settings();
        self.load_host_status();
        self.refresh_downloads();
        self.load_plugins();
        self.load_accounts();
    }

    pub fn refresh_current_tab(&mut self) {
        match self.active_tab {
            Tab::Drive => {
                let plat = self.drive_platform.clone();
                let fid = self.drive_dir_fid.clone();
                self.load_cloud_list(&plat, &fid, None);
                self.load_quotas();
            }
            Tab::Download => self.refresh_downloads(),
            Tab::Bookmarks => self.load_bookmarks(),
            Tab::Resolve => self.load_history(),
            Tab::Video => self.load_video_accounts(),
            Tab::Settings => self.refresh_settings_status(),
        }
    }

    pub fn cloud_preview_file(&self, platform: &str, f: ShareFile) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let p = platform.to_string();
            b.spawn(move |b| {
                let b_late = b.clone();
                let on_err: yunx_host::PreviewErrorCallback = std::sync::Arc::new(move |err| {
                    b_late.send(AppMsg::Toast {
                        text: format!("预览失败：{err}"),
                        kind: ToastKind::Error,
                    });
                });
                match yunx_host::cloud_preview_play_with_callback(&c, &p, &f, Some(on_err)) {
                    Ok(state) if state == "ffplay-buffering" => b.send(AppMsg::Toast {
                        text: "已启动 ffplay，正在缓冲视频…".into(),
                        kind: ToastKind::Info,
                    }),
                    Ok(_) => b.send(AppMsg::Toast {
                        text: "已启动 ffplay 预览".into(),
                        kind: ToastKind::Success,
                    }),
                    Err(e) => b.send(AppMsg::Toast {
                        text: format!("预览失败：{e}"),
                        kind: ToastKind::Error,
                    }),
                }
            });
        }
    }

    pub fn cloud_create_share(&self, platform: &str) {
        let fids: Vec<String> = self
            .drive_selected
            .iter()
            .filter_map(|&i| self.drive_files.get(i).map(|f| f.fid.clone()))
            .collect();
        if fids.is_empty() {
            return;
        }
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let p = platform.to_string();
            let title = self.share_create_title.clone();
            let pass = self.share_create_pass.clone();
            b.spawn(move |b| match c.cloud_share(&p, &fids, &title, &pass, None) {
                Ok(v) if json_ok(&v) => {
                    let url = v
                        .get("url")
                        .and_then(|x| x.as_str())
                        .unwrap_or_default()
                        .to_string();
                    b.send(AppMsg::CloudShareCreated(Ok(url)));
                }
                Ok(v) => b.send(AppMsg::CloudShareCreated(Err(json_error(&v)))),
                Err(e) => b.send(AppMsg::CloudShareCreated(Err(e.to_string()))),
            });
        }
    }

    // ---- Dir picker helpers ----

    pub fn open_dir_picker_for_share(&mut self, platform: &str) {
        self.dir_picker_for_share = true;
        self.dir_picker_platform = platform.to_lowercase();
        self.dir_picker_crumbs.clear();
        self.load_dir_picker("0", None);
    }

    pub fn open_dir_picker_for_move(&mut self, platform: &str) {
        self.dir_picker_for_share = false;
        self.dir_picker_platform = platform.to_lowercase();
        self.dir_picker_crumbs.clear();
        self.load_dir_picker("0", None);
    }

    pub fn load_dir_picker(&self, fid: &str, push_crumb: Option<(String, String)>) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let p = self.dir_picker_platform.clone();
            let f = fid.to_string();
            b.spawn(move |b| {
                let res = c.cloud_list(&p, &f).map_err(|e| e.to_string());
                b.send(AppMsg::DirPickerLoaded {
                    push_crumb,
                    result: res,
                });
            });
        }
    }

    pub fn navigate_dir_picker(&mut self, depth: usize) {
        if depth == 0 {
            self.dir_picker_crumbs.clear();
            self.load_dir_picker("0", None);
        } else if depth <= self.dir_picker_crumbs.len() {
            let (fid, _) = self.dir_picker_crumbs[depth - 1].clone();
            self.dir_picker_crumbs.truncate(depth);
            self.load_dir_picker(&fid, None);
        }
    }

    pub fn confirm_dir_picker(&mut self) {
        let target_fid = self.dir_picker_fid.clone();
        if self.dir_picker_for_share {
            let files: Vec<ShareFile> = self
                .share_selected
                .iter()
                .filter_map(|&i| self.share_files.get(i).cloned())
                .collect();
            if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
                b.spawn(move |b| match c.share_transfer_batch(&files, &target_fid) {
                    Ok(v) if json_ok(&v) => b.send(AppMsg::ShareTransferDone(Ok("转存成功".into()))),
                    Ok(v) => b.send(AppMsg::ShareTransferDone(Err(json_error(&v)))),
                    Err(e) => b.send(AppMsg::ShareTransferDone(Err(e.to_string()))),
                });
            }
        } else {
            let plat = self.drive_platform.clone();
            let files: Vec<ShareFile> = self
                .drive_selected
                .iter()
                .filter_map(|&i| self.drive_files.get(i).cloned())
                .collect();
            let target_path = self
                .dir_picker_crumbs
                .iter()
                .map(|(_, n)| n.as_str())
                .collect::<Vec<_>>()
                .join("/");
            if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
                b.spawn(move |b| match c.cloud_move(&plat, &files, &target_fid, &target_path) {
                    Ok(v) if json_ok(&v) => b.send(AppMsg::CloudActionDone(Ok("移动成功".into()))),
                    Ok(v) => b.send(AppMsg::CloudActionDone(Err(json_error(&v)))),
                    Err(e) => b.send(AppMsg::CloudActionDone(Err(e.to_string()))),
                });
            }
        }
    }

    // ---- Video helpers ----

    pub fn submit_video_parse(&mut self, quality_id: &str) {
        let url = self.video_input.trim().to_string();
        if url.is_empty() {
            return;
        }
        let q = quality_id.to_string();
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            self.video_busy = true;
            b.spawn(move |b| {
                let res = c.video_parse(&url, &q).map_err(|e| e.to_string());
                b.send(AppMsg::VideoParsed(res));
            });
        }
    }

    pub fn download_current_video(&self) {
        let url = self.video_input.trim().to_string();
        let q = self.video_quality.clone();
        let mode = self.video_mode.clone();
        let dir = self.default_save_dir();
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| match c.video_download(&url, &q, &dir, &mode) {
                Ok(v) if json_ok(&v) => b.send(AppMsg::Toast {
                    text: "视频下载任务已入队".into(),
                    kind: ToastKind::Success,
                }),
                Ok(v) => b.send(AppMsg::Toast {
                    text: json_error(&v),
                    kind: ToastKind::Error,
                }),
                Err(e) => b.send(AppMsg::Toast {
                    text: e.to_string(),
                    kind: ToastKind::Error,
                }),
            });
        }
    }

    pub fn preview_video_media(&self, media: &yunx_core::VideoMedia, title: &str) {
        let req = yunx_host::MediaPreviewRequest {
            url: media.url.clone(),
            preview_url: media.preview_url.clone(),
            audio_url: media.audio_url.clone(),
            is_hls: media.is_hls,
            title: title.to_string(),
            headers: media.headers.clone(),
        };
        let core = self.core.clone();
        if let Some(b) = self.bus.clone() {
            b.spawn(move |b| {
                let b_late = b.clone();
                let on_err: yunx_host::PreviewErrorCallback = std::sync::Arc::new(move |err| {
                    b_late.send(AppMsg::Toast {
                        text: format!("预览失败：{err}"),
                        kind: ToastKind::Error,
                    });
                });
                match yunx_host::preview_play_media(core.as_ref(), &req, Some(on_err)) {
                    Ok(state) if state == "ffplay-buffering" => b.send(AppMsg::Toast {
                        text: "已启动 ffplay，正在缓冲视频…".into(),
                        kind: ToastKind::Info,
                    }),
                    Ok(_) => b.send(AppMsg::Toast {
                        text: "已启动 ffplay 预览".into(),
                        kind: ToastKind::Success,
                    }),
                    Err(e) => b.send(AppMsg::Toast {
                        text: format!("预览失败：{e}"),
                        kind: ToastKind::Error,
                    }),
                }
            });
        }
    }

    // ---- Download actions ----

    pub fn submit_normal_download(&self, source: String, save_dir: String, if_exists: IfExists) {
        if let (Some(nd), Some(b)) = (self.normal_dl.clone(), self.bus.clone()) {
            let src_c = source.clone();
            let dir_c = save_dir.clone();
            b.spawn(move |b| {
                let res = nd.submit_opts(
                    &src_c,
                    &dir_c,
                    yunx_downloadd::SubmitOpts { if_exists },
                );
                b.send(AppMsg::NormalSubmitResult {
                    source: src_c,
                    save_dir: dir_c,
                    result: res,
                });
            });
        }
    }

    pub fn pause_task(&self, is_cloud: bool, id: i64) {
        if let Some(b) = self.bus.clone() {
            let c = self.core.clone();
            let nd = self.normal_dl.clone();
            b.spawn(move |_| {
                if is_cloud {
                    if let Some(c) = c {
                        let _ = c.download_pause(id);
                    }
                } else if let Some(nd) = nd {
                    let _ = nd.pause(id);
                }
            });
        }
    }

    pub fn resume_task(&self, is_cloud: bool, id: i64) {
        if let Some(b) = self.bus.clone() {
            let c = self.core.clone();
            let nd = self.normal_dl.clone();
            b.spawn(move |_| {
                if is_cloud {
                    if let Some(c) = c {
                        let _ = c.download_resume(id);
                    }
                } else if let Some(nd) = nd {
                    let _ = nd.resume(id);
                }
            });
        }
    }

    pub fn remove_task(&self, is_cloud: bool, id: i64, delete_local: bool) {
        if let Some(b) = self.bus.clone() {
            let c = self.core.clone();
            let nd = self.normal_dl.clone();
            b.spawn(move |b| {
                if is_cloud {
                    if let Some(c) = c {
                        let _ = c.download_remove(id, delete_local);
                    }
                } else if let Some(nd) = nd {
                    if delete_local {
                        let _ = nd.remove_file(id);
                    } else {
                        let _ = nd.remove(id);
                    }
                }
                b.send(AppMsg::Toast {
                    text: if delete_local {
                        "已移除并删除文件".into()
                    } else {
                        "已移除记录".into()
                    },
                    kind: ToastKind::Info,
                });
            });
        }
    }

    pub fn pause_all_downloads(&self) {
        if let Some(b) = self.bus.clone() {
            let c = self.core.clone();
            let nd = self.normal_dl.clone();
            b.spawn(move |_| {
                if let Some(c) = c {
                    let _ = c.download_pause_all();
                }
                if let Some(nd) = nd {
                    nd.pause_all();
                }
            });
        }
    }

    pub fn resume_all_downloads(&self) {
        if let Some(b) = self.bus.clone() {
            let c = self.core.clone();
            let nd = self.normal_dl.clone();
            b.spawn(move |_| {
                if let Some(c) = c {
                    let _ = c.download_resume_all();
                }
                if let Some(nd) = nd {
                    nd.resume_all();
                }
            });
        }
    }

    /// #7：一键重试所有失败任务（云盘 + 普通下载）
    pub fn retry_failed_downloads(&mut self) {
        let failed_cloud: Vec<i64> = self
            .cloud_tasks
            .iter()
            .filter(|c| !matches!(c.status, 0 | 1 | 2 | 3))
            .map(|c| c.task_id)
            .collect();
        let failed_normal: Vec<i64> = self
            .normal_tasks
            .iter()
            .filter(|n| {
                !matches!(
                    n.status.as_str(),
                    "active" | "pending" | "queued" | "paused" | "done" | "completed"
                )
            })
            .map(|n| n.id)
            .collect();
        let total = failed_cloud.len() + failed_normal.len();
        if total == 0 {
            self.push_toast("当前没有失败的任务", ToastKind::Info);
            return;
        }
        if let Some(b) = self.bus.clone() {
            let c = self.core.clone();
            let nd = self.normal_dl.clone();
            b.spawn(move |_| {
                if let Some(c) = c {
                    for id in failed_cloud {
                        let _ = c.download_resume(id);
                    }
                }
                if let Some(nd) = nd {
                    for id in failed_normal {
                        let _ = nd.resume(id);
                    }
                }
            });
        }
        self.push_toast(format!("已重试 {total} 个失败任务"), ToastKind::Success);
    }

    pub fn remove_completed_downloads(&self, delete_local: bool) {
        if let Some(b) = self.bus.clone() {
            let c = self.core.clone();
            let nd = self.normal_dl.clone();
            b.spawn(move |b| {
                if let Some(c) = c {
                    let _ = c.download_remove_completed(delete_local);
                }
                if let Some(nd) = nd {
                    let _ = nd.remove_completed(delete_local);
                }
                b.send(AppMsg::Toast {
                    text: if delete_local {
                        "已清理已完成任务并删除本地文件".into()
                    } else {
                        "已清理已完成任务记录".into()
                    },
                    kind: ToastKind::Success,
                });
            });
        }
    }

    pub fn redownload_cloud_task(&self, id: i64) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| match c.download_redownload(id) {
                Ok(v) if json_ok(&v) => b.send(AppMsg::Toast {
                    text: "已重新发起下载".into(),
                    kind: ToastKind::Success,
                }),
                Ok(v) => b.send(AppMsg::Toast {
                    text: json_error(&v),
                    kind: ToastKind::Error,
                }),
                Err(e) => b.send(AppMsg::Toast {
                    text: e.to_string(),
                    kind: ToastKind::Error,
                }),
            });
        }
    }

    pub fn copy_task_link(&self, id: i64) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                if let Ok(v) = c.download_get_link(id)
                    && let Some(url) = v.get("url").and_then(|x| x.as_str())
                    && let Ok(mut clip) = arboard::Clipboard::new()
                {
                    let _ = clip.set_text(url.to_string());
                    b.send(AppMsg::Toast {
                        text: "直链已复制到剪贴板".into(),
                        kind: ToastKind::Success,
                    });
                }
            });
        }
    }

    pub fn open_debug_modal(&mut self, id: i64) {
        self.debug_info = None;
        self.debug_export_path.clear();
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                let res = c.download_debug_info(id, 200).map_err(|e| e.to_string());
                b.send(AppMsg::DebugInfoLoaded(res));
            });
        }
    }

    pub fn export_debug_report(&self, id: i64) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| match c.download_debug_export(id) {
                Ok(v) if json_ok(&v) => {
                    let p = v
                        .get("path")
                        .and_then(|x| x.as_str())
                        .unwrap_or_default()
                        .to_string();
                    b.send(AppMsg::DebugExported(Ok(p)));
                }
                Ok(v) => b.send(AppMsg::DebugExported(Err(json_error(&v)))),
                Err(e) => b.send(AppMsg::DebugExported(Err(e.to_string()))),
            });
        }
    }

    pub fn preempt_debug_chunk(&self, id: i64, key: &str) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let k = key.to_string();
            b.spawn(move |b| {
                let _ = c.download_debug_preempt(id, &k);
                let res = c.download_debug_info(id, 200).map_err(|e| e.to_string());
                b.send(AppMsg::DebugInfoLoaded(res));
            });
        }
    }

    // ---- Bookmarks ----

    pub fn add_bookmark_from_modal(&self) {
        let link = self.bm_new_link.trim().to_string();
        let title = self.bm_new_title.trim().to_string();
        let pwd = self.bm_new_pwd.trim().to_string();
        let cat = self.bm_new_cat.trim().to_string();
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                let plat = c
                    .parse_share(&link)
                    .ok()
                    .and_then(|p| p.platform)
                    .unwrap_or_default();
                let _ = c.bookmark_add(&link, &title, &plat, &pwd, &cat);
                if let Ok(list) = c.bookmark_list() {
                    b.send(AppMsg::BookmarksLoaded(list));
                }
                b.send(AppMsg::Toast {
                    text: "已添加收藏".into(),
                    kind: ToastKind::Success,
                });
            });
        }
    }

    pub fn delete_bookmark(&self, id: i64) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                let _ = c.bookmark_delete(id);
                if let Ok(list) = c.bookmark_list() {
                    b.send(AppMsg::BookmarksLoaded(list));
                }
            });
        }
    }

    // ---- Accounts & CDP login ----

    pub fn open_login_modal(&mut self, platform: &str, is_video: bool, new_account: bool) {
        self.login_platform = platform.to_string();
        self.login_is_video = is_video;
        self.login_new_account = new_account;
        self.login_cookie_input.clear();
        self.login_account_input.clear();
        self.login_password_input.clear();
        self.login_status.clear();
        self.login_in_progress = false;
        self.login_failed = false;
        self.close_login_modal = false;
        let has_cdp = if is_video {
            yunx_cdp::find_video_login_spec(platform).is_some()
        } else {
            yunx_cdp::find_cloud_login_spec(platform).is_some()
        };
        self.login_tab = if has_cdp {
            LoginTab::BrowserCdp
        } else {
            LoginTab::Cookie
        };
        self.show_login_modal = true;
    }

    pub fn start_browser_login(&mut self) {
        let Some(b) = self.bus.clone() else {
            return;
        };
        let plat = self.login_platform.clone();
        let is_video = self.login_is_video;
        let new_account = self.login_new_account;
        let spec_opt = if is_video {
            yunx_cdp::find_video_login_spec(&plat)
        } else {
            yunx_cdp::find_cloud_login_spec(&plat)
        };
        let Some(spec) = spec_opt else {
            self.push_toast("该平台暂不支持浏览器登录，请使用粘贴凭证或密码登录", ToastKind::Warning);
            return;
        };
        let custom_browser = self
            .browser_path_shared
            .as_ref()
            .and_then(|sh| sh.read().ok().and_then(|g| g.clone()));
        let cancel = Arc::new(AtomicBool::new(false));
        self.login_cancel = Some(cancel.clone());
        self.login_in_progress = true;
        self.login_failed = false;
        self.close_login_modal = false;
        self.login_status = "正在启动系统浏览器…".to_string();

        let core = self.core.clone();
        // #9：浏览器交互登录是分钟级长阻塞（等待用户在浏览器完成授权），
        // 走独立线程避免占住共享任务池饿死高频短任务
        b.spawn_dedicated(move |b| {
            let b_st = b.clone();
            let res = yunx_cdp::web_login(
                custom_browser.map(PathBuf::from),
                spec,
                cancel,
                move |status: String| {
                    b_st.send(AppMsg::BrowserLoginStatus { status });
                },
            );
            match res {
                Ok(cred) => {
                    if let Some(c) = core {
                        let save_res = if is_video {
                            c.video_login_cookie(&plat, &cred)
                        } else {
                            c.account_login_cookie(&plat, &cred, new_account)
                        };
                        match save_res {
                            Ok(v) if json_ok(&v) => b.send(AppMsg::BrowserLoginDone {
                                platform: plat,
                                is_video,
                                result: Ok("登录成功并已保存凭证".into()),
                            }),
                            Ok(v) => b.send(AppMsg::BrowserLoginDone {
                                platform: plat,
                                is_video,
                                result: Err(json_error(&v)),
                            }),
                            Err(e) => b.send(AppMsg::BrowserLoginDone {
                                platform: plat,
                                is_video,
                                result: Err(e.to_string()),
                            }),
                        }
                    } else {
                        b.send(AppMsg::BrowserLoginDone {
                            platform: plat,
                            is_video,
                            result: Err("核心未初始化".into()),
                        });
                    }
                }
                Err(e) => b.send(AppMsg::BrowserLoginDone {
                    platform: plat,
                    is_video,
                    result: Err(e),
                }),
            }
        });
    }

    pub fn cancel_browser_login(&mut self) {
        if let Some(c) = self.login_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        self.login_in_progress = false;
        self.login_failed = false;
        self.login_status = "已取消".to_string();
    }

    pub fn submit_cookie_login(&self) {
        let plat = self.login_platform.clone();
        let is_video = self.login_is_video;
        let new_acct = self.login_new_account;
        let cred = self.login_cookie_input.trim().to_string();
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                let r = if is_video {
                    c.video_login_cookie(&plat, &cred)
                } else {
                    c.account_login_cookie(&plat, &cred, new_acct)
                };
                match r {
                    Ok(v) if json_ok(&v) => b.send(AppMsg::AccountVerifyDone {
                        platform: plat,
                        is_video,
                        result: Ok(()),
                    }),
                    Ok(v) => b.send(AppMsg::AccountVerifyDone {
                        platform: plat,
                        is_video,
                        result: Err(json_error(&v)),
                    }),
                    Err(e) => b.send(AppMsg::AccountVerifyDone {
                        platform: plat,
                        is_video,
                        result: Err(e.to_string()),
                    }),
                }
            });
        }
    }

    pub fn submit_password_login(&self) {
        let plat = self.login_platform.clone();
        let acct = self.login_account_input.trim().to_string();
        let pwd = self.login_password_input.clone();
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| match c.account_login_password(&plat, &acct, &pwd) {
                Ok(v) if json_ok(&v) => b.send(AppMsg::AccountVerifyDone {
                    platform: plat,
                    is_video: false,
                    result: Ok(()),
                }),
                Ok(v) => b.send(AppMsg::AccountVerifyDone {
                    platform: plat,
                    is_video: false,
                    result: Err(json_error(&v)),
                }),
                Err(e) => b.send(AppMsg::AccountVerifyDone {
                    platform: plat,
                    is_video: false,
                    result: Err(e.to_string()),
                }),
            });
        }
    }

    pub fn set_primary_account(&self, platform: &str, id: &str) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let p = platform.to_string();
            let i = id.to_string();
            b.spawn(move |b| {
                let _ = c.account_set_primary(&p, &i);
                if let Ok(list) = c.accounts_list() {
                    b.send(AppMsg::AccountsLoaded(list));
                }
                b.send(AppMsg::Toast {
                    text: "已切换主账号".into(),
                    kind: ToastKind::Success,
                });
            });
        }
    }

    pub fn remove_account(&self, platform: &str, id: &str) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let p = platform.to_string();
            let i = id.to_string();
            b.spawn(move |b| {
                let _ = c.account_remove(&p, &i);
                if let Ok(list) = c.accounts_list() {
                    b.send(AppMsg::AccountsLoaded(list));
                }
                b.send(AppMsg::Toast {
                    text: "已移除账号".into(),
                    kind: ToastKind::Info,
                });
            });
        }
    }

    // ---- Plugins, Trackers, Storage, Legacy Import, Updates ----

    pub fn fetch_best_trackers(&self) {
        if let Some(b) = self.bus.clone() {
            b.spawn(|b| {
                let res = yunx_host::fetch_url("https://cf.trackerslist.com/best.txt")
                    .map(|body| yunx_downloadd::manager::normalize_tracker_list(&body));
                b.send(AppMsg::TrackersFetched(res));
            });
        }
    }

    pub fn install_plugin_from_url(&self, url: String) {
        if let (Some(pm), Some(b)) = (self.plugins.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                let body = match yunx_host::fetch_url(&url) {
                    Ok(t) => t,
                    Err(e) => {
                        b.send(AppMsg::Toast {
                            text: format!("下载插件失败：{e}"),
                            kind: ToastKind::Error,
                        });
                        return;
                    }
                };
                let (plugins, warnings) = {
                    let m = pm.lock().unwrap_or_else(|e| e.into_inner());
                    match m.install("", &body) {
                        Ok(p) => {
                            b.send(AppMsg::Toast {
                                text: format!("已安装插件：{}", p.name),
                                kind: ToastKind::Success,
                            });
                        }
                        Err(e) => b.send(AppMsg::Toast {
                            text: format!("安装失败：{e}"),
                            kind: ToastKind::Error,
                        }),
                    }
                    m.list()
                };
                b.send(AppMsg::PluginsLoaded { plugins, warnings });
            });
        }
    }

    pub fn install_plugin_from_file(&self, path: PathBuf) {
        if let (Some(pm), Some(b)) = (self.plugins.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                let body = match std::fs::read_to_string(&path) {
                    Ok(t) => t,
                    Err(e) => {
                        b.send(AppMsg::Toast {
                            text: format!("读取插件文件失败：{e}"),
                            kind: ToastKind::Error,
                        });
                        return;
                    }
                };
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .trim_end_matches(".user")
                    .to_string();
                let (plugins, warnings) = {
                    let m = pm.lock().unwrap_or_else(|e| e.into_inner());
                    match m.install(&stem, &body) {
                        Ok(p) => b.send(AppMsg::Toast {
                            text: format!("已安装插件：{}", p.name),
                            kind: ToastKind::Success,
                        }),
                        Err(e) => b.send(AppMsg::Toast {
                            text: format!("安装失败：{e}"),
                            kind: ToastKind::Error,
                        }),
                    }
                    m.list()
                };
                b.send(AppMsg::PluginsLoaded { plugins, warnings });
            });
        }
    }

    pub fn set_plugin_enabled(&self, id: &str, enabled: bool) {
        if let (Some(pm), Some(b)) = (self.plugins.clone(), self.bus.clone()) {
            let pid = id.to_string();
            b.spawn(move |b| {
                let (plugins, warnings) = {
                    let m = pm.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = m.set_enabled(&pid, enabled);
                    m.list()
                };
                b.send(AppMsg::PluginsLoaded { plugins, warnings });
            });
        }
    }

    pub fn delete_plugin(&self, id: &str) {
        if let (Some(pm), Some(b)) = (self.plugins.clone(), self.bus.clone()) {
            let pid = id.to_string();
            b.spawn(move |b| {
                let (plugins, warnings) = {
                    let m = pm.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = m.delete(&pid);
                    m.list()
                };
                b.send(AppMsg::PluginsLoaded { plugins, warnings });
            });
        }
    }

    pub fn migrate_storage_db(&self) {
        let target = self.migrate_target_dir.trim().to_string();
        if target.is_empty() {
            return;
        }
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                if let Ok(r) = c.storage_migrate_db(&target) {
                    b.send(AppMsg::StorageMigrated(r));
                }
            });
        }
    }

    pub fn apply_encryption_level(&self) {
        let lvl = self.settings.db_encryption_level.clone();
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| match c.storage_apply_encryption(&lvl) {
                Ok(v) if json_ok(&v) => b.send(AppMsg::EncryptionApplied(Ok("加密等级已更新".into()))),
                Ok(v) => b.send(AppMsg::EncryptionApplied(Err(json_error(&v)))),
                Err(e) => b.send(AppMsg::EncryptionApplied(Err(e.to_string()))),
            });
        }
    }

    pub fn export_auth_backup(&self) {
        let path = self.auth_backup_path.trim().to_string();
        let pwd = self.auth_backup_pwd.clone();
        if path.is_empty() || pwd.is_empty() {
            return;
        }
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| match c.auth_export(&path, &pwd) {
                Ok(v) if json_ok(&v) => b.send(AppMsg::AuthBackupDone(Ok("凭证备份已导出".into()))),
                Ok(v) => b.send(AppMsg::AuthBackupDone(Err(json_error(&v)))),
                Err(e) => b.send(AppMsg::AuthBackupDone(Err(e.to_string()))),
            });
        }
    }

    pub fn import_auth_backup(&self) {
        let path = self.auth_backup_path.trim().to_string();
        let pwd = self.auth_backup_pwd.clone();
        if path.is_empty() || pwd.is_empty() {
            return;
        }
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| match c.auth_import(&path, &pwd) {
                Ok(v) if json_ok(&v) => b.send(AppMsg::AuthBackupDone(Ok("凭证备份已导入".into()))),
                Ok(v) => b.send(AppMsg::AuthBackupDone(Err(json_error(&v)))),
                Err(e) => b.send(AppMsg::AuthBackupDone(Err(e.to_string()))),
            });
        }
    }

    pub fn check_legacy_import(&mut self) {
        let gate = self.core.as_ref().map(|c| c.gate().clone());
        let st = yunx_host::legacy_import_status(gate.as_ref());
        if st.available {
            self.legacy_status = Some(st);
            self.show_legacy_modal = true;
        } else {
            self.push_toast("未检测到可导入的原版数据", ToastKind::Info);
        }
    }

    pub fn decide_legacy_import(&self, do_import: bool) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let gate = c.gate().clone();
            // #9：原版数据导入可能涉及大批量文件复制，走独立线程不占共享池
            b.spawn_dedicated(move |b| {
                let res = yunx_host::legacy_import_decide(do_import, Some(&gate));
                b.send(AppMsg::LegacyDecided(res));
            });
        }
    }

    pub fn decide_bridge_hook(&mut self, id: &str, action: &str) {
        if let Some(ref br) = self.bridge {
            br.decide(id, action, Some(self.default_save_dir()));
        }
        self.bridge_hook_queue.retain(|r| r.id != id);
    }

    pub fn load_announcements(&self) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                if let Ok(r) = c.announcements_list(1) {
                    b.send(AppMsg::AnnouncementsLoaded {
                        items: r.announcements,
                    });
                }
            });
        }
    }

    pub fn open_announcement_detail(&self, id: &str) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            let id_c = id.to_string();
            b.spawn(move |b| {
                let _ = c.announcement_mark_read(&id_c);
                let res = c.announcement_detail(&id_c).map_err(|e| e.to_string());
                b.send(AppMsg::AnnouncementDetail(res));
            });
        }
    }

    pub fn check_update(&self) {
        if let (Some(c), Some(b)) = (self.core.clone(), self.bus.clone()) {
            b.spawn(move |b| {
                let res = c.update_check().map_err(|e| e.to_string());
                b.send(AppMsg::UpdateChecked(res));
            });
        }
    }

    fn render_sidebar(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        let accent = t.accent;
        let surface = t.surface;
        let border = t.border;
        let success = t.success;
        let warning = t.warning;
        let (active_count, _, _, total_speed) = self.download_kpis();
        let browser_ready = self
            .host_status
            .get("browserPath")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        let dark = self.is_dark(ui);

        ui.row().h_fill().children(|ui| {
            ui.container(
                Style::column()
                    .w(234)
                    .h_fill()
                    .p(14)
                    .gap(12)
                    .bg(surface),
            )
            .children(|ui| {
                // Brand block
                ui.row().w_fill().px(6).py(4).gap(10).items_center().children(|ui| {
                    brand_logo(ui, 32.0);
                    ui.column().gap(1).children(|ui| {
                        ui.text(platform::app_display_name()).text_size(16).font_bold();
                        ui.text(format!("v{} · 原生版", self.version))
                            .text_size(11)
                            .muted();
                    });
                });

                ui.container(Style::row().w_fill().h(1).bg(border))
                    .children(|_| {});

                // Navigation items
                let items = [
                    (Tab::Resolve, IconName::Link, "解析中心", 0usize),
                    (Tab::Drive, IconName::HardDrive, "我的网盘", 0usize),
                    (Tab::Video, IconName::Film, "视频解析", 0usize),
                    (Tab::Download, IconName::Download, "下载管理", active_count),
                    (Tab::Bookmarks, IconName::Bookmark, "收藏夹", 0usize),
                    (Tab::Settings, IconName::Settings, "设置中心", 0usize),
                ];

                ui.column().w_fill().gap(4).children(|ui| {
                    for (tab, icon, label, badge_n) in items {
                        let sel = self.active_tab == tab;
                        ui.key(label, |ui| {
                            ui.container(
                                Style::row()
                                    .w_fill()
                                    .px(10)
                                    .py(8)
                                    .gap(9)
                                    .items_center()
                                    .justify_between()
                                    .bg(if sel {
                                        accent.alpha(0.12)
                                    } else {
                                        cpui::Color::hex(0).alpha(0.0)
                                    })
                                    .rounded(t.radius),
                            )
                            .children(|ui| {
                                ui.row().gap(9).items_center().w(Sizing::FILL).children(|ui| {
                                    ui.container(
                                        Style::row()
                                            .w(3)
                                            .h(16)
                                            .rounded(999)
                                            .bg(if sel {
                                                accent
                                            } else {
                                                cpui::Color::hex(0).alpha(0.0)
                                            }),
                                    )
                                    .children(|_| {});
                                    ui.icon(icon)
                                        .size(16)
                                        .text_color(if sel { accent } else { t.muted_foreground });
                                    let btn = ui.button(label).ghost().small();
                                    if btn.clicked() {
                                        self.active_tab = tab;
                                        if tab == Tab::Download {
                                            self.refresh_downloads();
                                        }
                                    }
                                });
                                if badge_n > 0 {
                                    ui.container(
                                        Style::row()
                                            .px(7)
                                            .py(2)
                                            .bg(accent)
                                            .rounded(999),
                                    )
                                    .children(|ui| {
                                        ui.text(badge_n.to_string())
                                            .text_size(11)
                                            .font_semibold()
                                            .text_color(t.accent_foreground);
                                    });
                                }
                            });
                        });
                    }
                });

                ui.spacer();

                // Bottom mini status card
                ui.container(
                    Style::column()
                        .w_fill()
                        .px(10)
                        .py(10)
                        .gap(8)
                        .bg(t.muted)
                        .rounded(t.radius_lg),
                )
                .children(|ui| {
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.container(
                                Style::row()
                                    .w(7)
                                    .h(7)
                                    .rounded(999)
                                    .bg(if active_count > 0 {
                                        success
                                    } else {
                                        t.muted_foreground.alpha(0.45)
                                    }),
                            )
                            .children(|_| {});
                            ui.text("总速度").text_size(11).muted();
                        });
                        ui.text(fmt_speed(total_speed))
                            .text_size(11)
                            .font_semibold()
                            .mono();
                    });

                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.container(
                                Style::row()
                                    .w(7)
                                    .h(7)
                                    .rounded(999)
                                    .bg(if browser_ready { success } else { warning }),
                            )
                            .children(|_| {});
                            ui.text("CDP 浏览器").text_size(11).muted();
                        });
                        ui.text(if browser_ready { "就绪" } else { "待配置" })
                            .text_size(11)
                            .text_color(if browser_ready { success } else { warning });
                    });

                    // #14：aria2 引擎状态灯（与 CDP 浏览器并列）
                    let (aria2_label, aria2_ok) = if self.aria2_status.running {
                        ("运行中", true)
                    } else if self.aria2_status.found {
                        ("就绪", true)
                    } else {
                        ("未找到", false)
                    };
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.container(
                                Style::row()
                                    .w(7)
                                    .h(7)
                                    .rounded(999)
                                    .bg(if aria2_ok { success } else { warning }),
                            )
                            .children(|_| {});
                            ui.text("aria2 引擎").text_size(11).muted();
                        });
                        ui.text(aria2_label)
                            .text_size(11)
                            .text_color(if aria2_ok { success } else { warning });
                    });

                    ui.container(Style::row().w_fill().h(1).bg(border))
                        .children(|_| {});

                    // #14：明确短标签替代原纯图标按钮（公告 / 浅色|深色 / 更新）
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        if ui.button("公告").ghost().small().icon(IconName::Bell).clicked() {
                            self.load_announcements();
                            ui.open_dialog("announcements_modal");
                        }
                        if ui
                            .button(if dark { "浅色" } else { "深色" })
                            .ghost()
                            .small()
                            .icon(if dark { IconName::Sun } else { IconName::Moon })
                            .clicked()
                        {
                            let next = if dark { 1 } else { 2 };
                            self.settings.dark_mode = next;
                            self.update_setting("darkMode", &next.to_string());
                        }
                        if ui.button("更新").ghost().small().icon(IconName::Refresh).clicked() {
                            self.check_update();
                            self.active_tab = Tab::Settings;
                            self.settings_tab = SettingsTab::About;
                        }
                    });
                });
            });

            // 1px vertical sidebar divider
            ui.container(Style::column().w(1).h_fill().bg(border))
                .children(|_| {});
        });
    }
}

impl App for YunxApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        // 仅在主题参数变化时重建并下发 Theme（避免每帧无效克隆）
        let dark = self.is_dark(ui);
        let seed = if self.settings.theme_seed_color > 0 {
            self.settings.theme_seed_color as u32
        } else {
            0x3B63D6
        };
        let theme_key = (dark, seed, self.compact_mode);
        if self.last_theme_key != Some(theme_key) {
            self.last_theme_key = Some(theme_key);
            ui.set_theme(build_theme(dark, seed, self.compact_mode));
        }
        ui.set_toast_position(ToastPosition::BottomRight);

        // 跨平台关窗快捷键（macOS ⌘W / Windows & Linux Alt+F4）：必须在所有分支前拦截，
        // 统一走 ui.request_close() 触发 close_requested（严禁 ui.close_window()）。
        platform::handle_close_window_shortcut(ui);

        // #16：每帧开头清零文本输入聚焦上报，随后各视图渲染时置位
        self.text_editing = false;

        // #13：全局快捷键（聚焦文本输入时 CPUI 自动将粘贴判为 claimed，不会触发）
        let any_dialog_open = DIALOG_KEYS.iter().any(|k| ui.is_dialog_open(k));
        if !any_dialog_open {
            if ui.shortcut_pressed(Shortcut::command('n')) {
                self.prepare_add_download();
                ui.open_dialog("add_normal_dl_modal");
            }
            for (ch, tab) in [
                ('1', Tab::Resolve),
                ('2', Tab::Drive),
                ('3', Tab::Video),
                ('4', Tab::Download),
                ('5', Tab::Bookmarks),
                ('6', Tab::Settings),
            ] {
                if ui.shortcut_pressed(Shortcut::command(ch)) {
                    self.active_tab = tab;
                    if tab == Tab::Download {
                        self.refresh_downloads();
                    }
                    break;
                }
            }
            if ui.shortcut_pressed(Shortcut::command('r')) {
                self.refresh_current_tab();
            }
        }
        if ui.shortcut_pressed(Shortcut::command('v'))
            && let Some(text) = ui.clipboard_text()
            && let Some(link) = yunx_host::watchers::extract_share_link(&text)
            && self.clipboard_suggestion.as_deref() != Some(link.as_str())
        {
            self.clipboard_suggestion = Some(link);
        }

        // Drain queued toast notifications
        let toasts: Vec<_> = self.pending_toasts.drain(..).collect();
        for (text, kind) in toasts {
            let t = ui.toast(text);
            match kind {
                ToastKind::Success => {
                    let _ = t.success();
                }
                ToastKind::Warning => {
                    let _ = t.warning();
                }
                ToastKind::Error => {
                    let _ = t.danger();
                }
                ToastKind::Info => {}
            }
        }

        let bg = ui.theme().background;
        ui.row().w_fill().h_fill().bg(bg).children(|ui| {
            self.render_sidebar(ui);
            ui.column().w(Sizing::FILL).h_fill().children(|ui| {
                // #12：全局剪贴板链接提示条（所有页面统一渲染；解析中心不再单独渲染避免双条）
                if let Some(clip_link) = self.clipboard_suggestion.clone() {
                    let t = ui.theme();
                    let (accent, radius) = (t.accent, t.radius);
                    let lower = clip_link.to_ascii_lowercase();
                    let direct_scheme = [
                        "magnet:?", "ed2k://", "thunder://", "flashget://", "qqdl://",
                        "ftp://", "ftps://", "sftp://", "http://", "https://",
                    ]
                    .iter()
                    .any(|s| lower.starts_with(s));
                    ui.container(
                        Style::row()
                            .w_fill()
                            .px(14)
                            .py(9)
                            .gap(10)
                            .items_center()
                            .justify_between()
                            .bg(accent.alpha(0.08))
                            .border(1, accent.alpha(0.28))
                            .rounded(radius),
                    )
                    .children(|ui| {
                        ui.row().gap(8).items_center().w(Sizing::FILL).children(|ui| {
                            ui.icon(IconName::Link).size(15).text_color(accent);
                            ui.text("检测到剪贴板链接：").text_sm().font_semibold();
                            ui.text(&clip_link).text_sm().muted().truncate();
                        });
                        ui.row().gap(6).items_center().children(|ui| {
                            if ui.button("解析").primary().small().clicked() {
                                self.resolve_clipboard_link(clip_link.clone());
                            }
                            if direct_scheme
                                && ui.button("下载").outline().small().clicked()
                            {
                                self.download_clipboard_link(clip_link.clone());
                            }
                            if ui.button("忽略").ghost().small().clicked() {
                                self.clipboard_suggestion = None;
                            }
                        });
                    });
                }

                match self.active_tab {
                    Tab::Resolve => views::resolve::render(self, ui),
                    Tab::Drive => views::drive::render(self, ui),
                    Tab::Video => views::video::render(self, ui),
                    Tab::Download => views::download::render(self, ui),
                    Tab::Bookmarks => views::bookmarks::render(self, ui),
                    Tab::Settings => views::settings::render(self, ui),
                }
            });
        });

        views::modals::render_all(self, ui);

        // #16：按 Esc 隐藏到托盘。在所有视图与弹窗声明完之后再判定：
        // - 弹窗/菜单/气泡打开时 CPUI 已把 Esc 记为 claimed（key_pressed 返回 false）；
        // - 本帧刚被 Esc 关闭的弹窗通过 dialog_dismissed 兜底，避免「关弹窗顺带藏窗口」；
        // - 文本输入聚焦时由输入框先行消费（各视图上报 text_editing）。
        let dialog_active_or_dismissed = DIALOG_KEYS
            .iter()
            .any(|k| ui.is_dialog_open(k) || ui.dialog_dismissed(k));
        if ui.key_pressed(Key::Escape)
            && self.esc_hide_to_tray
            && self.tray.is_some()
            && self.core.is_some()
            && !self.text_editing
            && !dialog_active_or_dismissed
        {
            // 统一走 ui.request_close() → close_requested，确保清理缓存、隐藏 Dock 与堆回收
            self.esc_hide_pending = true;
            ui.request_close();
        }
        if ui.key_pressed(Key::Backspace)
            && !self.text_editing
            && !dialog_active_or_dismissed
        {
            match self.active_tab {
                Tab::Drive if !self.drive_crumbs.is_empty() => {
                    let depth = self.drive_crumbs.len() - 1;
                    self.navigate_drive_crumb(depth);
                }
                Tab::Resolve if self.share_detail.is_some() && !self.share_crumbs.is_empty() => {
                    let depth = self.share_crumbs.len() - 1;
                    self.navigate_share_crumb(depth);
                }
                _ => {}
            }
        }
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        self.init_runtime_once(app);
        self.drain_messages();

        // Single-instance activations (second launch focuses existing window)
        let tokens: Vec<Option<String>> = self
            .single_instance
            .iter()
            .flat_map(SingleInstance::activations)
            .map(|act| act.activation_token().map(ToOwned::to_owned))
            .collect();
        for tok in tokens {
            self.request_open_main(tok);
        }

        // Tray events
        let tray_events: Vec<_> = self.tray.iter().flat_map(Tray::events).collect();
        for ev in tray_events {
            match ev {
                TrayEvent::Clicked => {
                    self.request_open_main(None);
                }
                TrayEvent::Menu(id) => match id.as_str() {
                    "open" => self.request_open_main(None),
                    "downloads" => {
                        self.active_tab = Tab::Download;
                        self.request_open_main(None);
                    }
                    // #5：托盘快捷全部暂停/继续——复用桌面端既有函数，
                    // 并立即刷一轮让任务列表与托盘 Tooltip 马上跟上
                    "pause_all" => {
                        self.pause_all_downloads();
                        self.refresh_downloads();
                    }
                    "resume_all" => {
                        self.resume_all_downloads();
                        self.refresh_downloads();
                    }
                    "quit" => {
                        self.should_quit = true;
                    }
                    _ => {}
                },
                _ => {}
            }
        }

        // Notification clicks
        if self.notifications.as_ref().is_some_and(|n| !n.clicked().is_empty()) {
            self.active_tab = Tab::Download;
            self.request_open_main(None);
        }

        // 零窗口静默启动兜底：无托盘服务时回退弹出主窗，避免应用隐身无入口
        if self.background_hold {
            if !app.windows().is_empty() {
                self.background_hold = false;
            } else if self.tray_tried && self.tray.is_none() {
                self.background_hold = false;
                self.main_closed_to_tray = false;
                self.reopen_main = true;
            }
        }

        // Re-open main window cleanly (Wayland close_to_tray without hide_window freeze)
        let mut opened_this_tick = false;
        if (self.reopen_main || app.reopened()) && !self.should_quit {
            self.reopen_main = false;
            self.background_hold = false;
            self.main_closed_to_tray = false;
            self.esc_hide_pending = false;
            opened_this_tick = true;
            let token = self.reopen_main_token.take();
            platform::set_dock_visible(true);
            app.open_window(Window::MAIN, Self::main_window_options());
            app.focus_window_with_token(Window::MAIN, token.as_deref());
            platform::activate_app_foreground();
            // #9：托盘期轮询暂停后，重开主窗立即刷一轮最新状态
            self.refresh_downloads();
        }

        // #9：自适应轮询——前台有活动任务 1s / 无活动任务退避 4s；
        // 托盘态（主窗关闭驻留托盘）且无活动任务且无自动关机倒计时 → 暂停定时轮询。
        // 判定基于最近一次回包快照：期间任何新任务回包（含操作触发路径）都会恢复轮询。
        // KPI 快照一次取用：轮询节流（#9）与托盘 Tooltip（#5）共用，均为纯内存读
        let (active_count, _, _, total_speed) = self.download_kpis();
        if self.core.is_some() {
            let tray_idle = (self.main_closed_to_tray || self.background_hold)
                && active_count == 0
                && self.shutdown_countdown.is_none();
            if let Some(interval) =
                download_poll_interval(tray_idle, active_count, self.web_server.is_some())
                && self.last_refresh.elapsed() >= interval
            {
                self.last_refresh = Instant::now();
                self.refresh_downloads();
            }
        }

        // Shutdown countdown tick
        if let Some(left) = self.shutdown_countdown
            && self.last_countdown_tick.elapsed() >= Duration::from_secs(1)
        {
            self.last_countdown_tick = Instant::now();
            if left <= 1 {
                self.shutdown_countdown = None;
                let _ = yunx_host::shutdown_system();
            } else {
                self.shutdown_countdown = Some(left - 1);
            }
        }

        // #5：托盘实时 Tooltip——按活动任务数/总速度/关机倒计时拼串（只读内存统计，
        // 放在倒计时 tick 之后以反映刚跳变的秒数）；仅当字符串真正变化才下发
        // set_tooltip，静止状态零系统调用、无多余唤醒
        if self.tray.is_some() {
            let tip = format_tray_tooltip(
                active_count,
                total_speed,
                self.shutdown_countdown.map(i64::from),
            );
            if tip != self.last_tray_tooltip {
                self.last_tray_tooltip.clone_from(&tip);
                if let Some(tray) = self.tray.as_ref() {
                    tray.set_tooltip(&tip);
                }
            }
        }

        // 注意：AppControl::open_window 入队延迟生效，同 tick 内 app.windows() 仍为空。
        let windows_empty = app.windows().is_empty() && !opened_this_tick;
        let quit_now = self.should_quit
            || (self.core.is_some()
                && windows_empty
                && ((!self.main_closed_to_tray && !self.background_hold) || self.tray.is_none()));
        self.sync_tray_residence(windows_empty, quit_now);
        if quit_now {
            if let Some(mut ws) = self.web_server.take() {
                ws.stop();
            }
            if let Some(nd) = self.normal_dl.as_ref() {
                nd.close();
            }
            app.quit();
        }
    }

    fn close_requested(&mut self, window: Window) -> bool {
        if window == Window::MAIN {
            self.clear_ui_caches();
            let hide_to_tray = self.tray.is_some()
                && (self.settings.close_behavior == "minimize" || self.esc_hide_pending);
            self.esc_hide_pending = false;
            if hide_to_tray {
                self.main_closed_to_tray = true;
                // 延迟到 Runner::remove 销毁 View/Renderer/FontSystem 后的 update() 回收
                self.trim_heap_pending = true;
                return true;
            }
            self.should_quit = true;
            self.trim_heap_pending = false;
            if let Some(mut ws) = self.web_server.take() {
                ws.stop();
            }
            if let Some(nd) = self.normal_dl.as_ref() {
                nd.close();
            }
        }
        true
    }
}

pub(crate) fn download_poll_interval(
    tray_idle: bool,
    active_count: usize,
    web_server_running: bool,
) -> Option<Duration> {
    if !tray_idle {
        Some(if active_count > 0 {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(4)
        })
    } else if web_server_running {
        Some(Duration::from_secs(30))
    } else {
        None
    }
}

/// 从勾选集合拆出可下载文件与跳过的文件夹数量（忽略越界下标，保持选择顺序无关性）
pub(crate) fn partition_downloadable_files(
    files: &[ShareFile],
    selected: &HashSet<usize>,
) -> (Vec<ShareFile>, usize) {
    let mut indices: Vec<usize> = selected.iter().copied().collect();
    indices.sort_unstable();
    let mut downloadable = Vec::new();
    let mut skipped_dirs = 0usize;
    for i in indices {
        if let Some(f) = files.get(i) {
            if f.isdir {
                skipped_dirs += 1;
            } else {
                downloadable.push(f.clone());
            }
        }
    }
    (downloadable, skipped_dirs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::{Context, Offscreen};

    fn make_demo_app(tab: Tab, dark: bool, show_login: bool) -> YunxApp {
        let mut app = YunxApp::base_empty();
        app.active_tab = tab;
        app.settings.dark_mode = if dark { 2 } else { 1 };
        app.settings.theme_seed_color = 0x3B63D6;
        app.version = "1.3.4".to_string();
        app.host_status = serde_json::json!({ "browserPath": "/usr/bin/chromium" });
        app.bridge_port = 37021;
        app.clipboard_suggestion = Some("https://pan.quark.cn/s/98a7b6c5d4e3".to_string());
        app.resolve_input = "https://pan.quark.cn/s/98a7b6c5d4e3".to_string();
        app.resolve_pwd = "x9k2".to_string();
        app.share_detail = Some(ShareDetail {
            ok: true,
            platform: "quark".to_string(),
            title: "4K 纪录片合集（中文字幕）".to_string(),
            share_id: "98a7b6c5d4e3".to_string(),
            guest: false,
            dir_fid: "0".to_string(),
            ..Default::default()
        });
        app.share_files = vec![
            ShareFile {
                fid: "1".into(),
                fname: "花絮与幕后访谈".into(),
                fsize: 0,
                isdir: true,
                modify_time: "2026-12-18 20:15".into(),
                ..Default::default()
            },
            ShareFile {
                fid: "2".into(),
                fname: "Episode.01.2160p.HEVC.mkv".into(),
                fsize: 4_821_340_120,
                isdir: false,
                modify_time: "2026-12-19 09:42".into(),
                ..Default::default()
            },
            ShareFile {
                fid: "3".into(),
                fname: "Episode.02.2160p.HEVC.mkv".into(),
                fsize: 5_104_992_001,
                isdir: false,
                modify_time: "2026-12-20 11:05".into(),
                ..Default::default()
            },
        ];
        app.share_selected.insert(1);

        app.accounts = vec![
            AccountEntry {
                platform: "quark".into(),
                id: "u1".into(),
                nickname: "山间清风".into(),
                is_primary: true,
                updated_at: 1_797_800_000,
                ..Default::default()
            },
            AccountEntry {
                platform: "baidu".into(),
                id: "u2".into(),
                nickname: "CloudUser".into(),
                is_primary: true,
                updated_at: 1_797_700_000,
                ..Default::default()
            },
            AccountEntry {
                platform: "xunlei".into(),
                id: "u3".into(),
                nickname: "雷友_2049".into(),
                is_primary: true,
                updated_at: 1_797_600_000,
                ..Default::default()
            },
        ];
        app.quotas.insert(
            "quark".into(),
            Some(CloudQuota {
                used: 1_840_000_000_000,
                total: 6_597_069_766_656,
            }),
        );
        app.drive_files = app.share_files.clone();
        app.drive_crumbs.push(("d1".into(), "影视收藏".into()));

        app.video_input = "https://www.bilibili.com/video/BV1xx411c7mD?p=2".into();
        app.video_quality = "80".into();
        app.video_result = Some(VideoParseResult {
            ok: true,
            platform: "BILIBILI".into(),
            title: "Rust 桌面原生开发实战：零 WebView 架构解析".into(),
            author: "极客工坊".into(),
            publish_time: "2026-12-20".into(),
            content: "本期详细讲解如何使用 CPUI 0.4.3 与系统 Chromium CDP 构建跨平台桌面工具。".into(),
            qualities: vec![
                yunx_core::VideoQuality {
                    id: "80".into(),
                    label: "1080P 高清".into(),
                },
                yunx_core::VideoQuality {
                    id: "64".into(),
                    label: "720P 清晰".into(),
                },
            ],
            medias: vec![
                yunx_core::VideoMedia {
                    media_type: "video".into(),
                    url: "https://example.com/v.mp4".into(),
                    label: "1080P H.264 + AAC 混流".into(),
                    size: 245_000_000,
                    ..Default::default()
                },
                yunx_core::VideoMedia {
                    media_type: "audio".into(),
                    url: "https://example.com/a.m4a".into(),
                    label: "Hi-Res 无损音轨".into(),
                    size: 32_500_000,
                    ..Default::default()
                },
            ],
            ..Default::default()
        });

        app.aria2_status = Aria2StatusInfo {
            running: true,
            version: "1.37.0".into(),
            port: 6800,
            bin_path: "/usr/bin/aria2c".into(),
            found: true,
        };
        app.cloud_tasks = vec![
            DownloadTask {
                task_id: 1,
                file_name: "Episode.01.2160p.HEVC.mkv".into(),
                status: 1,
                total: 4_821_340_120,
                downloaded: 3_012_450_000,
                speed: 42_500_000,
                remain_millis: 42_000,
                platform: "quark".into(),
                ..Default::default()
            },
            DownloadTask {
                task_id: 2,
                file_name: "Hanfire_Niyin_v1.0_Release.tar.gz".into(),
                status: 3,
                total: 812_000_000,
                downloaded: 812_000_000,
                platform: "github".into(),
                save_path: Some("/home/demo/Downloads/Hanfire_Niyin_v1.0_Release.tar.gz".into()),
                ..Default::default()
            },
        ];
        app.normal_tasks = vec![
            NormalTask {
                id: 101,
                engine: "aria2".into(),
                url: "magnet:?xt=urn:btih:0123456789abcdef".into(),
                name: "ArchLinux-2026.12.01-x86_64.iso".into(),
                status: "active".into(),
                size: 1_240_000_000,
                downloaded: 480_000_000,
                speed: 18_200_000,
                ..Default::default()
            },
            NormalTask {
                id: 102,
                engine: "aria2".into(),
                url: "https://mirror.example.org/big-dataset.tar.zst".into(),
                name: "big-dataset.tar.zst".into(),
                status: "error".into(),
                size: 3_600_000_000,
                downloaded: 1_180_000_000,
                err: "aria2 未找到可用下载器或连接被重置 (SSL 证书校验失败)".into(),
                save_path: "/home/demo/Downloads/big-dataset.tar.zst".into(),
                ..Default::default()
            },
        ];
        // 新版设置页草稿与下载页筛选态的演示数据
        app.download_dir_draft = "/home/demo/Downloads".into();
        app.download_dir_autofilled = true;
        app.proxy_port_draft = "7890".into();
        app.proxy_port_synced = true;
        app.speed_limit_draft = "10".into();
        app.speed_limit_synced = true;
        app.settings.download_speed_limit = 10 * 1_048_576;
        app.settings.multi_account_download = true;
        app.settings.multi_source_download = true;
        app.bookmarks = vec![
            BookmarkItem {
                id: 1,
                link: "https://pan.quark.cn/s/demo01".into(),
                title: "经典科幻电影修复版合集".into(),
                platform: "quark".into(),
                pwd: "abcd".into(),
                category: "影视".into(),
                create_time: 1_797_800_000,
            },
            BookmarkItem {
                id: 2,
                link: "https://pan.baidu.com/s/demo02".into(),
                title: "Rust 异步编程与底层架构资料".into(),
                platform: "baidu".into(),
                pwd: "8888".into(),
                category: "学习".into(),
                create_time: 1_797_500_000,
            },
        ];
        app.plugins_list = vec![Plugin {
            id: "dytt8899".into(),
            name: "电影天堂 dytt8899".into(),
            namespace: "yunx".into(),
            version: "1.0.0".into(),
            matches: vec!["*://*.dytt8899.com/*".into()],
            enabled: true,
            file: "dytt8899.user.js".into(),
            source: String::new(),
        }];
        if show_login {
            app.login_platform = "quark".into();
            app.login_is_video = false;
            app.login_tab = LoginTab::BrowserCdp;
            app.login_in_progress = true;
            app.login_status = "正在等待系统浏览器完成夸克网盘登录并回传凭证…".into();
            app.show_login_modal = true;
        }
        app
    }

    fn save_snapshot_png(snapshot: &cpui::Snapshot, path: &std::path::Path) {
        let file = std::fs::File::create(path).expect("create png");
        let mut encoder = png::Encoder::new(file, snapshot.width, snapshot.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        let mut rgba = Vec::with_capacity(snapshot.pixels.len() * 4);
        for &px in &snapshot.pixels {
            rgba.push(((px >> 16) & 0xff) as u8);
            rgba.push(((px >> 8) & 0xff) as u8);
            rgba.push((px & 0xff) as u8);
            rgba.push(255);
        }
        writer.write_image_data(&rgba).expect("write png");
    }

    #[test]
    fn export_offscreen_screenshots() {
        let mut _tmp_guard = None;
        let out_dir = match std::env::var_os("YUNX_SCREENSHOT_DIR") {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir),
            _ => {
                let tmp = tempfile::tempdir().expect("tempdir");
                let path = tmp.path().to_path_buf();
                _tmp_guard = Some(tmp);
                path
            }
        };
        std::fs::create_dir_all(&out_dir).expect("create screenshot output dir");

        let tabs = [
            (Tab::Resolve, "resolve"),
            (Tab::Drive, "drive"),
            (Tab::Video, "video"),
            (Tab::Download, "download"),
            (Tab::Bookmarks, "bookmarks"),
            (Tab::Settings, "settings"),
        ];

        for (tab, name) in tabs {
            for (dark, mode_name) in [(false, "light"), (true, "dark")] {
                let mut app = make_demo_app(tab, dark, false);
                let mut target = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
                let mut ctx = Context::new(build_theme(dark, 0x3B63D6, false));
                ctx.frame(&mut target, &mut app);
                ctx.frame(&mut target, &mut app);
                let snap = target.snapshot();
                let path = out_dir.join(format!("{name}_{mode_name}.png"));
                save_snapshot_png(snap, &path);
                assert!(path.is_file());
            }
        }

        // Also render LoginModal over Drive view (wait for open fade animation to settle)
        let mut app = make_demo_app(Tab::Drive, false, true);
        let mut target = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(build_theme(false, 0x3B63D6, false));
        ctx.frame(&mut target, &mut app);
        std::thread::sleep(Duration::from_millis(350));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);
        let snap = target.snapshot();
        save_snapshot_png(snap, &out_dir.join("login_modal_light.png"));
    }

    /// #9：DownloadsLoaded 摘要去抖——数据未变不递增缓存版本，变化才递增
    #[test]
    fn downloads_loaded_bumps_version_only_on_change() {
        let mk_msg = |cloud: Vec<DownloadTask>, normal: Vec<NormalTask>| AppMsg::DownloadsLoaded {
            cloud,
            normal,
            merge_percent: 0,
            aria2: Aria2StatusInfo::default(),
            batches: Vec::new(),
        };
        let cloud = vec![DownloadTask {
            task_id: 1,
            file_name: "a".into(),
            status: 1,
            total: 100,
            downloaded: 10,
            speed: 5,
            ..Default::default()
        }];
        let normal = vec![NormalTask {
            id: 7,
            engine: "aria2".into(),
            url: "ftp://x".into(),
            name: "n".into(),
            status: "active".into(),
            size: 50,
            downloaded: 5,
            speed: 2,
            ..Default::default()
        }];
        let mut app = YunxApp::base_empty();
        app.handle_msg(mk_msg(cloud.clone(), normal.clone()));
        assert_eq!(app.downloads_cache_version, 1, "首次回包必递增（摘要初值为 MAX）");
        // 相同数据再次回包：版本不变（避免静止轮询引起视图缓存重建/UI 抖动）
        app.handle_msg(mk_msg(cloud.clone(), normal.clone()));
        assert_eq!(app.downloads_cache_version, 1, "数据未变化不应递增缓存版本");
        // 进度变化：递增
        let mut cloud2 = cloud.clone();
        cloud2[0].downloaded = 20;
        app.handle_msg(mk_msg(cloud2, normal.clone()));
        assert_eq!(app.downloads_cache_version, 2, "进度变化应递增缓存版本");
        // 速度变化（UI 可见字段）：递增
        let mut cloud3 = cloud;
        cloud3[0].speed = 0;
        app.handle_msg(mk_msg(cloud3, normal));
        assert_eq!(app.downloads_cache_version, 3, "速度变化应递增缓存版本");
    }

    /// #5：托盘 Tooltip 纯函数——空闲 / 单任务 / 多任务 / 速度格式 / 关机倒计时
    #[test]
    fn tray_tooltip_formats() {
        // 空闲：无视传入速度（无任务时总速度无意义）
        assert_eq!(format_tray_tooltip(0, 0, None), "云析 · 空闲");
        assert_eq!(format_tray_tooltip(0, 9_000_000, None), "云析 · 空闲");
        // 单任务但暂无速度（等待/排队）：省略速度段，不出「· —」噪音
        assert_eq!(format_tray_tooltip(1, 0, None), "云析 · 1 个进行中");
        // 多任务 + 速度：复用 fmt_speed 的 1024 进制格式
        assert_eq!(
            format_tray_tooltip(3, 19_335_000, None),
            "云析 · 3 个进行中 · 18.4 MB/s"
        );
        assert_eq!(
            format_tray_tooltip(1, 5_242_880, None),
            "云析 · 1 个进行中 · 5.0 MB/s"
        );
        // 关机倒计时：秒级（<60s）逐秒诚实展示
        assert_eq!(
            format_tray_tooltip(1, 1_000, Some(45)),
            "云析 · 1 个进行中 · 1000 B/s · 将在 45 秒后关机"
        );
        // 分钟级向上取整（60s→1 分、61s/90s→2 分）；空闲态也可叠加倒计时
        assert_eq!(
            format_tray_tooltip(0, 0, Some(60)),
            "云析 · 空闲 · 将在 1 分后关机"
        );
        assert_eq!(
            format_tray_tooltip(0, 0, Some(61)),
            "云析 · 空闲 · 将在 2 分后关机"
        );
        assert_eq!(
            format_tray_tooltip(0, 0, Some(90)),
            "云析 · 空闲 · 将在 2 分后关机"
        );
        // 更长倒计时升为「H 时 M 分」
        assert_eq!(
            format_tray_tooltip(0, 0, Some(7_200)),
            "云析 · 空闲 · 将在 2 时 0 分后关机"
        );
        // 无倒计时 / 已到期（0 或负）不拼尾缀
        assert_eq!(format_tray_tooltip(0, 0, Some(0)), "云析 · 空闲");
        assert_eq!(format_tray_tooltip(2, 512, None), "云析 · 2 个进行中 · 512 B/s");
    }

    /// #5：Tooltip 仅在内容变化时更新——同输入重复计算结果稳定（update() 的
    /// `tip != last_tray_tooltip` 守卫依赖此性质实现零多余 set_tooltip 调用）
    #[test]
    fn tray_tooltip_stable_for_same_input() {
        for _ in 0..3 {
            assert_eq!(
                format_tray_tooltip(2, 19_335_000, Some(45)),
                format_tray_tooltip(2, 19_335_000, Some(45))
            );
        }
    }

    #[test]
    fn browser_login_done_auto_closes_on_ok_and_marks_failed_on_err() {
        let mut app = YunxApp::base_empty();
        app.open_login_modal("quark", false, false);
        assert!(app.show_login_modal);
        assert!(!app.close_login_modal);
        assert!(!app.login_failed);

        // 登录失败：不自动关闭，标红态
        app.handle_msg(AppMsg::BrowserLoginDone {
            platform: "quark".into(),
            is_video: false,
            result: Err("超时未登录".into()),
        });
        assert!(!app.close_login_modal, "登录失败不应自动关闭弹窗");
        assert!(app.login_failed, "登录失败应置 login_failed 走红色提示");

        // 登录成功：自动置 close_login_modal = true，清错误态
        app.handle_msg(AppMsg::BrowserLoginDone {
            platform: "quark".into(),
            is_video: false,
            result: Ok("登录成功并已保存凭证".into()),
        });
        assert!(app.close_login_modal, "登录成功必须触发自动关闭弹窗");
        assert!(!app.login_failed, "登录成功应清除错误态");

        // 再次打开登录弹窗时重置 close_login_modal
        app.open_login_modal("baidu", false, false);
        assert!(!app.close_login_modal, "重新打开登录弹窗时必须重置关闭标记");
    }

    #[test]
    fn ffplay_host_status_autofills_without_clobbering_manual_input() {
        let mut app = YunxApp::base_empty();
        app.handle_msg(AppMsg::HostStatusLoaded(serde_json::json!({
            "ffmpegDetected": "/opt/homebrew/bin/ffmpeg",
            "ffplayDetected": "/opt/homebrew/bin/ffplay",
            "ffplayFound": true,
        })));
        assert_eq!(app.detected_ffplay_path(), "/opt/homebrew/bin/ffplay");
        assert_eq!(app.ffplay_path_draft, "/opt/homebrew/bin/ffplay");
        assert!(app.ffplay_path_autofilled);

        // 用户手动改路径后，后续 HostStatusLoaded 不得覆盖草稿
        app.ffplay_path_draft = "/custom/ffplay".into();
        app.handle_msg(AppMsg::HostStatusLoaded(serde_json::json!({
            "ffplayDetected": "/opt/homebrew/bin/ffplay",
        })));
        assert_eq!(app.ffplay_path_draft, "/custom/ffplay");
    }

    #[test]
    fn clear_ui_caches_releases_view_caches_and_transients() {
        let mut app = make_demo_app(Tab::Drive, false, false);
        let rows = views::drive::take_rows(&mut app);
        views::drive::return_rows(&mut app, rows);
        let srows = views::resolve::take_share_rows(&mut app);
        views::resolve::return_share_rows(&mut app, srows);
        app.drive_table_selected = Some(0);
        app.share_table_selected = Some(1);
        app.announcements.push(AnnouncementItem {
            id: "1".into(),
            title: "t".into(),
            summary: "s".into(),
            publish_at: None,
            is_pinned: false,
            read: false,
        });
        app.direct_link_result = Some(DirectLinkResult {
            ok: true,
            error: None,
            url: "https://example.com".into(),
            filename: "f".into(),
            size: 1,
            is_hls: false,
            headers: HashMap::new(),
        });
        app.github_result = Some(GithubResolveResult {
            ok: true,
            repo: "a/b".into(),
            ..Default::default()
        });
        app.plugin_result = Some((
            "demo".into(),
            PluginParseResult {
                ok: true,
                title: "t".into(),
                links: Vec::new(),
                error: String::new(),
            },
        ));
        app.magnet_info = Some(MagnetInfo {
            resolve_id: "r1".into(),
            name: "m".into(),
            files: Vec::new(),
            total_length: 0,
            single_file: true,
        });
        app.magnet_selected.insert(0);
        app.show_magnet_modal = true;
        app.video_result = Some(VideoParseResult {
            ok: true,
            title: "v".into(),
            ..Default::default()
        });
        app.clipboard_suggestion = Some("https://pan.quark.cn/s/abc".into());

        app.clear_ui_caches();
        assert!(app.drive_view_cache.rows.is_empty());
        assert!(app.share_view_cache.rows.is_empty());
        assert!(app.announcements.is_empty());
        assert!(app.direct_link_result.is_none());
        assert!(app.github_result.is_none());
        assert!(app.plugin_result.is_none());
        assert!(app.magnet_info.is_none());
        assert!(app.magnet_selected.is_empty());
        assert!(!app.show_magnet_modal);
        assert!(app.video_result.is_none());
        assert!(app.clipboard_suggestion.is_none());
        assert_eq!(app.drive_table_selected, None);
        assert_eq!(app.share_table_selected, None);
    }

    #[test]
    fn autostart_stale_completion_is_ignored_and_error_rolls_back_to_committed() {
        let mut app = YunxApp::base_empty();
        app.autostart_seq = 2;
        app.launch_at_login = false;
        app.autostart_committed = false;
        app.autostart_pending_toggle = true;

        app.handle_msg(AppMsg::AutostartSetDone {
            seq: 1,
            enabled: true,
            result: Ok(()),
        });
        assert!(!app.launch_at_login);
        assert!(app.pending_toasts.is_empty());
        assert!(app.autostart_pending_toggle);

        app.handle_msg(AppMsg::AutostartSetDone {
            seq: 2,
            enabled: false,
            result: Ok(()),
        });
        assert!(!app.launch_at_login);
        assert!(!app.autostart_committed);
        assert!(!app.autostart_pending_toggle);
        assert_eq!(app.pending_toasts.len(), 1);

        app.autostart_seq = 3;
        app.launch_at_login = true;
        app.autostart_pending_toggle = true;
        app.handle_msg(AppMsg::AutostartSetDone {
            seq: 3,
            enabled: true,
            result: Err("denied".into()),
        });
        assert!(!app.launch_at_login);
        assert!(!app.autostart_committed);
        assert!(!app.autostart_pending_toggle);
    }

    #[test]
    fn sync_tray_residence_drains_pending_toasts_when_windowless() {
        let mut app = YunxApp::base_empty();
        app.push_toast("t1", ToastKind::Info);
        app.push_toast("t2", ToastKind::Success);
        app.sync_tray_residence(false, false);
        assert_eq!(app.pending_toasts.len(), 2);
        app.sync_tray_residence(true, false);
        assert!(app.pending_toasts.is_empty());
    }

    #[test]
    fn download_poll_interval_covers_active_fg_and_tray_webui_heartbeat() {
        assert_eq!(
            download_poll_interval(false, 2, false),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            download_poll_interval(false, 0, false),
            Some(Duration::from_secs(4))
        );
        assert_eq!(
            download_poll_interval(true, 0, true),
            Some(Duration::from_secs(30))
        );
        assert_eq!(download_poll_interval(true, 0, false), None);
    }

    #[test]
    fn list_reload_messages_clear_table_selection() {
        let mut app = YunxApp::base_empty();
        app.drive_platform = "quark".into();
        app.drive_table_selected = Some(0);
        app.share_table_selected = Some(1);

        app.handle_msg(AppMsg::CloudListLoaded {
            platform: "quark".into(),
            push_crumb: None,
            result: Ok(yunx_core::CloudListResult {
                ok: true,
                ..Default::default()
            }),
        });
        assert_eq!(app.drive_table_selected, None);

        app.handle_msg(AppMsg::ShareResolved(Ok(ShareDetail {
            ok: true,
            ..Default::default()
        })));
        assert_eq!(app.share_table_selected, None);

        app.share_table_selected = Some(2);
        app.handle_msg(AppMsg::ShareSubdirLoaded {
            dir_fid: "d1".into(),
            name: "sub".into(),
            files: Ok(Vec::new()),
        });
        assert_eq!(app.share_table_selected, None);
    }

    #[test]
    fn partition_downloadable_files_splits_dirs_and_ignores_oob() {
        let files = vec![
            ShareFile { fid: "d1".into(), fname: "folder".into(), isdir: true, ..Default::default() },
            ShareFile { fid: "f1".into(), fname: "a.mkv".into(), isdir: false, ..Default::default() },
            ShareFile { fid: "f2".into(), fname: "b.mkv".into(), isdir: false, ..Default::default() },
        ];
        let mut selected = HashSet::new();
        selected.insert(0);
        selected.insert(2);
        selected.insert(1);
        selected.insert(99);
        let (dl, skipped) = partition_downloadable_files(&files, &selected);
        assert_eq!(skipped, 1);
        assert_eq!(
            dl.iter().map(|f| f.fid.as_str()).collect::<Vec<_>>(),
            vec!["f1", "f2"]
        );
    }
}
