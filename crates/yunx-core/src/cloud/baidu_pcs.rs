//! 百度网盘 `BaiduPCS-Rust` 防风控引擎适配器。
//!
//! 基于 `crates/yunx-baidupcs`（裁剪自 `vendor/BaiduPCS-Rust` git submodule）：
//! - 使用 `LocateSign`（`SHA1(SHA1(BDUSS) + uid + magic + time + devuid)`）+ `devuid`/`cuid` + 匹配移动端 UA；
//! - 自动执行 Web 会话预热与 Cookie Jar 管理，并支持 `errno=8002/9019` 指数抖动重试、自动跳过 `nb.cache` 坏节点；
//! - 删除默认走 `delete_files_chunked` 分块防风控（命中 `errno=132` 自动拆分+退避）；
//! - 同时支持个人版 (`/s/...`, `/share/init`) 与企业版 (`/apaas/share`) 百度分享链接。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use yunx_baidupcs::{
    CookieLoginAuth, FileOperationItem, FileOperationOutcome, NetdiskClient, OnDup, ProxyConfig,
    ProxyType, RenameItem, ShareKind, SharePageInfo, SharedFileInfo,
};

use crate::share_link::{CloudFile, DownloadLink, QuotaInfo, ShareSession};

use super::baidu::{TEMP_DIR_NAME, map_dir, require_cred};

type ClientCacheKey = (String, Option<(String, u16)>, bool);

#[derive(Clone)]
struct PcsShareCtx {
    info: SharePageInfo,
    token: Option<String>,
}

fn client_cache() -> &'static Mutex<HashMap<ClientCacheKey, Arc<NetdiskClient>>> {
    static CACHE: OnceLock<Mutex<HashMap<ClientCacheKey, Arc<NetdiskClient>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn share_ctx_cache() -> &'static Mutex<HashMap<String, PcsShareCtx>> {
    static CACHE: OnceLock<Mutex<HashMap<String, PcsShareCtx>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn fs_id_path_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// per-key 冷启动单飞锁：同一 (cookie, 代理, SSL) 的登录+预热只执行一次，
/// 并发批量下载的其余协程在锁上等待并直接复用结果（防登录惊群）。
fn init_locks() -> &'static Mutex<std::collections::HashMap<ClientCacheKey, Arc<tokio::sync::Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<std::collections::HashMap<ClientCacheKey, Arc<tokio::sync::Mutex<()>>>>> =
        OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// 取（或建）某 key 的初始化单飞锁。
fn init_lock_for(key: &ClientCacheKey) -> Arc<tokio::sync::Mutex<()>> {
    let mut guard = init_locks().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(key.clone())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// 清空 BaiduPCS-Rust 客户端、分享会话与路径缓存（切换账号或引擎时调用）。
/// 初始化锁一并清空（旧 key 的等待者已持有旧锁实例，不受影响）。
pub(crate) fn clear_caches() {
    client_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    init_locks()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    share_ctx_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    fs_id_path_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// 从当前 `yunx_core::http` 运行时状态构造与主 HTTP 客户端一致的 `ProxyConfig`。
fn current_proxy_config() -> (Option<(String, u16)>, bool, ProxyConfig) {
    let (proxy, ignore_ssl) = crate::http::current_proxy_and_ssl();
    let cfg = match &proxy {
        Some((host, port)) => ProxyConfig {
            proxy_type: ProxyType::Http,
            host: host.clone(),
            port: *port,
            username: None,
            password: None,
            allow_fallback: true,
            ignore_ssl,
            no_proxy: false,
        },
        None => ProxyConfig {
            proxy_type: ProxyType::None,
            host: String::new(),
            port: 0,
            username: None,
            password: None,
            allow_fallback: true,
            ignore_ssl,
            no_proxy: true,
        },
    };
    (proxy, ignore_ssl, cfg)
}

/// 提取下载请求头（严格对齐 `BaiduPCS-Rust` 的 Android PCS UA 与纯 `BDUSS=...` Cookie）。
pub(crate) fn download_headers(credential: &str) -> (String, String) {
    let ua = yunx_baidupcs::mobile_user_agent().to_string();
    let map = yunx_baidupcs::parse_cookie_string(credential);
    let cookie = match map.get("BDUSS") {
        Some(bduss) if !bduss.is_empty() => format!("BDUSS={bduss}"),
        _ => credential.to_string(),
    };
    (ua, cookie)
}

/// 获取或创建并预热对应 Cookie / 代理 / SSL 配置的 `NetdiskClient`。
async fn client_for_cookie(cookie: &str) -> crate::ApiResult<Arc<NetdiskClient>> {
    let (proxy, ignore_ssl, proxy_cfg) = current_proxy_config();
    let key = (cookie.to_string(), proxy, ignore_ssl);
    if let Some(cached) = client_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned()
    {
        return Ok(cached);
    }
    // ★ 冷启动单飞：同一 key 的并发调用在此串行化，拿到锁后先双检缓存，
    //   只有第一个真正执行 login_with_cookies + perform_web_warmup，其余直接复用
    let init_lock = init_lock_for(&key);
    let _single_flight = init_lock.lock().await;
    if let Some(cached) = client_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned()
    {
        return Ok(cached);
    }

    let login = CookieLoginAuth::new_with_proxy(Some(&proxy_cfg))
        .map_err(|e| format!("初始化百度客户端失败：{e:#}"))?;
    let user_auth = login
        .login_with_cookies(cookie)
        .await
        .map_err(|e| format!("百度 Cookie 校验失败（请检查 BDUSS 是否有效）：{e:#}"))?;

    let has_ptoken = user_auth
        .ptoken
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let needs_warmup = has_ptoken
        && (user_auth.panpsc.is_none()
            || user_auth.csrf_token.is_none()
            || user_auth.bdstoken.is_none());

    let client = NetdiskClient::new_with_proxy(user_auth, Some(&proxy_cfg), None)
        .map_err(|e| format!("创建 BaiduPCS 客户端失败：{e:#}"))?;

    if needs_warmup {
        // 最佳努力预热 Web 会话（获取 PANPSC/BAIDUID/bdstoken），失败不阻断基本 Locate 下载
        let _ = client.perform_web_warmup().await;
    }

    let arc = Arc::new(client);
    let mut guard = client_cache().lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() > 8 {
        guard.clear();
    }
    guard.insert(key, Arc::clone(&arc));
    Ok(arc)
}

/// 登录时通过 `BaiduPCS-Rust` 校验 Cookie 并预填充客户端缓存。
/// - 校验/登录失败返回 `None`；
/// - 校验成功但昵称/用户名为空时返回 `Some("")`，避免把空昵称误判为登录失败（#317）。
pub(crate) async fn fetch_nickname_and_warm(cookie: &str) -> Option<String> {
    let client = client_for_cookie(cookie).await.ok()?;
    let auth = client.user_auth();
    Some(
        auth.nickname
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                let u = auth.username.trim();
                (!u.is_empty()).then(|| u.to_string())
            })
            .unwrap_or_default(),
    )
}

async fn get_quota_opt(client: &NetdiskClient) -> Option<QuotaInfo> {
    let (total, used) = client.get_quota().await.ok()?;
    Some(QuotaInfo {
        used: used as i64,
        total: total as i64,
        used_in_trash: 0,
    })
}

fn shared_file_to_cloud_file(f: SharedFileInfo, parent_dir: &str) -> CloudFile {
    let raw_fs_id = f.fs_id.to_string();
    CloudFile {
        fid: if f.is_dir {
            f.path.clone()
        } else {
            raw_fs_id.clone()
        },
        fname: f.name,
        fsize: f.size as i64,
        isdir: f.is_dir,
        pdir_fid: if f.is_dir {
            f.path.clone()
        } else {
            parent_dir.to_string()
        },
        fid_token: f.path,
        modify_time: String::new(),
        source_fid: raw_fs_id,
    }
}

fn canonical_share_id(kind: ShareKind, short_key: &str) -> String {
    match kind {
        ShareKind::Apaas => format!("apaas:{short_key}"),
        ShareKind::Personal => short_key.strip_prefix('1').unwrap_or(short_key).to_string(),
    }
}

// ---------------------------------------------------------------------------
// 分享解析、列目录、转存与取直链
// ---------------------------------------------------------------------------

pub(crate) async fn create_session(
    url: &str,
    pwd: Option<&str>,
    cred: &str,
) -> crate::ApiResult<ShareSession> {
    let cookie = require_cred(cred).await?;
    let client = client_for_cookie(&cookie).await?;
    let mut link = client
        .parse_share_link(url)
        .map_err(|e| format!("无法识别百度分享链接：{e:#}"))?;
    let effective_pwd = pwd
        .filter(|p| !p.trim().is_empty())
        .map(str::to_string)
        .or_else(|| link.password.clone());
    link.password = effective_pwd.clone();

    let page_info = client
        .access_share_page_for(&link, true)
        .await
        .map_err(|e| format!("访问百度分享页面失败：{e:#}"))?;

    let token = match effective_pwd {
        Some(ref p) => Some(
            client
                .verify_share_password_for(&page_info, p)
                .await
                .map_err(|e| format!("校验提取码失败：{e:#}"))?,
        ),
        None => None,
    };

    let share_id = canonical_share_id(link.kind, &link.short_key);
    share_ctx_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            share_id.clone(),
            PcsShareCtx {
                info: page_info,
                token: token.clone(),
            },
        );

    Ok(ShareSession {
        share_id,
        stoken: token.unwrap_or_default(),
        title: String::new(),
    })
}

pub(crate) async fn list_files(
    session: &ShareSession,
    dir_fid: &str,
    cred: &str,
) -> crate::ApiResult<Vec<CloudFile>> {
    let cookie = require_cred(cred).await?;
    let client = client_for_cookie(&cookie).await?;
    let mut ctx = share_ctx_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&session.share_id)
        .cloned()
        .ok_or("百度分享会话已过期，请重新解析分享链接")?;

    let is_root = dir_fid.trim().is_empty() || dir_fid == "/";
    let mut all = Vec::new();
    let mut page: u32 = 1;

    if is_root {
        loop {
            let res = client
                .list_share_files_for(&ctx.info, page, 100, ctx.token.as_deref())
                .await
                .map_err(|e| format!("列出百度分享目录失败：{e:#}"))?;
            if !res.uk.is_empty() {
                ctx.info.uk = res.uk.clone();
                if ctx.info.share_uk.is_empty() {
                    ctx.info.share_uk = res.uk;
                }
            }
            if !res.shareid.is_empty() {
                ctx.info.shareid = res.shareid;
            }
            let count = res.files.len();
            all.extend(
                res.files
                    .into_iter()
                    .map(|f| shared_file_to_cloud_file(f, "/")),
            );
            page += 1;
            if count < 100 || page > 100 {
                break;
            }
        }
        share_ctx_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session.share_id.clone(), ctx);
    } else {
        loop {
            let files = client
                .list_share_files_in_dir_for(&ctx.info, dir_fid, page, 100, ctx.token.as_deref())
                .await
                .map_err(|e| format!("列出百度分享子目录失败：{e:#}"))?;
            let count = files.len();
            all.extend(
                files
                    .into_iter()
                    .map(|f| shared_file_to_cloud_file(f, dir_fid)),
            );
            page += 1;
            if count < 100 || page > 100 {
                break;
            }
        }
    }

    Ok(all)
}

async fn ensure_temp_dir(client: &NetdiskClient) -> String {
    let dir = format!("/{TEMP_DIR_NAME}");
    if let Ok(list) = client.get_file_list("/", 1, 200).await {
        if list.list.iter().any(|f| f.path == dir) {
            return dir;
        }
    }
    match client.create_folder(&dir).await {
        Ok(resp) if resp.errno == 0 || resp.errno == -8 => dir,
        _ => "/".to_string(),
    }
}

pub(crate) async fn get_share_download_link(
    session: &ShareSession,
    file: &CloudFile,
    cred: &str,
    skip_space_check: bool,
) -> crate::ApiResult<DownloadLink> {
    let cookie = require_cred(cred).await?;
    let client = client_for_cookie(&cookie).await?;
    let ctx = share_ctx_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&session.share_id)
        .cloned()
        .ok_or("百度分享会话已过期，请重新解析分享链接")?;

    if !skip_space_check {
        let required = (file.fsize > 0).then_some(file.fsize);
        crate::share_link::ensure_enough_space(required, "百度", get_quota_opt(&client).await)?;
    }

    let raw_fid = file.effective_source_fid();
    let fs_id: u64 = raw_fid
        .parse()
        .map_err(|_| format!("无效的百度文件 ID：{raw_fid}"))?;
    let dir_path = ensure_temp_dir(&client).await;

    let tr = client
        .transfer_share_files_for(&ctx.info, &[fs_id], &dir_path, None, ctx.token.as_deref())
        .await
        .map_err(|e| format!("转存百度分享文件失败：{e:#}"))?;
    if !tr.success {
        return Err(tr.error.unwrap_or_else(|| "转存百度分享文件失败".to_string()));
    }

    let transferred_path = tr
        .transferred_paths
        .first()
        .cloned()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            if dir_path == "/" {
                format!("/{}", file.fname)
            } else {
                format!("{dir_path}/{}", file.fname)
            }
        });
    let transferred_fs_id = tr
        .transferred_fs_ids
        .first()
        .map(|id| id.to_string())
        .unwrap_or_else(|| raw_fid.to_string());

    // ★ 取全部 CDN 镜像：首条为主链、其余去重后至多 6 条入 mirror_urls，
    //   供下载引擎做多 CDN 分片轮询与慢节点自动切换
    let all = match client.get_locate_download_url(&transferred_path).await {
        Ok(urls) => urls,
        Err(e) => {
            let _ = client.delete_files_chunked(&[transferred_path]).await;
            return Err(format!("获取百度 LocateSign 高速直链失败：{e:#}"));
        }
    };
    let (dlink, mirror_urls) = pick_locate_urls(&all);
    if dlink.is_empty() {
        let _ = client.delete_files_chunked(&[transferred_path]).await;
        return Err("未返回可用的下载链接".into());
    }

    // 保留临时转存至下载完成回调再由 cleanup_temp_dir 分块清理，
    // 防止大文件分片续传或链接刷新中途 404/403
    Ok(DownloadLink {
        fid: transferred_fs_id,
        filename: file.fname.clone(),
        download_url: dlink,
        size: file.fsize,
        cleanup_dir_fid: Some(transferred_path),
        mirror_urls,
        ..Default::default()
    })
}

pub(crate) async fn transfer_file(
    session: &ShareSession,
    file: &CloudFile,
    to_dir_fid: &str,
    cred: &str,
    skip_space_check: bool,
) -> crate::ApiResult<Option<String>> {
    let cookie = require_cred(cred).await?;
    let client = client_for_cookie(&cookie).await?;
    let ctx = share_ctx_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&session.share_id)
        .cloned()
        .ok_or("百度分享会话已过期，请重新解析分享链接")?;

    if !skip_space_check {
        let required = (file.fsize > 0).then_some(file.fsize);
        crate::share_link::ensure_enough_space(required, "百度", get_quota_opt(&client).await)?;
    }

    let raw_fid = file.effective_source_fid();
    let fs_id: u64 = raw_fid
        .parse()
        .map_err(|_| format!("无效的百度文件 ID：{raw_fid}"))?;
    let target = map_dir(to_dir_fid);
    let tr = client
        .transfer_share_files_for(&ctx.info, &[fs_id], &target, None, ctx.token.as_deref())
        .await
        .map_err(|e| format!("转存百度分享文件失败：{e:#}"))?;
    if !tr.success {
        return Err(tr.error.unwrap_or_else(|| "转存百度分享文件失败".to_string()));
    }
    Ok(tr.transferred_fs_ids.first().map(|id| id.to_string()))
}

pub(crate) async fn cleanup_temp_dir(dir_fid: &str, cred: &str) -> crate::ApiResult<()> {
    let path = dir_fid.trim();
    if path.is_empty() || !path.starts_with('/') {
        return Ok(());
    }
    let cookie = match require_cred(cred).await {
        Ok(c) => c,
        Err(_) => return Ok(()),
    };
    let Ok(client) = client_for_cookie(&cookie).await else {
        return Ok(());
    };
    let _ = client.delete_files_chunked(&[path.to_string()]).await;
    Ok(())
}

pub(crate) async fn ensure_batch_space(sizes: &[i64], cred: &str) -> crate::ApiResult<()> {
    let cookie = require_cred(cred).await?;
    let quota = match client_for_cookie(&cookie).await {
        Ok(client) => get_quota_opt(&client).await,
        Err(_) => None,
    };
    crate::share_link::ensure_enough_space_for_batch(sizes, "百度", quota).map(|_| ())
}

// ---------------------------------------------------------------------------
// 个人网盘管理
// ---------------------------------------------------------------------------

pub(crate) async fn cloud_list(dir_fid: &str, cookie: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let client = client_for_cookie(cookie).await?;
    let dir = map_dir(dir_fid);
    let mut all = Vec::new();
    let mut page: u32 = 1;
    let mut id_map_updates = Vec::new();

    loop {
        let resp = client
            .get_file_list(&dir, page, 100)
            .await
            .map_err(|e| format!("列出百度网盘目录失败：{e:#}"))?;
        let count = resp.list.len();
        for item in resp.list {
            let fid = item.fs_id.to_string();
            id_map_updates.push((fid.clone(), item.path.clone()));
            all.push(CloudFile {
                fid,
                fname: item.server_filename,
                fsize: item.size as i64,
                isdir: item.isdir == 1,
                pdir_fid: dir.clone(),
                fid_token: item.path,
                modify_time: item.server_mtime.to_string(),
                source_fid: String::new(),
            });
        }
        page += 1;
        if count < 100 || page > 50 {
            break;
        }
    }

    if !id_map_updates.is_empty() {
        let mut cache = fs_id_path_cache().lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() > 20_000 {
            cache.clear();
        }
        for (fid, path) in id_map_updates {
            cache.insert(fid, path);
        }
    }

    Ok(all)
}

pub(crate) async fn cloud_mkdir(dir_fid: &str, name: &str, cookie: &str) -> crate::ApiResult<()> {
    let client = client_for_cookie(cookie).await?;
    let dir = map_dir(dir_fid);
    let path = if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    };
    let resp = client
        .create_folder(&path)
        .await
        .map_err(|e| format!("创建目录失败：{e:#}"))?;
    if resp.errno == 0 {
        Ok(())
    } else {
        Err(format!("创建目录失败（errno={}）", resp.errno))
    }
}

pub(crate) async fn cloud_rename(
    file: &CloudFile,
    new_name: &str,
    cookie: &str,
) -> crate::ApiResult<()> {
    let client = client_for_cookie(cookie).await?;
    let path = resolve_file_path(file);
    let outcome = client
        .rename_file(RenameItem {
            path,
            newname: new_name.to_string(),
            id: file.fid.trim().parse().unwrap_or(0),
        })
        .await
        .map_err(|e| format!("重命名失败：{e:#}"))?;
    match outcome {
        FileOperationOutcome::Success(_) => Ok(()),
        FileOperationOutcome::Failed { message, .. } => Err(format!("重命名失败：{message}")),
    }
}

pub(crate) async fn cloud_move(
    files: &[CloudFile],
    target_path: Option<&str>,
    cookie: &str,
) -> crate::ApiResult<()> {
    let client = client_for_cookie(cookie).await?;
    let dest = target_path.map(map_dir).unwrap_or_else(|| "/".to_string());
    let items: Vec<FileOperationItem> = files
        .iter()
        .map(|f| {
            let path = resolve_file_path(f);
            let newname = path
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| f.fname.clone());
            FileOperationItem {
                path,
                dest: dest.clone(),
                newname,
            }
        })
        .collect();
    let outcome = client
        .move_files(&items, Some(OnDup::Newcopy))
        .await
        .map_err(|e| format!("移动失败：{e:#}"))?;
    match outcome {
        FileOperationOutcome::Success(_) => Ok(()),
        FileOperationOutcome::Failed { message, .. } => Err(format!("移动失败：{message}")),
    }
}

pub(crate) async fn cloud_delete(files: &[CloudFile], cookie: &str) -> crate::ApiResult<()> {
    let client = client_for_cookie(cookie).await?;
    let paths: Vec<String> = files.iter().map(resolve_file_path).collect();
    let resp = client
        .delete_files_chunked(&paths)
        .await
        .map_err(|e| format!("删除失败：{e:#}"))?;
    if resp.success {
        Ok(())
    } else {
        Err(resp
            .error
            .unwrap_or_else(|| format!("删除失败（errno={:?}）", resp.errno)))
    }
}

pub(crate) async fn cloud_quota(cookie: &str) -> crate::ApiResult<Option<QuotaInfo>> {
    let client = client_for_cookie(cookie).await?;
    Ok(get_quota_opt(&client).await)
}

/// 从 LocateSign 返回的多 CDN 直链中挑出主链与备用镜像：
/// 过滤 `nb.cache` 坏节点 → 去重（保序）→ 首条为主链，其余至多 6 条入 `mirror_urls`；
/// 若所有节点都是 `nb.cache`，兜底保留首条（与既有降级语义一致）。
pub(crate) fn pick_locate_urls(all: &[String]) -> (String, Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    let mut good: Vec<&String> = Vec::new();
    for u in all {
        if u.starts_with("http://nb.cache") || u.starts_with("https://nb.cache") {
            continue;
        }
        if seen.insert(u.as_str()) {
            good.push(u);
        }
    }
    if good.is_empty() {
        // 全部是 nb.cache：兜底保留首条（去重后）
        let fallback: Vec<&String> = all.iter().collect();
        let first = fallback
            .first()
            .map(|s| (*s).clone())
            .unwrap_or_default();
        return (first, Vec::new());
    }
    let primary = good[0].clone();
    let mirrors = good[1..].iter().take(6).map(|s| (*s).clone()).collect();
    (primary, mirrors)
}

pub(crate) async fn cloud_download_link(
    file: &CloudFile,
    cookie: &str,
) -> crate::ApiResult<DownloadLink> {
    let client = client_for_cookie(cookie).await?;
    let path = resolve_file_path(file);
    let (dlink, mirror_urls) = if path.starts_with('/') {
        let all = client
            .get_locate_download_url(&path)
            .await
            .map_err(|e| format!("获取百度 LocateSign 直链失败：{e:#}"))?;
        pick_locate_urls(&all)
    } else {
        let fs_id: u64 = file
            .fid
            .trim()
            .parse()
            .map_err(|_| format!("无效的百度文件 ID：{}", file.fid))?;
        let resp = client
            .get_locate_download_urls(&[fs_id])
            .await
            .map_err(|e| format!("获取百度 LocateSign 直链失败：{e:#}"))?;
        let urls: Vec<String> = resp
            .list
            .into_iter()
            .next()
            .map(|info| info.dlink)
            .unwrap_or_default()
            .into_iter()
            .map(|u| u.url)
            .collect();
        pick_locate_urls(&urls)
    };
    if dlink.is_empty() {
        return Err("未返回可用的下载链接".into());
    }

    Ok(DownloadLink {
        fid: file.fid.clone(),
        filename: file.fname.clone(),
        download_url: dlink,
        size: file.fsize,
        mirror_urls,
        ..Default::default()
    })
}

/// 若调用方传入的 `fids` 均为路径或可从 `fs_id_path_cache` 映射为路径，则通过 `BaiduPCS-Rust::share_set` 创建；
/// 返回 `Ok(None)` 时由上层回退到基于 `fid_list` 的 `/share/set` 接口。
pub(crate) async fn try_cloud_create_share(
    fids: &[String],
    period: i32,
    passcode: &str,
    cookie: &str,
) -> crate::ApiResult<Option<String>> {
    let paths = {
        let cache = fs_id_path_cache().lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(fids.len());
        for fid in fids {
            if fid.starts_with('/') {
                out.push(fid.clone());
            } else if let Some(p) = cache.get(fid) {
                out.push(p.clone());
            } else {
                return Ok(None);
            }
        }
        out
    };

    let client = client_for_cookie(cookie).await?;
    let resp = client
        .share_set(&paths, period, passcode)
        .await
        .map_err(|e| format!("创建百度分享失败：{e:#}"))?;
    if resp.is_success() && !resp.link.trim().is_empty() {
        Ok(Some(resp.link))
    } else {
        Err(format!("创建百度分享失败：{}", resp.error_reason()))
    }
}

fn resolve_file_path(file: &CloudFile) -> String {
    if !file.fid_token.trim().is_empty() {
        return file.fid_token.clone();
    }
    if file.fid.starts_with('/') {
        return file.fid.clone();
    }
    if let Some(p) = fs_id_path_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&file.fid)
        .cloned()
    {
        return p;
    }
    file.fid.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_headers_extracts_pure_bduss_and_pcs_ua() {
        let (ua, cookie) = download_headers("BAIDUID=111; BDUSS=secret_val; STOKEN=222; PANPSC=333");
        assert!(ua.starts_with("netdisk;P2SP;3.0.0.8;"), "unexpected UA: {ua}");
        assert_eq!(cookie, "BDUSS=secret_val");
    }

    #[test]
    fn pick_locate_urls_filters_dedups_and_caps() {
        let all = vec![
            "https://nb.cache.example/x".to_string(),       // nb.cache 过滤
            "https://d.pcs.baidu.com/a".to_string(),        // 主链
            "https://d.pcs.baidu.com/a".to_string(),        // 去重
            "https://d1.pcs.baidu.com/b".to_string(),
            "http://nb.cache/y".to_string(),                // 过滤
            "https://d2.pcs.baidu.com/c".to_string(),
        ];
        let (primary, mirrors) = pick_locate_urls(&all);
        assert_eq!(primary, "https://d.pcs.baidu.com/a");
        assert_eq!(mirrors, vec!["https://d1.pcs.baidu.com/b", "https://d2.pcs.baidu.com/c"]);

        // 上限 6 条镜像
        let many: Vec<String> = (0..10).map(|i| format!("https://d{i}.pcs.baidu.com/u")).collect();
        let (p, m) = pick_locate_urls(&many);
        assert_eq!(p, "https://d0.pcs.baidu.com/u");
        assert_eq!(m.len(), 6, "镜像最多 6 条");

        // 全 nb.cache：兜底保留首条
        let bad = vec!["http://nb.cache/1".to_string(), "http://nb.cache/2".to_string()];
        let (p, m) = pick_locate_urls(&bad);
        assert_eq!(p, "http://nb.cache/1");
        assert!(m.is_empty());

        // 空列表
        let (p, m) = pick_locate_urls(&[]);
        assert!(p.is_empty());
        assert!(m.is_empty());
    }

    #[test]
    fn shared_file_dir_preserves_numeric_source_fid() {
        let dir = SharedFileInfo {
            fs_id: 9876543210,
            is_dir: true,
            path: "/folder/sub".to_string(),
            size: 0,
            name: "sub".to_string(),
        };
        let cf = shared_file_to_cloud_file(dir, "/folder");
        assert_eq!(cf.fid, "/folder/sub");
        assert_eq!(cf.source_fid, "9876543210");
        assert_eq!(cf.effective_source_fid(), "9876543210");

        let file = SharedFileInfo {
            fs_id: 12345,
            is_dir: false,
            path: "/folder/a.zip".to_string(),
            size: 10,
            name: "a.zip".to_string(),
        };
        let cf2 = shared_file_to_cloud_file(file, "/folder");
        assert_eq!(cf2.fid, "12345");
        assert_eq!(cf2.source_fid, "12345");
        assert_eq!(cf2.effective_source_fid(), "12345");
    }

    #[test]
    fn canonical_share_id_handles_personal_and_apaas() {
        assert_eq!(canonical_share_id(ShareKind::Personal, "1AbCdEf"), "AbCdEf");
        assert_eq!(canonical_share_id(ShareKind::Personal, "AbCdEf"), "AbCdEf");
        assert_eq!(canonical_share_id(ShareKind::Apaas, "xyz123"), "apaas:xyz123");
    }

    #[test]
    fn init_lock_single_flight_semantics() {
        // 同 key 同一把单飞锁（并发调用串行化）；异 key 各自独立；clear 后重建新锁
        let a1 = ("cookie-a".to_string(), None, false);
        let a2 = a1.clone();
        let b = ("cookie-b".to_string(), None, false);
        let l1 = init_lock_for(&a1);
        let l2 = init_lock_for(&a2);
        let lb = init_lock_for(&b);
        assert!(Arc::ptr_eq(&l1, &l2), "同 key 必须复用同一把锁");
        assert!(!Arc::ptr_eq(&l1, &lb), "异 key 必须各自独立");
        clear_caches();
        let l3 = init_lock_for(&a1);
        assert!(!Arc::ptr_eq(&l1, &l3), "clear 后应重建（旧锁等待者不受影响）");
    }

    #[tokio::test]
    async fn single_flight_lock_serializes_concurrent_holders() {
        // 真正的互斥语义：tokio Mutex 异步等待，持有期间他人不能进入
        let key = ("sf-cookie".to_string(), None, false);
        let lock = init_lock_for(&key);
        let g1 = lock.lock().await;
        let holder = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
        let h2 = {
            let lock2 = lock.clone();
            let holder = holder.clone();
            tokio::spawn(async move {
                let _g = lock2.lock().await;
                // 进入临界区：此时 g1 必然已释放（计数验证互斥）
                holder.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(holder.load(std::sync::atomic::Ordering::SeqCst), 0, "持锁期间他人不得进入");
        drop(g1);
        let _ = h2.await;
        assert_eq!(holder.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
