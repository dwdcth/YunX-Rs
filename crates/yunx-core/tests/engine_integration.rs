//! CoreClient + engine 全命令集成测试（终审测试矩阵第 2 组）。
//!
//! 覆盖：Tokio 嵌套安全回归（yunx-web 真实调用方式）、基础命令串联、设置联动、
//! 储存目录/加密、账号目录、认证备份导出导入闭环、历史/收藏/公告/下载命令组。
//!
//! 隔离：进程内 OnceLock 首次进入时把 `YUNX_DESKTOP_DATA_DIR` / `YUNX_PREFS_USER_ROOT`
//! 指到 `/tmp/yunx-engine-it-<pid>`（所有测试先调 [`init_env`]，之后的 CoreClient 调用
//! 才会触发惰性全局初始化），绝不触碰 `~/.yunx-desktop` / `~/.yunx-wails`。

use std::sync::{Arc, OnceLock};

use serde_json::{Value, json};
use yunx_core::{CoreClient, ImportGate, register_headless_web_handler};

static ENV: OnceLock<()> = OnceLock::new();

/// 全局状态串行锁：machine_id 注入 / 加密档位切换 / storageDbDir 搬迁 / 账号与历史
/// 全都作用于同一进程级单例——并行测试会随机竞态。所有用例先持锁；
/// 「并发」语义由各用例内部自己制造（如嵌套安全用例的 8 路 spawn_blocking）。
static IT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn init_env() {
    ENV.get_or_init(|| {
        let root = std::env::temp_dir().join(format!("yunx-engine-it-{}", std::process::id()));
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::create_dir_all(root.join("prefs")).unwrap();
        // 集成测试进程专用隔离根（先于任何 CoreClient 调用执行；edition 2024 的 set_var 是 unsafe，
        // OnceLock 保证只发生一次且无并发读写窗口）
        unsafe {
            std::env::set_var("YUNX_DESKTOP_DATA_DIR", root.join("data"));
            std::env::set_var("YUNX_PREFS_USER_ROOT", root.join("prefs"));
            std::env::set_var("YUNX_PREFS_NODE", "engine-it");
        }
        // 模拟宿主真实时序：machine_id 在首次 boot **之前**注入（晚注入会让已按
        // 本机 machine-id 包裹的密钥文件解不开——那是产品流程之外的顺序）
        yunx_core::security::set_host_machine_id("it-machine-guid-42");
    });
}

fn client() -> CoreClient {
    CoreClient::new(ImportGate::new())
}

fn ok(resp: Value) -> Value {
    assert!(resp.get("ok").and_then(Value::as_bool).unwrap_or(false), "命令应成功：{resp}");
    resp
}

// ---------------------------------------------------------------------------
// 1) Tokio 嵌套安全回归（复现 yunx-web：spawn_blocking 里并发调 CoreClient）
// ---------------------------------------------------------------------------

#[test]
fn tokio_nested_spawn_blocking_never_deadlocks() {
    init_env();
    let _it = IT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let handles: Vec<_> = (0..8)
        .map(|i| {
            rt.spawn_blocking(move || {
                let core = client();
                let ver = core.version().unwrap_or_else(|e| panic!("#{i}: {e}"));
                let ping = core.ping().unwrap_or_else(|e| panic!("#{i}: {e}"));
                (ver.version, ping)
            })
        })
        .collect();
    for h in handles {
        let (version, ping) = rt.block_on(h).expect("join");
        assert_eq!(version, yunx_core::APP_VERSION);
        assert_eq!(ping, 42);
    }
}

// ---------------------------------------------------------------------------
// 2) 基础命令串联
// ---------------------------------------------------------------------------

#[test]
fn basics_version_kv_keyroundtrip_and_host_injection() {
    init_env();
    let _it = IT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let core = client();
    assert_eq!(core.ping().unwrap(), 42);
    let ver = core.version().unwrap();
    assert_eq!(ver.version, yunx_core::APP_VERSION);

    // kv 往返（dll 命名存储）
    core.kv_put("it.key", "value-1").unwrap();
    assert_eq!(core.kv_get("it.key").as_deref(), Some("value-1"));
    assert_eq!(core.kv_get("it.missing"), None);

    // key_roundtrip（宽松档建钥/重读一致）
    let dir = std::env::temp_dir().join(format!("yunx-it-keys-{}", std::process::id()));
    let kr = core.key_roundtrip(Some(&dir.to_string_lossy())).unwrap();
    assert_eq!(kr["consistent"], json!(true));
    assert_eq!(kr["keyBytes"], json!(32));

    // host 注入：machine id / proxy
    let r = ok(core.host_set_machine_id_direct("it-machine-guid-42").unwrap());
    assert_eq!(r["applied"], json!(true));
    let r = ok(core.host_set_proxy_direct(None, 0).unwrap());
    assert_eq!(r["applied"], json!(true));

    // parse_share
    let share = core.parse_share("https://pan.quark.cn/s/it123 提取码：ab12").unwrap();
    assert!(share.found);
    assert_eq!(share.platform.as_deref(), Some("QUARK"));

    // 无头回调注册位
    register_headless_web_handler(Arc::new(|_payload| None));
    assert!(core.has_headless_web_cb());
}

// ---------------------------------------------------------------------------
// 3) 设置：list/set + 三项运行时联动
// ---------------------------------------------------------------------------

#[test]
fn settings_set_runtime_linkages() {
    init_env();
    let _it = IT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let core = client();

    // ① ignoreSslCert 立即反映到 http 配置快照
    core.settings_set("ignoreSslCert", "true").unwrap();
    let snap = yunx_core::http::config_snapshot_json();
    assert_eq!(snap["ignoreSsl"], json!(true), "ignoreSslCert 应即时生效");
    core.settings_set("ignoreSslCert", "false").unwrap();
    let snap = yunx_core::http::config_snapshot_json();
    assert_eq!(snap["ignoreSsl"], json!(false));

    // ② multiAccountDownload=false 联动关闭 C2（multiSource 依赖 C1）
    core.settings_set("multiSourceDownload", "true").unwrap();
    core.settings_set("multiAccountDownload", "false").unwrap();
    let raw = core.settings_list_raw().unwrap();
    assert_eq!(
        raw["settings"]["multiSourceDownload"], json!(false),
        "关闭 C1 必须联动关闭 C2"
    );
    // 恢复
    core.settings_set("multiAccountDownload", "false").unwrap();
    core.settings_set("multiSourceDownload", "false").unwrap();

    // ③ downloadThreadsFor：迅雷固定 8、其它平台可设
    core.settings_set_platform("downloadThreadsFor", "xunlei", "64").unwrap();
    core.settings_set_platform("downloadThreadsFor", "quark", "16").unwrap();
    let repo = yunx_core::settings::SettingsRepository::new();
    assert_eq!(repo.download_threads_for("xunlei"), 8, "迅雷线程数固定 8 不可改");
    assert_eq!(repo.download_threads_for("quark"), 16);

    // settings_list 全量形态
    let raw = core.settings_list_raw().unwrap();
    for key in ["darkMode", "downloadThreads", "proxyMode", "storageDataDir", "dbEncryptionEffectiveLevel"] {
        assert!(raw["settings"].get(key).is_some(), "settings_list 应含 {key}");
    }

    // 未知设置键报错
    let bad = core.settings_set("no_such_key", "1").unwrap_err();
    assert!(bad.to_string().contains("unknown settings key"));
}

// ---------------------------------------------------------------------------
// 4) 储存目录与加密
// ---------------------------------------------------------------------------

#[test]
fn storage_apply_encryption_loose_normal_roundtrip() {
    init_env();
    let _it = IT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let core = client();
    // normal → loose → normal 往返（成功响应带 applied/effectiveLevel）
    let r = ok(core.storage_apply_encryption("normal").unwrap());
    assert_eq!(r["applied"], json!("normal"));
    let r = ok(core.storage_apply_encryption("loose").unwrap());
    assert_eq!(r["applied"], json!("loose"));
    let r = ok(core.storage_apply_encryption("normal").unwrap());
    assert_eq!(r["applied"], json!("normal"));
    // 回到 loose 收尾，减少对后续测试的密钥包裹影响
    let _ = core.storage_apply_encryption("loose");
    // 未知等级报错
    let bad = core.call_json(json!({"cmd": "storage_apply_encryption", "level": "nope"})).unwrap();
    assert_eq!(bad["ok"], json!(false));
}

#[test]
fn storage_migrate_db_accepts_empty_and_rejects_existing() {
    init_env();
    let _it = IT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let core = client();
    // 空目录：搬迁成功并要求重启
    let empty = tempfile::tempdir().unwrap();
    let r = ok(core.call_json(json!({"cmd": "storage_migrate_db", "targetDir": empty.path().to_string_lossy()})).unwrap());
    assert_eq!(r["migrated"], json!(true));
    assert_eq!(r["restartRequired"], json!(true));
    assert!(empty.path().join("yunx.db").is_file(), "目标应出现 yunx.db");
    // 再迁移到「已有 yunx.db」的目录：拒绝（防止两套数据混在一起）
    let occupied = tempfile::tempdir().unwrap();
    std::fs::write(occupied.path().join("yunx.db"), b"existing db").unwrap();
    let bad = core.call_json(json!({"cmd": "storage_migrate_db", "targetDir": occupied.path().to_string_lossy()})).unwrap();
    assert_eq!(bad["ok"], json!(false), "应拒绝覆盖另一套数据：{bad}");
    assert!(bad["error"].as_str().unwrap().contains("已存在数据库文件"));
    // 收尾：把库搬回默认位置（清 storage_db_dir 配置，避免影响其它测试）
    let cur = core.settings_list_raw().unwrap();
    let _ = cur;
    core.settings_set("storageDbDir", "").unwrap();
}

// ---------------------------------------------------------------------------
// 5) 账号目录 + 视频账号 + 认证备份导出导入闭环
// ---------------------------------------------------------------------------

#[test]
fn accounts_directory_and_video_accounts_and_auth_backup_roundtrip() {
    init_env();
    let _it = IT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let core = client();

    // 账号目录：直接落库一条夸克账号（绕开网络登录校验）后 accounts_list 可见
    yunx_core::db::global()
        .quark_upsert(&yunx_core::db::QuarkAccount::new("it-quark", "cookie-a", "集成测试用户"))
        .unwrap();
    let accounts = core.accounts_list().unwrap();
    assert!(
        accounts.iter().any(|a| a.platform == "quark" && a.id == "it-quark"),
        "accounts_list 应包含直插的夸克账号"
    );
    // 设主账号 / 备注 / 删除
    let r = ok(core.account_set_primary("quark", "it-quark").unwrap());
    assert_eq!(r["ok"], json!(true));
    let r = ok(core.account_set_remark("quark", "it-quark", "IT备注").unwrap());
    assert_eq!(r["ok"], json!(true));
    let accounts = core.accounts_list().unwrap();
    let entry = accounts.iter().find(|a| a.id == "it-quark").unwrap();
    assert_eq!(entry.remark, "IT备注");
    let r = ok(core.account_remove("quark", "it-quark").unwrap());
    assert_eq!(r["ok"], json!(true));
    assert!(!core.accounts_list().unwrap().iter().any(|a| a.id == "it-quark"));

    // 视频账号：登录 Cookie 落库 + 列表
    let r = ok(core.video_login_cookie("BILIBILI", "sess=it-cookie").unwrap());
    assert_eq!(r["loggedIn"], json!(true));
    let video_accounts = core.video_accounts_list().unwrap();
    assert!(video_accounts.iter().any(|a| a.platform == "BILIBILI"));

    // 认证备份：加密导出 → 清库 → 导入恢复
    let backup_dir = tempfile::tempdir().unwrap();
    let enc_path = backup_dir.path().join("auth.yunx");
    let r = ok(core.auth_export(&enc_path.to_string_lossy(), "password-123").unwrap());
    assert_eq!(r["encrypted"], json!(true));
    assert!(enc_path.is_file());
    // 明文导出
    let plain_path = backup_dir.path().join("auth.json");
    let r = ok(core.auth_export(&plain_path.to_string_lossy(), "").unwrap());
    assert_eq!(r["encrypted"], json!(false));
    // 清视频账号 → 加密导入恢复（视频账号走 video 表，不走网盘账号目录）
    yunx_core::db::global().video_delete("BILIBILI").unwrap();
    assert!(
        !core.video_accounts_list().unwrap().iter().any(|a| a.platform == "BILIBILI"),
        "删除后视频账号应清空"
    );
    let r = ok(core.auth_import(&enc_path.to_string_lossy(), "password-123").unwrap());
    assert!(r["imported"].as_i64().unwrap_or(0) >= 1, "至少恢复 1 个平台");
    let video_accounts = core.video_accounts_list().unwrap();
    assert!(
        video_accounts.iter().any(|a| a.platform == "BILIBILI"),
        "导入后视频账号应恢复"
    );
    // 错误口令导入失败（业务错误按协议返回 ok:false 响应）
    let bad = core.auth_import(&enc_path.to_string_lossy(), "wrong-pass").unwrap();
    assert_eq!(bad["ok"], json!(false), "错误口令必须失败：{bad}");
}

// ---------------------------------------------------------------------------
// 6) 历史 / 收藏 / 公告 / 下载命令组
// ---------------------------------------------------------------------------

#[test]
fn history_bookmark_announcements_and_download_commands() {
    init_env();
    let _it = IT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let core = client();

    // link_history：同 URL 1 小时内去重
    core.link_history_add("https://pan.quark.cn/s/hist1", "标题一", "QUARK", "ab12").unwrap();
    core.link_history_add("https://pan.quark.cn/s/hist1", "标题一b", "QUARK", "ab12").unwrap();
    core.link_history_add("https://pan.quark.cn/s/hist2", "标题二", "UC", "").unwrap();
    let history = core.link_history_list().unwrap();
    let hist1 = history.iter().filter(|h| h.url.contains("hist1")).count();
    assert_eq!(hist1, 1, "同 URL 一小时内不重复记录");
    assert!(history.iter().any(|h| h.url.contains("hist2")));
    let id2 = history.iter().find(|h| h.url.contains("hist2")).unwrap().id;
    ok(core.link_history_delete(id2).unwrap());
    ok(core.link_history_clear().unwrap());
    assert!(core.link_history_list().unwrap().is_empty());

    // bookmark CRUD
    let r = ok(core.bookmark_add("https://pan.quark.cn/s/bm1", "书签一", "QUARK", "", "工具").unwrap());
    let bm_id = r["id"].as_i64().unwrap();
    let bookmarks = core.bookmark_list().unwrap();
    assert!(bookmarks.iter().any(|b| b.id == bm_id && b.category == "工具"));
    ok(core.bookmark_delete(bm_id).unwrap());
    assert!(!core.bookmark_list().unwrap().iter().any(|b| b.id == bm_id));

    // announcements_list：瞬回不阻塞（首跑空列表 fromCache=false，绝不同步走网络）
    let started = std::time::Instant::now();
    let r = core.call_json(json!({"cmd": "announcements_list", "page": 1})).unwrap();
    assert!(started.elapsed().as_secs() < 5, "公告命令必须立即返回（缓存策略）");
    assert_eq!(r["ok"], json!(true));
    assert!(r.get("announcements").is_some());

    // download 命令组（不依赖网络的任务级操作）
    let list = core.download_list().unwrap();
    assert!(list.tasks.is_empty() || list.tasks.iter().all(|t| t.task_id > 0));
    let r = ok(core.download_pause_all().unwrap());
    assert!(r["paused"].is_i64());
    let r = ok(core.download_resume_all().unwrap());
    assert!(r["resumed"].is_i64());
    let r = ok(core.download_remove_all(false).unwrap());
    assert!(r["removed"].is_i64());
    let r = ok(core.download_remove_completed(false).unwrap());
    assert!(r["removed"].is_i64());
    // 不存在的任务：get_link / debug_info / pause 返回 ok:false + 明确错误文案
    let r = core.call_json(json!({"cmd": "download_get_link", "taskId": 987654321})).unwrap();
    assert_eq!(r["ok"], json!(false), "{r}");
    let r = core.call_json(json!({"cmd": "download_debug_info", "taskId": 987654321, "limit": 10})).unwrap();
    assert_eq!(r["ok"], json!(false), "{r}");
    let r = core.call_json(json!({"cmd": "download_pause", "taskId": 987654321})).unwrap();
    assert_eq!(r["ok"], json!(false));
    // update_check 命令形态（网络可达性不保证：ok 或带错误文案均接受，但必须不 panic）
    let _ = core.call_json(json!({"cmd": "update_check"}));
}

// ---------------------------------------------------------------------------
// 7) 未知命令与畸形请求
// ---------------------------------------------------------------------------

#[test]
fn unknown_command_and_malformed_json() {
    init_env();
    let _it = IT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let core = client();
    let r = core.call_json(json!({"cmd": "definitely_not_a_cmd"})).unwrap();
    assert_eq!(r["ok"], json!(false));
    assert!(r["error"].as_str().unwrap().contains("unknown cmd"));
    // 畸形 JSON：engine 捕获解析错误并按协议返回 ok:false（含 JsonSyntaxException 文案）
    let raw = core.call_raw("{not json").unwrap();
    assert!(raw.contains("\"ok\":false"), "畸形请求应返回错误响应：{raw}");
    assert!(raw.contains("JsonSyntaxException"));
}
