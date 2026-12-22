use std::sync::mpsc;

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

impl UiBus {
    pub fn new(tx: mpsc::Sender<AppMsg>, waker: Waker) -> Self {
        Self { tx, waker }
    }

    pub fn send(&self, msg: AppMsg) {
        if self.tx.send(msg).is_ok() {
            self.waker.wake();
        }
    }

    pub fn spawn<F>(&self, f: F)
    where
        F: FnOnce(UiBus) + Send + 'static,
    {
        let bus = self.clone();
        std::thread::spawn(move || f(bus));
    }
}

pub enum AppMsg {
    Toast { text: String, kind: ToastKind },
    LegacyStatus(ImportStatus),
    LegacyDecided(ImportResult),
    VersionLoaded(String),
    SettingsLoaded(AppSettings),
    /// KV 持久化的 UI 偏好（紧凑密度 / Esc 隐藏到托盘），随 load_settings 一并读回
    UiPrefsLoaded { compact: bool, esc_hide: bool },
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
