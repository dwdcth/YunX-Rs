//! 云盘统一分发（ResolveGateway.kt + CloudGateway.kt + ExtraGateway 的 Rust 合并移植）。
//!
//! 每个平台模块（quark/uc/…）暴露一组**冻结签名**的自由 async 函数；本模块按
//! `SharePlatform` 路由。单会话模型对齐桌面版：一次解析持有一个 `ShareSession`。

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Value, json};

use crate::db;
use crate::settings::SettingsRepository;
use crate::share_link::{CloudFile, DownloadLink, QuotaInfo, SharePlatform, ShareSession};

// ---------------------------------------------------------------------------
// 单会话状态
// ---------------------------------------------------------------------------

static SESSION: OnceLock<Mutex<Option<(SharePlatform, ShareSession)>>> = OnceLock::new();

fn session_slot() -> &'static Mutex<Option<(SharePlatform, ShareSession)>> {
    SESSION.get_or_init(|| Mutex::new(None))
}

pub fn bind_session(platform: SharePlatform, session: ShareSession) {
    let mut guard = session_slot().lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((platform, session));
}

pub fn current_session() -> Option<(SharePlatform, ShareSession)> {
    session_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn clear_session() {
    let mut guard = session_slot().lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

// ---------------------------------------------------------------------------
// 平台路由帮手（ResolveGateway 对应物）
// ---------------------------------------------------------------------------

/// 分享根目录（对齐 ResolveGateway.rootDirFor）：百度/光鸭/蓝奏两家无目录树语义，其余 "0"。
pub fn share_root_dir_for(platform: SharePlatform) -> &'static str {
    use SharePlatform::*;
    match platform {
        Baidu | Guangya | ILanzou | Lanzou => "",
        Quark | Uc | Xunlei | C139 | Pan123 | Pan115 => "0",
        Github => "",
    }
}

/// 个人盘根目录（对齐 CloudGateway.rootFor）：各平台自己的根标识。
pub fn cloud_root_dir_for(platform: SharePlatform) -> &'static str {
    use SharePlatform::*;
    match platform {
        Quark | Uc | Pan123 => "0",
        Xunlei => "",
        Baidu | C139 => "/",
        Pan115 => crate::cloud::pan115::ROOT_CID,
        Guangya => crate::cloud::guangya::ROOT_PARENT_ID,
        ILanzou => crate::cloud::ilanzou::ROOT_FOLDER_ID,
        Lanzou => crate::cloud::lanzou::ROOT_FOLDER_ID,
        Github => "",
    }
}

/// 当前登录凭证（游客返回空串）。
pub async fn credential_for(platform: SharePlatform) -> String {
    use SharePlatform::*;
    match platform {
        Quark => crate::cloud::quark::credential().await,
        Uc => crate::cloud::uc::credential().await,
        Xunlei => crate::cloud::xunlei::credential().await,
        Baidu => crate::cloud::baidu::credential().await,
        C139 => crate::cloud::c139::credential().await,
        Pan123 => crate::cloud::pan123::credential().await,
        Pan115 => crate::cloud::pan115::credential().await,
        Guangya => crate::cloud::guangya::credential().await,
        ILanzou => crate::cloud::ilanzou::credential().await,
        Lanzou => crate::cloud::lanzou::credential().await,
        Github => String::new(),
    }
}

/// 免登录可取直链的平台。
pub fn supports_guest_download(platform: SharePlatform) -> bool {
    matches!(
        platform,
        SharePlatform::Quark | SharePlatform::Uc | SharePlatform::Guangya | SharePlatform::ILanzou | SharePlatform::Lanzou
    )
}

/// 取链前的登录态刷新（夸克/UC 的 `__puus` 保鲜；其余平台直通）。
pub async fn fresh_credential(platform: SharePlatform) -> String {
    match platform {
        SharePlatform::Quark => crate::cloud::quark::fresh_credential().await,
        SharePlatform::Uc => crate::cloud::uc::fresh_credential().await,
        other => credential_for(other).await,
    }
}

/// 直链下载请求头（平台差异表，对齐桌面 ResolveViewModel.enqueueDownload）。
/// 游客链路时 credential 传 link.guest_cookie。
pub fn download_headers(
    platform: SharePlatform,
    credential: &str,
    link: &DownloadLink,
) -> HashMap<String, String> {
    use SharePlatform::*;
    let mut m = HashMap::new();
    let mut put = |k: &str, v: &str| {
        m.insert(k.to_string(), v.to_string());
    };
    match platform {
        Quark => {
            put("Cookie", credential);
            put("User-Agent", crate::cloud::quark::API_USER_AGENT);
            put("Referer", "https://pan.quark.cn/");
        }
        Uc => {
            if !link.guest_cookie.is_empty() && credential == link.guest_cookie {
                put("Cookie", &link.guest_cookie);
                put("User-Agent", crate::cloud::uc::GUEST_UA);
                put("Sec-Ch-Ua", crate::cloud::uc::GUEST_SEC_CH_UA);
                put("Referer", "https://drive.uc.cn/");
                put("Origin", "https://drive.uc.cn");
            } else {
                put("Cookie", credential);
                put("User-Agent", crate::cloud::uc::USER_AGENT);
                put("Referer", "https://drive.uc.cn/");
                put("Origin", "https://drive.uc.cn");
            }
        }
        Xunlei => {
            put("User-Agent", crate::cloud::xunlei::APP_UA);
        }
        Baidu => {
            let (ua, cookie) = crate::cloud::baidu::active_download_headers(credential);
            put("Cookie", &cookie);
            put("User-Agent", &ua);
        }
        C139 => {
            put("User-Agent", crate::cloud::c139::PC_UA);
        }
        Pan115 => {
            put("Cookie", &crate::cloud::pan115::merge_cookies(credential, &link.guest_cookie));
            put("User-Agent", crate::cloud::pan115::CLIENT_UA);
            put("Referer", "https://115.com/");
        }
        Pan123 => {
            put("User-Agent", crate::cloud::pan123::WEB_UA);
            put("Referer", "https://yun.123pan.cn/");
        }
        Guangya => {
            put("User-Agent", crate::cloud::guangya::WEB_UA);
            put("Referer", "https://www.guangyapan.com/");
        }
        ILanzou => {
            put("User-Agent", crate::cloud::ilanzou::WEB_UA);
            put("Referer", "https://www.ilanzou.com/");
            put("Origin", "https://www.ilanzou.com");
        }
        Lanzou => {
            let origin = url::Url::parse(&link.download_url)
                .ok()
                .map(|u| format!("{}://{}/", u.scheme(), u.host_str().unwrap_or("wwap.lanzouj.com")))
                .unwrap_or_else(|| "https://wwap.lanzouj.com/".to_string());
            put("User-Agent", crate::cloud::lanzou::WEB_UA);
            put("Referer", &origin);
            put("Cookie", "down_ip=1");
        }
        Github => {}
    }
    m
}

/// 夸克 CDN 节点优选；其余平台原样返回。
pub async fn fastest_url(platform: SharePlatform, url: &str, credential: &str) -> String {
    if platform == SharePlatform::Quark {
        crate::cloud::quark::fastest_cdn(url, credential).await
    } else {
        url.to_string()
    }
}

// ---------------------------------------------------------------------------
// 分享解析（ResolveGateway.repoFor 路由）
// ---------------------------------------------------------------------------

pub async fn create_session(platform: SharePlatform, url: &str, pwd: Option<&str>, cred: &str) -> crate::ApiResult<ShareSession> {
    use SharePlatform::*;
    match platform {
        Quark => crate::cloud::quark::create_session(url, pwd, cred).await,
        Uc => crate::cloud::uc::create_session(url, pwd, cred).await,
        Xunlei => crate::cloud::xunlei::create_session(url, pwd, cred).await,
        Baidu => crate::cloud::baidu::create_session(url, pwd, cred).await,
        C139 => crate::cloud::c139::create_session(url, pwd, cred).await,
        Pan123 => crate::cloud::pan123::create_session(url, pwd, cred).await,
        Pan115 => crate::cloud::pan115::create_session(url, pwd, cred).await,
        Guangya => crate::cloud::guangya::create_session(url, pwd, cred).await,
        ILanzou => crate::cloud::ilanzou::create_session(url, pwd, cred).await,
        Lanzou => crate::cloud::lanzou::create_session(url, pwd, cred).await,
        Github => Err("GitHub 发布走直链下载，不经过分享会话".into()),
    }
}

pub async fn list_files(
    platform: SharePlatform,
    session: &ShareSession,
    dir_fid: &str,
    cred: &str,
) -> crate::ApiResult<Vec<CloudFile>> {
    use SharePlatform::*;
    match platform {
        Quark => crate::cloud::quark::list_files(session, dir_fid, cred).await,
        Uc => crate::cloud::uc::list_files(session, dir_fid, cred).await,
        Xunlei => crate::cloud::xunlei::list_files(session, dir_fid, cred).await,
        Baidu => crate::cloud::baidu::list_files(session, dir_fid, cred).await,
        C139 => crate::cloud::c139::list_files(session, dir_fid, cred).await,
        Pan123 => crate::cloud::pan123::list_files(session, dir_fid, cred).await,
        Pan115 => crate::cloud::pan115::list_files(session, dir_fid, cred).await,
        Guangya => crate::cloud::guangya::list_files(session, dir_fid, cred).await,
        ILanzou => crate::cloud::ilanzou::list_files(session, dir_fid, cred).await,
        Lanzou => crate::cloud::lanzou::list_files(session, dir_fid, cred).await,
        Github => Err("GitHub 发布走直链下载，不经过分享会话".into()),
    }
}

/// 分享直链（游客/登录态自动分流；登录态免转存优先、夸克失败回退转存+清理）。
/// 返回 (直链, 生效凭证[游客=guestCookie；登录态=刷新后的 fresh Cookie], 头, 是否游客)。
pub async fn share_download_link_full(
    platform: SharePlatform,
    session: &ShareSession,
    file: &CloudFile,
) -> crate::ApiResult<(DownloadLink, String, HashMap<String, String>, bool)> {
    let cred = credential_for(platform).await;
    let guest = cred.is_empty();
    if guest && !supports_guest_download(platform) {
        return Err("该平台未登录时无法下载，请先在网盘页登录".into());
    }
    // 夸克/UC 的 __puus 刷新：取到的 fresh 必须同时用于取链**和**后续下载头/CDN 优选
    let mut fresh = String::new();
    let link = if guest {
        get_guest_share_download_link(platform, session, file).await?
    } else {
        fresh = fresh_credential(platform).await;
        match get_share_download_link_without_save(platform, session, file, &fresh).await {
            Ok(link) => link,
            Err(err) if platform == SharePlatform::Quark => {
                get_share_download_link(platform, session, file, &fresh)
                    .await
                    .map_err(|_| err)?
            }
            Err(err) => return Err(err),
        }
    };
    let effective_cred = if guest {
        link.guest_cookie.clone()
    } else {
        fresh.clone()
    };
    let final_url = fastest_url(platform, &link.download_url, &effective_cred).await;
    let mut link = link;
    link.download_url = final_url;
    let headers = download_headers(platform, &effective_cred, &link);
    Ok((link, effective_cred, headers, guest))
}

pub async fn get_share_download_link(
    platform: SharePlatform,
    session: &ShareSession,
    file: &CloudFile,
    cred: &str,
) -> crate::ApiResult<DownloadLink> {
    use SharePlatform::*;
    match platform {
        Quark => crate::cloud::quark::get_share_download_link(session, file, cred).await,
        Uc => crate::cloud::uc::get_share_download_link(session, file, cred).await,
        Xunlei => crate::cloud::xunlei::get_share_download_link(session, file, cred).await,
        Baidu => crate::cloud::baidu::get_share_download_link(session, file, cred).await,
        C139 => crate::cloud::c139::get_share_download_link(session, file, cred).await,
        Pan123 => crate::cloud::pan123::get_share_download_link(session, file, cred).await,
        Pan115 => crate::cloud::pan115::get_share_download_link(session, file, cred).await,
        Guangya => crate::cloud::guangya::get_share_download_link(session, file, cred).await,
        ILanzou => crate::cloud::ilanzou::get_share_download_link(session, file, cred).await,
        Lanzou => crate::cloud::lanzou::get_share_download_link(session, file, cred).await,
        Github => Err("GitHub 发布走直链下载，不经过分享会话".into()),
    }
}

pub async fn get_share_download_link_without_save(
    platform: SharePlatform,
    session: &ShareSession,
    file: &CloudFile,
    cred: &str,
) -> crate::ApiResult<DownloadLink> {
    use SharePlatform::*;
    match platform {
        Quark => crate::cloud::quark::get_share_download_link_without_save(session, file, cred).await,
        Uc => crate::cloud::uc::get_share_download_link_without_save(session, file, cred).await,
        Xunlei => crate::cloud::xunlei::get_share_download_link_without_save(session, file, cred).await,
        Baidu => crate::cloud::baidu::get_share_download_link_without_save(session, file, cred).await,
        C139 => crate::cloud::c139::get_share_download_link_without_save(session, file, cred).await,
        Pan123 => crate::cloud::pan123::get_share_download_link_without_save(session, file, cred).await,
        Pan115 => crate::cloud::pan115::get_share_download_link_without_save(session, file, cred).await,
        Guangya => crate::cloud::guangya::get_share_download_link_without_save(session, file, cred).await,
        ILanzou => crate::cloud::ilanzou::get_share_download_link_without_save(session, file, cred).await,
        Lanzou => crate::cloud::lanzou::get_share_download_link_without_save(session, file, cred).await,
        Github => Err("GitHub 发布走直链下载，不经过分享会话".into()),
    }
}

pub async fn get_guest_share_download_link(
    platform: SharePlatform,
    session: &ShareSession,
    file: &CloudFile,
) -> crate::ApiResult<DownloadLink> {
    use SharePlatform::*;
    match platform {
        Quark => crate::cloud::quark::get_guest_share_download_link(session, file).await,
        Uc => crate::cloud::uc::get_guest_share_download_link(session, file).await,
        Xunlei => crate::cloud::xunlei::get_guest_share_download_link(session, file).await,
        Baidu => crate::cloud::baidu::get_guest_share_download_link(session, file).await,
        C139 => crate::cloud::c139::get_guest_share_download_link(session, file).await,
        Pan123 => crate::cloud::pan123::get_guest_share_download_link(session, file).await,
        Pan115 => crate::cloud::pan115::get_guest_share_download_link(session, file).await,
        Guangya => crate::cloud::guangya::get_guest_share_download_link(session, file).await,
        ILanzou => crate::cloud::ilanzou::get_guest_share_download_link(session, file).await,
        Lanzou => crate::cloud::lanzou::get_guest_share_download_link(session, file).await,
        Github => Err("GitHub 发布走直链下载，不经过分享会话".into()),
    }
}

/// 转存（夸克走 save_to_cloud 语义）；返回新 fid（部分平台无）。
pub async fn transfer_file(
    platform: SharePlatform,
    session: &ShareSession,
    file: &CloudFile,
    to_dir_fid: &str,
    cred: &str,
    skip_space_check: bool,
) -> crate::ApiResult<Option<String>> {
    use SharePlatform::*;
    match platform {
        Quark => crate::cloud::quark::save_to_cloud(session, file, to_dir_fid, cred, skip_space_check).await,
        Uc => crate::cloud::uc::transfer_file(session, file, to_dir_fid, cred, skip_space_check).await,
        Xunlei => crate::cloud::xunlei::transfer_file(session, file, to_dir_fid, cred, skip_space_check).await,
        Baidu => crate::cloud::baidu::transfer_file(session, file, to_dir_fid, cred, skip_space_check).await,
        C139 => crate::cloud::c139::transfer_file(session, file, to_dir_fid, cred, skip_space_check).await,
        Pan123 => crate::cloud::pan123::transfer_file(session, file, to_dir_fid, cred, skip_space_check).await,
        Pan115 => crate::cloud::pan115::transfer_file(session, file, to_dir_fid, cred, skip_space_check).await,
        Guangya => crate::cloud::guangya::transfer_file(session, file, to_dir_fid, cred, skip_space_check).await,
        ILanzou => crate::cloud::ilanzou::transfer_file(session, file, to_dir_fid, cred, skip_space_check).await,
        Lanzou => crate::cloud::lanzou::transfer_file(session, file, to_dir_fid, cred, skip_space_check).await,
        Github => Err("GitHub 发布走直链下载，不经过分享会话".into()),
    }
}

pub async fn cleanup_temp_dir(platform: SharePlatform, dir_fid: &str, cred: &str) {
    let _ = match platform {
        SharePlatform::Quark => crate::cloud::quark::cleanup_temp_dir(dir_fid, cred).await,
        SharePlatform::Uc => crate::cloud::uc::cleanup_temp_dir(dir_fid, cred).await,
        SharePlatform::Xunlei => crate::cloud::xunlei::cleanup_temp_dir(dir_fid, cred).await,
        SharePlatform::Baidu => crate::cloud::baidu::cleanup_temp_dir(dir_fid, cred).await,
        SharePlatform::C139 => crate::cloud::c139::cleanup_temp_dir(dir_fid, cred).await,
        SharePlatform::Pan123 => crate::cloud::pan123::cleanup_temp_dir(dir_fid, cred).await,
        SharePlatform::Pan115 => crate::cloud::pan115::cleanup_temp_dir(dir_fid, cred).await,
        SharePlatform::Guangya => crate::cloud::guangya::cleanup_temp_dir(dir_fid, cred).await,
        SharePlatform::ILanzou => crate::cloud::ilanzou::cleanup_temp_dir(dir_fid, cred).await,
        SharePlatform::Lanzou => crate::cloud::lanzou::cleanup_temp_dir(dir_fid, cred).await,
        SharePlatform::Github => Ok(()),
    };
}

pub async fn ensure_batch_space(platform: SharePlatform, sizes: &[i64], cred: &str) -> crate::ApiResult<()> {
    use SharePlatform::*;
    match platform {
        Quark => crate::cloud::quark::ensure_batch_space(sizes, cred).await,
        Uc => crate::cloud::uc::ensure_batch_space(sizes, cred).await,
        Xunlei => crate::cloud::xunlei::ensure_batch_space(sizes, cred).await,
        Baidu => crate::cloud::baidu::ensure_batch_space(sizes, cred).await,
        C139 => crate::cloud::c139::ensure_batch_space(sizes, cred).await,
        Pan123 => crate::cloud::pan123::ensure_batch_space(sizes, cred).await,
        Pan115 => crate::cloud::pan115::ensure_batch_space(sizes, cred).await,
        Guangya => crate::cloud::guangya::ensure_batch_space(sizes, cred).await,
        ILanzou => crate::cloud::ilanzou::ensure_batch_space(sizes, cred).await,
        Lanzou => crate::cloud::lanzou::ensure_batch_space(sizes, cred).await,
        Github => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// 云盘文件操作（CloudGateway 路由）
// ---------------------------------------------------------------------------

pub async fn cloud_list(platform: SharePlatform, dir_fid: &str) -> crate::ApiResult<Vec<CloudFile>> {
    use SharePlatform::*;
    match platform {
        Quark => crate::cloud::quark::cloud_list(dir_fid).await,
        Uc => crate::cloud::uc::cloud_list(dir_fid).await,
        Xunlei => crate::cloud::xunlei::cloud_list(dir_fid).await,
        Baidu => crate::cloud::baidu::cloud_list(dir_fid).await,
        C139 => crate::cloud::c139::cloud_list(dir_fid).await,
        Pan123 => crate::cloud::pan123::cloud_list(dir_fid).await,
        Pan115 => crate::cloud::pan115::cloud_list(dir_fid).await,
        Guangya => crate::cloud::guangya::cloud_list(dir_fid).await,
        ILanzou => crate::cloud::ilanzou::cloud_list(dir_fid).await,
        Lanzou => crate::cloud::lanzou::cloud_list(dir_fid).await,
        Github => Ok(Vec::new()),
    }
}

pub async fn cloud_mkdir(platform: SharePlatform, dir_fid: &str, name: &str) -> crate::ApiResult<()> {
    use SharePlatform::*;
    match platform {
        Quark => crate::cloud::quark::cloud_mkdir(dir_fid, name).await,
        Uc => crate::cloud::uc::cloud_mkdir(dir_fid, name).await,
        Xunlei => crate::cloud::xunlei::cloud_mkdir(dir_fid, name).await,
        Baidu => crate::cloud::baidu::cloud_mkdir(dir_fid, name).await,
        C139 => crate::cloud::c139::cloud_mkdir(dir_fid, name).await,
        Pan123 => crate::cloud::pan123::cloud_mkdir(dir_fid, name).await,
        Pan115 => crate::cloud::pan115::cloud_mkdir(dir_fid, name).await,
        Guangya => crate::cloud::guangya::cloud_mkdir(dir_fid, name).await,
        ILanzou => crate::cloud::ilanzou::cloud_mkdir(dir_fid, name).await,
        Lanzou => crate::cloud::lanzou::cloud_mkdir(dir_fid, name).await,
        Github => Ok(()),
    }
}

pub async fn cloud_rename(platform: SharePlatform, file: &CloudFile, new_name: &str) -> crate::ApiResult<()> {
    use SharePlatform::*;
    match platform {
        Quark => crate::cloud::quark::cloud_rename(file, new_name).await,
        Uc => crate::cloud::uc::cloud_rename(file, new_name).await,
        Xunlei => crate::cloud::xunlei::cloud_rename(file, new_name).await,
        Baidu => crate::cloud::baidu::cloud_rename(file, new_name).await,
        C139 => crate::cloud::c139::cloud_rename(file, new_name).await,
        Pan123 => crate::cloud::pan123::cloud_rename(file, new_name).await,
        Pan115 => crate::cloud::pan115::cloud_rename(file, new_name).await,
        Guangya => crate::cloud::guangya::cloud_rename(file, new_name).await,
        ILanzou => crate::cloud::ilanzou::cloud_rename(file, new_name).await,
        Lanzou => crate::cloud::lanzou::cloud_rename(file, new_name).await,
        Github => Ok(()),
    }
}

pub async fn cloud_move(
    platform: SharePlatform,
    files: &[CloudFile],
    target_fid: &str,
    target_path: Option<&str>,
) -> crate::ApiResult<()> {
    use SharePlatform::*;
    match platform {
        Quark => crate::cloud::quark::cloud_move(files, target_fid, target_path).await,
        Uc => crate::cloud::uc::cloud_move(files, target_fid, target_path).await,
        Xunlei => crate::cloud::xunlei::cloud_move(files, target_fid, target_path).await,
        Baidu => crate::cloud::baidu::cloud_move(files, target_fid, target_path).await,
        C139 => crate::cloud::c139::cloud_move(files, target_fid, target_path).await,
        Pan123 => crate::cloud::pan123::cloud_move(files, target_fid, target_path).await,
        Pan115 => crate::cloud::pan115::cloud_move(files, target_fid, target_path).await,
        Guangya => crate::cloud::guangya::cloud_move(files, target_fid, target_path).await,
        ILanzou => crate::cloud::ilanzou::cloud_move(files, target_fid, target_path).await,
        Lanzou => crate::cloud::lanzou::cloud_move(files, target_fid, target_path).await,
        Github => Ok(()),
    }
}

pub async fn cloud_delete(platform: SharePlatform, files: &[CloudFile]) -> crate::ApiResult<()> {
    use SharePlatform::*;
    match platform {
        Quark => crate::cloud::quark::cloud_delete(files).await,
        Uc => crate::cloud::uc::cloud_delete(files).await,
        Xunlei => crate::cloud::xunlei::cloud_delete(files).await,
        Baidu => crate::cloud::baidu::cloud_delete(files).await,
        C139 => crate::cloud::c139::cloud_delete(files).await,
        Pan123 => crate::cloud::pan123::cloud_delete(files).await,
        Pan115 => crate::cloud::pan115::cloud_delete(files).await,
        Guangya => crate::cloud::guangya::cloud_delete(files).await,
        ILanzou => crate::cloud::ilanzou::cloud_delete(files).await,
        Lanzou => crate::cloud::lanzou::cloud_delete(files).await,
        Github => Ok(()),
    }
}

pub async fn cloud_quota(platform: SharePlatform) -> Option<QuotaInfo> {
    use SharePlatform::*;
    let r = match platform {
        Quark => crate::cloud::quark::cloud_quota().await,
        Uc => crate::cloud::uc::cloud_quota().await,
        Xunlei => crate::cloud::xunlei::cloud_quota().await,
        Baidu => crate::cloud::baidu::cloud_quota().await,
        C139 => crate::cloud::c139::cloud_quota().await,
        Pan123 => crate::cloud::pan123::cloud_quota().await,
        Pan115 => crate::cloud::pan115::cloud_quota().await,
        Guangya => crate::cloud::guangya::cloud_quota().await,
        ILanzou => crate::cloud::ilanzou::cloud_quota().await,
        Lanzou => crate::cloud::lanzou::cloud_quota().await,
        Github => Ok(None),
    };
    r.ok().flatten()
}

/// 10 平台配额并发快照。
pub async fn cloud_quota_all() -> HashMap<String, Option<QuotaInfo>> {
    let platforms = SharePlatform::all_drive();
    let mut out = HashMap::new();
    let mut handles = Vec::new();
    for p in platforms {
        handles.push(tokio::spawn(async move { cloud_quota(p).await }));
    }
    for (i, handle) in handles.into_iter().enumerate() {
        let value = handle.await.unwrap_or(None);
        out.insert(platforms[i].id().to_string(), value);
    }
    out
}

/// 个人盘直链（文件名兜底：取链响应不含 name 时回落到列表真实名）。
pub async fn cloud_download_link(platform: SharePlatform, file: &CloudFile) -> crate::ApiResult<DownloadLink> {
    use SharePlatform::*;
    let mut raw = match platform {
        Quark => crate::cloud::quark::cloud_download_link(file).await,
        Uc => crate::cloud::uc::cloud_download_link(file).await,
        Xunlei => crate::cloud::xunlei::cloud_download_link(file).await,
        Baidu => crate::cloud::baidu::cloud_download_link(file).await,
        C139 => crate::cloud::c139::cloud_download_link(file).await,
        Pan123 => crate::cloud::pan123::cloud_download_link(file).await,
        Pan115 => crate::cloud::pan115::cloud_download_link(file).await,
        Guangya => crate::cloud::guangya::cloud_download_link(file).await,
        ILanzou => crate::cloud::ilanzou::cloud_download_link(file).await,
        Lanzou => crate::cloud::lanzou::cloud_download_link(file).await,
        Github => Err("该平台的个人盘直链下载暂未接入".into()),
    }?;
    if raw.filename.trim().is_empty() || raw.filename == file.fid {
        raw.filename = file.fname.clone();
    }
    Ok(raw)
}

/// 创建分享（蓝奏两家无接口，返回明确错误）。
pub async fn cloud_create_share(
    platform: SharePlatform,
    fids: &[String],
    title: &str,
    passcode: &str,
    expired_type: i32,
) -> crate::ApiResult<String> {
    use SharePlatform::*;
    match platform {
        Quark => crate::cloud::quark::cloud_create_share(fids, title, passcode, expired_type).await,
        Uc => crate::cloud::uc::cloud_create_share(fids, title, passcode, expired_type).await,
        Baidu => crate::cloud::baidu::cloud_create_share(fids, title, passcode, expired_type).await,
        C139 => crate::cloud::c139::cloud_create_share(fids, title, passcode, expired_type).await,
        Pan123 => crate::cloud::pan123::cloud_create_share(fids, title, passcode, expired_type).await,
        Pan115 => crate::cloud::pan115::cloud_create_share(fids, title, passcode, expired_type).await,
        Guangya => crate::cloud::guangya::cloud_create_share(fids, title, passcode, expired_type).await,
        Xunlei => crate::cloud::xunlei::cloud_create_share(fids, title, passcode, expired_type).await,
        ILanzou | Lanzou | Github => Err("该平台暂不支持创建分享".into()),
    }
}

// ---------------------------------------------------------------------------
// 登录
// ---------------------------------------------------------------------------

pub async fn login_cookie(platform: SharePlatform, credential: &str, new_account: bool) -> crate::ApiResult<bool> {
    use SharePlatform::*;
    match platform {
        Quark => crate::cloud::quark::login_cookie(credential, new_account).await,
        Uc => crate::cloud::uc::login_cookie(credential, new_account).await,
        Baidu => crate::cloud::baidu::login_cookie(credential, new_account).await,
        C139 => crate::cloud::c139::login_cookie(credential, new_account).await,
        Pan115 => crate::cloud::pan115::login_cookie(credential, new_account).await,
        Lanzou => crate::cloud::lanzou::login_cookie(credential, new_account).await,
        Xunlei => crate::cloud::xunlei::login_cookie(credential, new_account).await,
        Pan123 | Guangya | ILanzou => Err(format!("{} 暂不支持粘贴凭据登录（请用账号密码登录）", platform.name())),
        Github => Err("GitHub 不支持粘贴网盘凭据登录".into()),
    }
}

pub async fn login_password(platform: SharePlatform, account: &str, password: &str) -> crate::ApiResult<()> {
    use SharePlatform::*;
    match platform {
        Pan123 => crate::cloud::pan123::login_password(account, password).await,
        Guangya => crate::cloud::guangya::login_password(account, password).await,
        ILanzou => crate::cloud::ilanzou::login_password(account, password).await,
        Xunlei => crate::cloud::xunlei::login_password(account, password).await,
        other => Err(format!("{} 暂不支持账号密码登录", other.name())),
    }
}

// ---------------------------------------------------------------------------
// 多源备选（C1/C2，share_download 的 altSources）
// ---------------------------------------------------------------------------

/// 多源分片支持的平台（其余平台即使开着也退回单源）。
pub fn multi_source_platform(platform: SharePlatform) -> bool {
    matches!(platform, SharePlatform::Quark | SharePlatform::Uc | SharePlatform::Xunlei)
}

/// 备选源：同一平台其它账号各自重新取一条直链（夸克/UC 直链绑定账号，同 URL 换 Cookie 不可靠）。
/// 返回 (直链 URL, 请求头) 列表。游客链路（主凭证为空）不建。
pub async fn build_alt_sources(
    platform: SharePlatform,
    session: &ShareSession,
    file: &CloudFile,
    main_cred: &str,
) -> Vec<(String, HashMap<String, String>)> {
    if !SettingsRepository::new().multi_source_active() || !multi_source_platform(platform) || main_cred.is_empty() {
        return Vec::new();
    }
    let alts: Vec<(String, DownloadLink)> = match platform {
        SharePlatform::Quark => crate::cloud::quark::alt_source_links(session, file, main_cred).await,
        SharePlatform::Uc => crate::cloud::uc::alt_source_links(session, file, main_cred).await,
        SharePlatform::Xunlei => crate::cloud::xunlei::alt_source_links(session, file, main_cred).await,
        _ => Ok(Vec::new()),
    }
    .unwrap_or_default();
    let mut out = Vec::with_capacity(alts.len());
    for (cred, link) in alts {
        let url = fastest_url(platform, &link.download_url, &cred).await;
        let headers = download_headers(platform, &cred, &link);
        out.push((url, headers));
    }
    out
}

// ---------------------------------------------------------------------------
// 批量下载（share_folder_download / batch_list）
// ---------------------------------------------------------------------------

pub struct BatchState {
    pub id: i64,
    pub title: String,
    pub total: std::sync::atomic::AtomicI64,
    pub done: std::sync::atomic::AtomicI64,
    pub failed: std::sync::atomic::AtomicI64,
    pub last_error: Mutex<Option<String>>,
}

static BATCHES: OnceLock<Mutex<Vec<Arc<BatchState>>>> = OnceLock::new();
static BATCH_ID_GEN: AtomicI64 = AtomicI64::new(0);

fn batches() -> &'static Mutex<Vec<Arc<BatchState>>> {
    BATCHES.get_or_init(|| Mutex::new(Vec::new()))
}

/// 启动分享目录批量下载：同步校验会话与登录态，通过后起后台任务递归展开并入队。
pub async fn start_folder_download(fid: &str, fname: &str, save_dir: &str) -> crate::ApiResult<i64> {
    let Some((platform, session)) = current_session() else {
        return Err("尚未解析任何分享".into());
    };
    let cred = credential_for(platform).await;
    if cred.is_empty() && !supports_guest_download(platform) {
        return Err("该平台未登录时无法下载，请先在网盘页登录".into());
    }
    let id = BATCH_ID_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let state = Arc::new(BatchState {
        id,
        title: if fname.is_empty() { session.title.clone() } else { fname.to_string() },
        total: std::sync::atomic::AtomicI64::new(0),
        done: std::sync::atomic::AtomicI64::new(0),
        failed: std::sync::atomic::AtomicI64::new(0),
        last_error: Mutex::new(None),
    });
    {
        let mut guard = batches().lock().unwrap_or_else(|e| e.into_inner());
        guard.push(state.clone());
        let len = guard.len();
        if len > 20 {
            guard.drain(0..len - 20);
        }
    }
    let fid = fid.to_string();
    let fname = fname.to_string();
    let save_dir = save_dir.to_string();
    let state_clone = state.clone();
    tokio::spawn(async move {
        run_folder_batch(state_clone, platform, &session, &fid, &fname, &cred, &save_dir).await;
    });
    Ok(id)
}

async fn run_folder_batch(
    state: Arc<BatchState>,
    platform: SharePlatform,
    session: &ShareSession,
    fid: &str,
    fname: &str,
    cred: &str,
    save_dir: &str,
) {
    // C1 多账号：批量下载逐文件轮换账号凭证
    let rotation = credential_rotation(platform, cred);
    let mut cred_index = 0usize;
    // 列目录失败时回退按单文件下载
    let files = match list_files(platform, session, fid, cred).await {
        Ok(files) => files,
        Err(_) => vec![CloudFile::new(fid, fname, -1, false, "")],
    };
    state.total.store(files.len() as i64, Ordering::SeqCst);
    let prefix = if fname.is_empty() { String::new() } else { format!("{fname}/") };
    for file in files {
        let cred_used = if rotation.len() > 1 {
            let c = rotation[cred_index % rotation.len()].clone();
            cred_index += 1;
            c
        } else {
            cred.to_string()
        };
        let result = if file.isdir {
            run_folder_batch_nested(&state, platform, session, &file.fid, &format!("{prefix}{}", file.fname), &cred_used, save_dir).await
        } else {
            enqueue_share_file(platform, session, &file, &prefix, &cred_used, save_dir).await
        };
        match result {
            Ok(()) => {
                state.done.fetch_add(1, Ordering::SeqCst);
            }
            Err(err) => {
                state.failed.fetch_add(1, Ordering::SeqCst);
                let mut guard = state.last_error.lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_none() {
                    *guard = Some(err);
                }
            }
        }
    }
}

async fn run_folder_batch_nested(
    state: &Arc<BatchState>,
    platform: SharePlatform,
    session: &ShareSession,
    fid: &str,
    prefix: &str,
    cred: &str,
    save_dir: &str,
) -> crate::ApiResult<()> {
    let files = list_files(platform, session, fid, cred).await?;
    state.total.fetch_add(files.len() as i64, Ordering::SeqCst);
    for file in files {
        let result = if file.isdir {
            Box::pin(run_folder_batch_nested(state, platform, session, &file.fid, &format!("{prefix}{}", file.fname), cred, save_dir)).await
        } else {
            enqueue_share_file(platform, session, &file, prefix, cred, save_dir).await
        };
        match result {
            Ok(()) => {
                state.done.fetch_add(1, Ordering::SeqCst);
            }
            Err(err) => {
                state.failed.fetch_add(1, Ordering::SeqCst);
                let mut guard = state.last_error.lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_none() {
                    *guard = Some(err);
                }
            }
        }
    }
    Ok(())
}

async fn enqueue_share_file(
    platform: SharePlatform,
    session: &ShareSession,
    file: &CloudFile,
    prefix: &str,
    cred: &str,
    save_dir: &str,
) -> crate::ApiResult<()> {
    let link = if cred.is_empty() {
        get_guest_share_download_link(platform, session, file).await?
    } else {
        match get_share_download_link_without_save(platform, session, file, cred).await {
            Ok(link) => link,
            Err(_) => get_share_download_link(platform, session, file, cred).await?,
        }
    };
    let effective_cred = if cred.is_empty() { link.guest_cookie.clone() } else { cred.to_string() };
    let final_url = fastest_url(platform, &link.download_url, &effective_cred).await;
    let mut link = link;
    link.download_url = final_url;
    let headers = download_headers(platform, &effective_cred, &link);
    let file_name = format!("{prefix}{}", link.filename);
    // 多 CDN 镜像（如百度 LocateSign 多节点）：同份请求头进备选源，批量下载同样拼速
    let mirror_sources: Vec<(String, HashMap<String, String>)> = link
        .mirror_urls
        .iter()
        .cloned()
        .map(|u| (u, headers.clone()))
        .collect();
    // 临时转存目录的清理挂在下载完成回调上（入队即删会把正在下载的文件删掉）
    let cleanup = link
        .cleanup_dir_fid
        .clone()
        .filter(|f| !f.is_empty())
        .map(|dir_fid| {
            let cred = effective_cred.clone();
            let plat = platform;
            std::sync::Arc::new(move || {
                let dir_fid = dir_fid.clone();
                let cred = cred.clone();
                let _ = crate::client::spawn_core(async move {
                    let _ = cleanup_temp_dir(plat, &dir_fid, &cred).await;
                });
            }) as crate::download::OnComplete
        });
    crate::download::enqueue(crate::download::EnqueueArgs {
        url: link.download_url,
        file_name,
        headers,
        size: link.size,
        platform: platform.id().to_string(),
        alt_sources: mirror_sources,
        save_dir: save_dir.to_string(),
        on_complete: cleanup,
        ..Default::default()
    })
    .await?;
    Ok(())
}

/// batch_list 快照：按 id 降序、只取最近 20 个。
pub fn batches_json() -> Value {
    let guard = batches().lock().unwrap_or_else(|e| e.into_inner());
    let arr: Vec<Value> = guard
        .iter()
        .rev()
        .take(20)
        .map(|b| {
            json!({
                "id": b.id,
                "title": b.title,
                "total": b.total.load(Ordering::SeqCst),
                "done": b.done.load(Ordering::SeqCst),
                "failed": b.failed.load(Ordering::SeqCst),
                "lastError": b.last_error.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            })
        })
        .collect();
    json!(arr)
}

/// 同平台全部账号凭证（C1 轮换）；只有一个账号（或游客）时返回主凭证单元素列表。
fn credential_rotation(platform: SharePlatform, fallback: &str) -> Vec<String> {
    let db = db::global();
    let creds: Vec<String> = match platform {
        SharePlatform::Quark => db.quark_accounts().unwrap_or_default().into_iter().map(|a| a.cookie).collect(),
        SharePlatform::Uc => db.uc_accounts().unwrap_or_default().into_iter().map(|a| a.cookie).collect(),
        SharePlatform::Baidu => db.baidu_accounts().unwrap_or_default().into_iter().map(|a| a.cookie).collect(),
        SharePlatform::C139 => db
            .c139_accounts()
            .unwrap_or_default()
            .into_iter()
            .map(|a| format!("{}\x01{}", a.cookie, a.authorization))
            .collect(),
        SharePlatform::Pan123 => db.pan123_accounts().unwrap_or_default().into_iter().map(|a| a.access_token).collect(),
        SharePlatform::Pan115 => db.pan115_accounts().unwrap_or_default().into_iter().map(|a| a.cookie).collect(),
        SharePlatform::Guangya => db
            .guangya_accounts()
            .unwrap_or_default()
            .into_iter()
            .map(|a| format!("{}\x01{}\x01{}\x01{}", a.access_token, a.refresh_token, a.device_id, a.device_sign))
            .collect(),
        SharePlatform::ILanzou => db
            .ilanzou_accounts()
            .unwrap_or_default()
            .into_iter()
            .map(|a| format!("{}\x01{}", a.app_token, a.uuid))
            .collect(),
        SharePlatform::Lanzou => db.lanzou_accounts().unwrap_or_default().into_iter().map(|a| a.cookie).collect(),
        SharePlatform::Xunlei | SharePlatform::Github => Vec::new(),
    }
    .into_iter()
    .filter(|c| !c.trim().is_empty())
    .collect();
    if creds.is_empty() {
        vec![fallback.to_string()]
    } else {
        creds
    }
}

// ---------------------------------------------------------------------------
// share_resolve 全流程（含星海口令兜底）
// ---------------------------------------------------------------------------

pub struct ResolveOutcome {
    pub platform: SharePlatform,
    pub session: ShareSession,
    pub files: Vec<CloudFile>,
    pub guest: bool,
    pub used_command: bool,
}

/// 分享解析入口：链接识别（失败时按星海口令兜底）→ 建会话 → 根目录列表。
pub async fn resolve_share(url: &str, pwd: Option<&str>) -> crate::ApiResult<ResolveOutcome> {
    let mut used_command = false;
    let (parsed, effective_url) = match crate::share_link::parse_share(url) {
        Some(p) => (p, url.trim().to_string()),
        None => {
            // 星海口令兜底：中文口令 → 分享链接 → 重新按标准链路解析
            let command = url.trim();
            if !crate::cloud::starsea::looks_like_command(command) {
                return Err("无法识别的分享链接".into());
            }
            used_command = true;
            let link = crate::cloud::starsea::resolve_to_share_link(command).await?;
            let parsed = crate::share_link::parse_share(&link)
                .ok_or("口令解析结果不是有效的分享链接")?;
            (parsed, link)
        }
    };
    let platform = parsed.platform;
    let cred = credential_for(platform).await;
    // 建会话必须用真实分享链接（星海口令命中的场合传原始口令文本只会失败）
    let session = create_session(platform, &effective_url, parsed.pwd.as_deref().or(pwd), &cred)
        .await
        .map_err(|e| format!("建会话失败：{e}"))?;
    bind_session(platform, session.clone());
    let root_fid = share_root_dir_for(platform).to_string();
    let files = list_files(platform, &session, &root_fid, &cred)
        .await
        .map_err(|e| format!("列目录失败：{e}"))?;
    Ok(ResolveOutcome {
        platform,
        session,
        files,
        guest: cred.is_empty(),
        used_command,
    })
}

/// 各网盘列表接口的修改时间五花八门：夸克/UC 的毫秒时间戳、百度 PCS 的秒级 epoch、
/// pan123 的 ISO8601、pan115 的既有文本……统一在引擎 JSON 出口（`files_json`）归一为
/// `YYYY-MM-DD HH:MM:SS`（本地时区），桌面端与 WebUI 共享同一份结果。
/// 无法识别的文本原样透传，空串保持空（UI 各自渲染「—」）。
pub fn normalize_modify_time(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    let fmt = |dt: chrono::DateTime<chrono::Local>| dt.format("%Y-%m-%d %H:%M:%S").to_string();
    // 纯数字：14 位 yyyyMMddHHmmss（139 云盘等）/ 13 位毫秒 / 10 位秒级 Unix 时间戳
    if s.len() == 14 && s.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y%m%d%H%M%S") {
            return dt.format("%Y-%m-%d %H:%M:%S").to_string();
        }
    }
    if s.len() == 13 && s.bytes().all(|b| b.is_ascii_digit()) {
        if let Some(dt) = chrono::DateTime::from_timestamp_millis(s.parse::<i64>().unwrap_or(0)) {
            return fmt(dt.with_timezone(&chrono::Local));
        }
    }
    if s.len() == 10 && s.bytes().all(|b| b.is_ascii_digit()) {
        if let Some(dt) = chrono::DateTime::from_timestamp(s.parse::<i64>().unwrap_or(0), 0) {
            return fmt(dt.with_timezone(&chrono::Local));
        }
    }
    // RFC3339（含 Z / 数字偏移），如 2026-08-06T12:00:00Z
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return fmt(dt.with_timezone(&chrono::Local));
    }
    // 无时区 ISO（T 分隔）：pan123 UpdateAt 等，仅把 T 换成空格保持其余不变
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
        return dt.format("%Y-%m-%d %H:%M:%S").to_string();
    }
    // 已是 `YYYY-MM-DD HH:MM(:SS)` 或平台自有文本：原样透传
    s.to_string()
}

/// 文件列表排序字段（桌面端与 WebUI 共享语义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FileSortField {
    #[default]
    Name,
    Size,
    ModifyTime,
}

/// 文件列表排序方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FileSortDir {
    #[default]
    Asc,
    Desc,
}

/// 自然语言（数值感知）字符串比较：
/// - 连续 ASCII 数字按数值大小比较（如 `"9" < "10"`、`"第2集" < "第10集"`），任意长度不溢出；
/// - 数值相同但前导零个数不同时（如 `"1"` 与 `"01"`），延迟到其余文本相同后再决出稳定次序；
/// - 非数字字符按大小写不敏感比较（ASCII 走零分配快路径）。
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let mut ai = a;
    let mut bi = b;
    let mut zero_tie: Option<Ordering> = None;

    while !ai.is_empty() && !bi.is_empty() {
        let a_digit = ai.as_bytes()[0].is_ascii_digit();
        let b_digit = bi.as_bytes()[0].is_ascii_digit();
        if a_digit && b_digit {
            let a_end = ai.bytes().position(|c| !c.is_ascii_digit()).unwrap_or(ai.len());
            let b_end = bi.bytes().position(|c| !c.is_ascii_digit()).unwrap_or(bi.len());
            let (a_run, a_rest) = ai.split_at(a_end);
            let (b_run, b_rest) = bi.split_at(b_end);

            let a_trim = a_run.bytes().position(|c| c != b'0').unwrap_or(a_run.len());
            let b_trim = b_run.bytes().position(|c| c != b'0').unwrap_or(b_run.len());
            let a_sig = &a_run[a_trim..];
            let b_sig = &b_run[b_trim..];

            let ord = a_sig.len().cmp(&b_sig.len()).then_with(|| a_sig.cmp(b_sig));
            if ord != Ordering::Equal {
                return ord;
            }
            if zero_tie.is_none() && a_run.len() != b_run.len() {
                zero_tie = Some(a_run.len().cmp(&b_run.len()));
            }
            ai = a_rest;
            bi = b_rest;
        } else {
            let Some(ac) = ai.chars().next() else { break };
            let Some(bc) = bi.chars().next() else { break };
            let ord = if ac.is_ascii() && bc.is_ascii() {
                ac.to_ascii_lowercase().cmp(&bc.to_ascii_lowercase())
            } else {
                ac.to_lowercase().cmp(bc.to_lowercase())
            };
            if ord != Ordering::Equal {
                return ord;
            }
            ai = &ai[ac.len_utf8()..];
            bi = &bi[bc.len_utf8()..];
        }
    }

    ai.len()
        .cmp(&bi.len())
        .then_with(|| zero_tie.unwrap_or(Ordering::Equal))
        .then_with(|| a.cmp(b))
}

/// 统一的文件条目排序比较（调用方应提前通过 [`normalize_modify_time`] 归一时间戳以避免重复解析）：
/// - 目录始终排在文件之前；
/// - 按文件名：自然语言排序（随升/降序翻转）；
/// - 按大小：文件按字节大小排序（随升/降序翻转），目录固定按自然文件名升序；
/// - 按修改时间：空时间在升/降序中均沉底，非空按归一时间字符串排序（随升/降序翻转）。
#[allow(clippy::too_many_arguments)]
pub fn compare_file_entry(
    a_isdir: bool,
    a_name: &str,
    a_size: i64,
    a_norm_mtime: &str,
    b_isdir: bool,
    b_name: &str,
    b_size: i64,
    b_norm_mtime: &str,
    field: FileSortField,
    dir: FileSortDir,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let apply_dir = |ord: Ordering| match dir {
        FileSortDir::Asc => ord,
        FileSortDir::Desc => ord.reverse(),
    };

    match b_isdir.cmp(&a_isdir) {
        Ordering::Equal => {}
        ord => return ord,
    }

    match field {
        FileSortField::Name => apply_dir(natural_cmp(a_name, b_name)),
        FileSortField::Size => {
            if a_isdir {
                natural_cmp(a_name, b_name)
            } else {
                apply_dir(a_size.cmp(&b_size)).then_with(|| natural_cmp(a_name, b_name))
            }
        }
        FileSortField::ModifyTime => match (a_norm_mtime.is_empty(), b_norm_mtime.is_empty()) {
            (true, true) => natural_cmp(a_name, b_name),
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                apply_dir(a_norm_mtime.cmp(b_norm_mtime)).then_with(|| natural_cmp(a_name, b_name))
            }
        },
    }
}

/// 文件列表排序 + JSON（目录在前、文件名默认自然语言升序、时间归一为 `YYYY-MM-DD HH:MM:SS`）。
pub fn files_json(files: &[CloudFile]) -> Value {
    let mut sorted: Vec<&CloudFile> = files.iter().collect();
    sorted.sort_by(|a, b| {
        b.isdir
            .cmp(&a.isdir)
            .then_with(|| natural_cmp(&a.fname, &b.fname))
    });
    let arr: Vec<Value> = sorted
        .iter()
        .map(|f| {
            json!({
                "fid": f.fid,
                "fname": f.fname,
                "fsize": f.fsize,
                "isdir": f.isdir,
                "fidToken": f.fid_token,
                "modifyTime": normalize_modify_time(&f.modify_time),
                "sourceFid": f.source_fid,
            })
        })
        .collect();
    json!(arr)
}

pub mod quark;
pub mod uc;
pub mod starsea;
pub mod xunlei;
pub mod baidu;
pub mod baidu_pcs;
pub mod c139;
pub mod pan123;
pub mod pan115;
pub mod guangya;
pub mod ilanzou;
pub mod lanzou;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_modify_time_covers_epoch_iso_and_passthrough() {
        // 空串保持空（UI 渲染「—」）
        assert_eq!(normalize_modify_time(""), "");
        assert_eq!(normalize_modify_time("   "), "");
        // 13 位毫秒时间戳（夸克/UC 实际形态）→ 本地时区年月日时分秒
        let ms = 1_786_063_494_742i64;
        let expect = chrono::DateTime::from_timestamp_millis(ms)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        assert_eq!(normalize_modify_time("1786063494742"), expect);
        // 10 位秒级 epoch（百度 PCS server_mtime）→ 同一格式
        let secs = 1_753_512_000i64;
        let expect = chrono::DateTime::from_timestamp(secs, 0)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        assert_eq!(normalize_modify_time("1753512000"), expect);
        // RFC3339（含 Z）→ 转本地
        let expect = chrono::DateTime::parse_from_rfc3339("2026-08-06T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        assert_eq!(normalize_modify_time("2026-08-06T12:00:00Z"), expect);
        // 无时区 ISO：T 换空格
        assert_eq!(normalize_modify_time("2026-08-06T12:00:01"), "2026-08-06 12:00:01");
        // 既有文本 / 前后空白：透传 + 去空白
        assert_eq!(normalize_modify_time("2026-01-01 00:00:00"), "2026-01-01 00:00:00");
        assert_eq!(normalize_modify_time("20260405123456"), "2026-04-05 12:34:56");
        assert_eq!(normalize_modify_time("20261399123456"), "20261399123456");
        assert_eq!(normalize_modify_time(" 2025-05-05 08:30 "), "2025-05-05 08:30");
        assert_eq!(normalize_modify_time("昨天"), "昨天");
    }

    #[test]
    fn files_json_normalizes_modify_time() {
        let files = vec![CloudFile {
            fid: "a".into(),
            fname: "f.bin".into(),
            fsize: 1,
            isdir: false,
            fid_token: String::new(),
            modify_time: "1786063494742".into(),
            pdir_fid: String::new(),
            source_fid: String::new(),
        }];
        let arr = files_json(&files);
        let expect = chrono::DateTime::from_timestamp_millis(1_786_063_494_742)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        assert_eq!(arr[0]["modifyTime"].as_str().unwrap(), expect);
    }

    #[test]
    fn natural_cmp_orders_numbers_naturally() {
        let mut names = vec![
            "第10集.mp4",
            "第2集.mp4",
            "第1集.mp4",
            "第9集.mp4",
            "100.txt",
            "20.txt",
            "9.txt",
            "10.txt",
            "1.txt",
            "ep02.mkv",
            "ep10.mkv",
            "Ep1.mkv",
            "ep01.mkv",
        ];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            names,
            vec![
                "1.txt",
                "9.txt",
                "10.txt",
                "20.txt",
                "100.txt",
                "Ep1.mkv",
                "ep01.mkv",
                "ep02.mkv",
                "ep10.mkv",
                "第1集.mp4",
                "第2集.mp4",
                "第9集.mp4",
                "第10集.mp4",
            ]
        );
        // 超长数字不溢出
        assert_eq!(
            natural_cmp("999999999999999999999999999999", "1000000000000000000000000000000"),
            std::cmp::Ordering::Less
        );
        // 前导零延迟到后续文本比较
        assert_eq!(natural_cmp("ep01_a.mp4", "ep1_b.mp4"), std::cmp::Ordering::Less);
    }

    #[test]
    fn compare_file_entry_keeps_dirs_top_and_empty_mtime_bottom() {
        let mut rows = vec![
            (false, "file10.mp4", 100i64, "2025-01-01 00:00:00"),
            (false, "file2.mp4", 500i64, ""),
            (false, "file9.mp4", 300i64, "2026-05-01 12:00:00"),
            (true, "dir10", 0i64, "2025-03-01 00:00:00"),
            (true, "dir2", 0i64, ""),
        ];

        // 默认文件名升序：目录置顶且自然排序，文件自然排序
        rows.sort_by(|a, b| {
            compare_file_entry(a.0, a.1, a.2, a.3, b.0, b.1, b.2, b.3, FileSortField::Name, FileSortDir::Asc)
        });
        assert_eq!(
            rows.iter().map(|r| r.1).collect::<Vec<_>>(),
            vec!["dir2", "dir10", "file2.mp4", "file9.mp4", "file10.mp4"]
        );

        // 文件名降序：目录仍置顶
        rows.sort_by(|a, b| {
            compare_file_entry(a.0, a.1, a.2, a.3, b.0, b.1, b.2, b.3, FileSortField::Name, FileSortDir::Desc)
        });
        assert_eq!(
            rows.iter().map(|r| r.1).collect::<Vec<_>>(),
            vec!["dir10", "dir2", "file10.mp4", "file9.mp4", "file2.mp4"]
        );

        // 大小降序：目录置顶且保持自然名升序，文件按大小降序
        rows.sort_by(|a, b| {
            compare_file_entry(a.0, a.1, a.2, a.3, b.0, b.1, b.2, b.3, FileSortField::Size, FileSortDir::Desc)
        });
        assert_eq!(
            rows.iter().map(|r| r.1).collect::<Vec<_>>(),
            vec!["dir2", "dir10", "file2.mp4", "file9.mp4", "file10.mp4"]
        );

        // 修改时间降序 / 升序：空时间均沉底
        rows.sort_by(|a, b| {
            compare_file_entry(a.0, a.1, a.2, a.3, b.0, b.1, b.2, b.3, FileSortField::ModifyTime, FileSortDir::Desc)
        });
        assert_eq!(
            rows.iter().map(|r| r.1).collect::<Vec<_>>(),
            vec!["dir10", "dir2", "file9.mp4", "file10.mp4", "file2.mp4"]
        );

        rows.sort_by(|a, b| {
            compare_file_entry(a.0, a.1, a.2, a.3, b.0, b.1, b.2, b.3, FileSortField::ModifyTime, FileSortDir::Asc)
        });
        assert_eq!(
            rows.iter().map(|r| r.1).collect::<Vec<_>>(),
            vec!["dir10", "dir2", "file10.mp4", "file9.mp4", "file2.mp4"]
        );
    }

    #[test]
    fn files_json_uses_natural_filename_order() {
        let mk = |name: &str, isdir: bool| CloudFile {
            fid: name.into(),
            fname: name.into(),
            fsize: 1,
            isdir,
            fid_token: String::new(),
            modify_time: String::new(),
            pdir_fid: String::new(),
            source_fid: String::new(),
        };
        let arr = files_json(&[mk("10.mp4", false), mk("2.mp4", false), mk("9.mp4", false), mk("1.mp4", false), mk("dir10", true), mk("dir2", true)]);
        let got: Vec<&str> = arr.as_array().unwrap().iter().map(|v| v["fname"].as_str().unwrap()).collect();
        assert_eq!(got, vec!["dir2", "dir10", "1.mp4", "2.mp4", "9.mp4", "10.mp4"]);
    }
}
