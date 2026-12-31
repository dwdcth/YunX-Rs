//! 百度网盘（BaiduApi.kt + BaiduConstants.kt + BaiduAccountRepository.kt + BaiduResolveRepository.kt 的 Rust 移植）。
//!
//! ⚠️ 本文件签名已冻结（cloud/mod.rs 依赖）；内部实现可自由组织。
//!
//! 登录态 BDUSS 经 Cookie 携带；分享解析链路 share/verify → xpan/share → share/transfer →
//! locatedownload（appall 高速链）。全部基于抓包字段，错误码用 errno（0 表示成功）判定。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};

use crate::db::QuarkAccount;
use crate::share_link::{CloudFile, DownloadLink, QuotaInfo, ShareSession};

/// 百度客户端 UA（yun/api/list、filemanager、locatedownload 使用；对齐 BaiduConstants.UA_NETDISK）。
pub const UA_NETDISK: &str = "netdisk;12.24.6;piano;android-android;16;JSbridge4.4.0;jointBridge;1.1.0";

/// PC 网页 UA（share/verify、xpan/share、gettemplatevariable 使用；对齐 BaiduConstants.UA_WEB）。
pub const UA_WEB: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

/// 百度网盘统一 app_id（对齐 BaiduConstants.APP_ID）。
pub const APP_ID: &str = "250528";

/// 临时转存目录名（对齐抓包）。
pub const TEMP_DIR_NAME: &str = "YunX临时转存";

/// 当前是否启用 `BaiduPCS-Rust` 防风控百度引擎（默认启用；切回 `"yunx"` 时走原版内置实现）。
pub fn use_baidupcs_engine() -> bool {
    crate::settings::SettingsRepository::new().baidu_engine() != crate::settings::BAIDU_ENGINE_YUNX
}

/// 返回当前生效百度引擎对应的下载请求头 `(User-Agent, Cookie)`。
pub fn active_download_headers(credential: &str) -> (String, String) {
    if use_baidupcs_engine() {
        super::baidu_pcs::download_headers(credential)
    } else {
        (UA_NETDISK.to_string(), credential.to_string())
    }
}

// ---------------------------------------------------------------------------
// 进程内状态（BaiduApi 实例字段 / BaiduResolveRepository 缓存的对应物）
// ---------------------------------------------------------------------------

/// bdstoken 缓存（登录态内长期有效）
fn bdstoken_cache() -> &'static Mutex<Option<String>> {
    static CACHE: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

/// surl → sekey（verify 返回的 randsk）
fn sekeys() -> &'static Mutex<HashMap<String, String>> {
    static MAP: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// surl → (share_id, uk)，由列表接口返回（转存必需）
fn share_infos() -> &'static Mutex<HashMap<String, (String, String)>> {
    static MAP: OnceLock<Mutex<HashMap<String, (String, String)>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

// ---------------------------------------------------------------------------
// JSON / URL 小工具（org.json optXxx 与 java.net.URLEncoder 的行为对齐）
// ---------------------------------------------------------------------------

fn j_str(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn j_long(v: &Value, key: &str) -> i64 {
    match v.get(key) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// java.net.URLEncoder.encode(s, "UTF-8") 对应物：字母数字与 `.-*_` 保留、空格→`+`、其余 %XX。
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'*' | b'_' => out.push(*b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 账号槽位（MultiAccountEntity.resolveAccountSlot 对应物）：
/// 无账号 ⇒ 平台常量主键并设主账号；「添加账号」⇒ 新主键非主账号；日常重登 ⇒ 覆盖主账号行。
/// （baidu/c139/quark/uc/xunlei 共用同一条规则，供本 crate 其它平台模块复用。）
pub(crate) fn resolve_account_slot(existing: Option<&QuarkAccount>, new_account: bool, platform: &str) -> (String, bool, String) {
    match existing {
        None => (platform.to_string(), true, String::new()),
        Some(_) if new_account => (format!("{platform}-{}", ts36()), false, String::new()),
        Some(acc) => (acc.id.clone(), acc.is_primary, acc.remark.clone()),
    }
}

/// 当前毫秒时间戳的 36 进制串（对齐 Kotlin `System.currentTimeMillis().toString(36)`；
/// baidu/c139/quark/uc 的账号槽位共用）。
pub(crate) fn ts36() -> String {
    let mut n = crate::db::now_millis() as u64;
    let mut out = Vec::new();
    while n > 0 {
        out.push(char::from_digit((n % 36) as u32, 36).unwrap_or('0'));
        n /= 36;
    }
    if out.is_empty() {
        out.push('0');
    }
    out.into_iter().rev().collect()
}

fn now_secs() -> i64 {
    crate::db::now_millis() / 1000
}

// ---------------------------------------------------------------------------
// 账号（BaiduAccountRepository 对应物）
// ---------------------------------------------------------------------------

fn valid_cookie_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^'
                        | b'_' | b'`' | b'|' | b'~'
                )
        })
}

fn valid_cookie_value(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("null")
        && !trimmed.eq_ignore_ascii_case("undefined")
        && trimmed.bytes().all(|b| b >= 0x20 && b != 0x7f)
}

/// 清洗百度 Cookie 字符串：过滤空值、`null`/`undefined`、控制字符并去重（保留首次出现）。
pub fn sanitize_cookie(raw: &str) -> String {
    let mut entries = std::collections::BTreeMap::<String, String>::new();
    for part in raw.split(';') {
        let part = part.trim();
        let part = if part.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("cookie:")) {
            part[7..].trim()
        } else {
            part
        };
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let name = k.trim();
        let value = v.trim();
        if !valid_cookie_name(name) || !valid_cookie_value(value) {
            continue;
        }
        entries.entry(name.to_string()).or_insert_with(|| value.to_string());
    }
    entries
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn cookie_value<'a>(cookie: &'a str, name: &str) -> Option<&'a str> {
    cookie.split(';').find_map(|part| {
        let (k, v) = part.trim().split_once('=')?;
        if k.trim() == name {
            let val = v.trim();
            valid_cookie_value(val).then_some(val)
        } else {
            None
        }
    })
}

/// 「有凭证」的最小判定：只要含有效 `BDUSS` 即视为已登录（兼容旧版已存账号）。
pub fn has_login_cookie(cookie: &str) -> bool {
    let cleaned = sanitize_cookie(cookie);
    cookie_value(&cleaned, "BDUSS").is_some()
}

/// 「登录完成」的判定：同时具备有效 `BDUSS` + `STOKEN`（个人盘 API 必需，防保存扫码中间态 #317）。
pub fn is_complete_login_cookie(cookie: &str) -> bool {
    let cleaned = sanitize_cookie(cookie);
    cookie_value(&cleaned, "BDUSS").is_some() && cookie_value(&cleaned, "STOKEN").is_some()
}

/// 关键 Cookie 字段：保存新登录时要求 `BDUSS` + `STOKEN` 齐全（对齐 BaiduConstants.isValidCookie / #317）。
pub fn is_valid_cookie(cookie: &str) -> bool {
    is_complete_login_cookie(cookie)
}

/// 登录态 Cookie；空串 = 游客。
async fn current_cookie() -> String {
    crate::db::global().baidu_primary().map(|a| a.cookie).unwrap_or_default()
}

pub(super) async fn require_cred(cred: &str) -> crate::ApiResult<String> {
    if cred.trim().is_empty() {
        Err("请先登录百度网盘".into())
    } else {
        Ok(cred.to_string())
    }
}

/// 获取昵称（gettemplatevariable 的 username 字段）。
/// - 返回 `None` = 请求失败或登录态无效（`errno != 0`）；
/// - 返回 `Some("")` = 接口成功但服务端未返回昵称或返回 `"null"`（#317）。
async fn fetch_nickname(cookie: &str) -> Option<String> {
    let result = template_variable(cookie, r#"["username"]"#).await?;
    let name = j_str(&result, "username").trim().to_string();
    Some(if name == "null" { String::new() } else { name })
}

/// gettemplatevariable：fields URL 编码后 GET；errno!=0 返回 None。
async fn template_variable(cookie: &str, fields: &str) -> Option<Value> {
    let url = format!(
        "https://pan.baidu.com/api/gettemplatevariable?clienttype=0&app_id={APP_ID}&web=1&fields={}",
        url_encode(fields)
    );
    let client = crate::http::api_client().await;
    let resp = client
        .get(&url)
        .header("Cookie", cookie)
        .header("User-Agent", UA_WEB)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let json: Value = serde_json::from_str(&resp.text().await.ok()?).ok()?;
    if j_long(&json, "errno") != 0 {
        return None;
    }
    json.get("result").cloned()
}

/// 获取 bdstoken（gettemplatevariable，带缓存）。
async fn get_bdstoken(cookie: &str) -> Option<String> {
    if let Some(cached) = bdstoken_cache().lock().unwrap_or_else(|e| e.into_inner()).clone() {
        if !cached.is_empty() {
            return Some(cached);
        }
    }
    let result = template_variable(cookie, r#"["bdstoken"]"#).await?;
    let token = j_str(&result, "bdstoken");
    if token.trim().is_empty() {
        return None;
    }
    *bdstoken_cache().lock().unwrap_or_else(|e| e.into_inner()) = Some(token.clone());
    Some(token)
}

/// 强制刷新 bdstoken（清缓存后重新拉取）：errno=-6 重试 / 换账号清空用。
async fn refresh_bdstoken(cookie: &str) -> Option<String> {
    *bdstoken_cache().lock().unwrap_or_else(|e| e.into_inner()) = None;
    let result = template_variable(cookie, r#"["bdstoken"]"#).await?;
    let token = j_str(&result, "bdstoken");
    if token.trim().is_empty() {
        return None;
    }
    *bdstoken_cache().lock().unwrap_or_else(|e| e.into_inner()) = Some(token.clone());
    Some(token)
}

/// 清空 bdstoken 与 BaiduPCS-Rust 客户端缓存（登出/切换账号/切换引擎时调用）。
pub(crate) fn clear_session_cache() {
    *bdstoken_cache().lock().unwrap_or_else(|e| e.into_inner()) = None;
    super::baidu_pcs::clear_caches();
}

// ---------------------------------------------------------------------------
// 分享解析（BaiduApi）
// ---------------------------------------------------------------------------

/// 验证提取码：POST /share/verify，返回 randsk（URL 编码形式，直接作为 sekey 使用）。
async fn verify_share(surl: &str, pwd: &str, cookie: &str) -> crate::ApiResult<String> {
    let body = format!("pwd={}&vcode_str=&vcode=", url_encode(pwd));
    let json = execute_json(|c| {
        c.post(format!("https://pan.baidu.com/share/verify?surl={surl}"))
            .header("Cookie", cookie)
            .header("User-Agent", UA_WEB)
            .header("Referer", format!("https://pan.baidu.com/s/{surl}"))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body.clone())
    })
    .await?;
    check_errno(&json, "验证提取码失败")?;
    let randsk = j_str(&json, "randsk");
    if randsk.is_empty() {
        return Err("未返回分享密钥".into());
    }
    Ok(randsk)
}

/// 列出分享文件：GET xpan/share?method=list。
/// - 顶层 root=1，子目录 root=0（root=1 下百度忽略 dir → 子文件夹进不去）；
/// - 子目录（root=0）必须携带 BDCLND cookie（= verify 返回的 randsk），否则 errno=2；
/// - sekey 为空（公共分享）时省略 &sekey= 参数。
async fn list_share(surl: &str, sekey: &str, dir: &str, cookie: &str, page: i32) -> crate::ApiResult<BaiduShareList> {
    let is_root = dir.trim().is_empty() || dir == "/";
    let root = if is_root { "1" } else { "0" };
    let sekey_part = if sekey.trim().is_empty() {
        String::new()
    } else {
        format!("&sekey={sekey}")
    };
    let dir_param = if dir.trim().is_empty() { "/" } else { dir };
    let url = format!(
        "https://pan.baidu.com/rest/2.0/xpan/share?method=list&shorturl={surl}&page={page}&num=100&root={root}&dir={}{sekey_part}",
        url_encode(dir_param)
    );
    // 子目录(root=0)必须携带 BDCLND（= verify 的 randsk），否则 errno=2；顶层(root=1)无需
    let auth_cookie = if !sekey.trim().is_empty() && !cookie.contains("BDCLND=") {
        format!("{cookie}; BDCLND={sekey}")
    } else {
        cookie.to_string()
    };
    let json = execute_json(|c| {
        c.get(&url)
            .header("Cookie", auth_cookie.clone())
            .header("User-Agent", UA_WEB)
            .header("Referer", format!("https://pan.baidu.com/s/{surl}"))
    })
    .await?;
    let errno = j_long(&json, "errno");
    if errno != 0 {
        // 无 sekey 却失败 → 多数情况是加密分享，提示用户索取提取码。
        // errno=-6 是「未登录/身份验证失败」（游客模式下常见），单独区分。
        if sekey.trim().is_empty() {
            return Err(if errno == -6 {
                format!("该分享需要提取码，或需要登录百度网盘（errno={errno}）")
            } else {
                format!("该分享需要提取码（errno={errno}）")
            });
        }
        check_errno(&json, "获取分享文件列表失败")?;
    }
    Ok(parse_share_list(&json))
}

/// xpan/share list 响应解析（纯函数，可单测）。
/// 目录用 path 作 fid（导航传参），文件用 fs_id（转存传参）。
fn parse_share_list(json: &Value) -> BaiduShareList {
    let mut files = Vec::new();
    if let Some(arr) = json.get("list").and_then(Value::as_array) {
        for item in arr {
            let isdir = j_str(item, "isdir") == "1";
            let path = j_str(item, "path");
            let raw_fs_id = j_str(item, "fs_id");
            files.push(CloudFile {
                // 目录用 path 作 fid（导航传参），文件用 fs_id；原始 fs_id 另存 source_fid 供目录转存（#104）
                fid: if isdir { path.clone() } else { raw_fs_id.clone() },
                fname: j_str(item, "server_filename"),
                fsize: j_long(item, "size"),
                isdir,
                pdir_fid: path,
                fid_token: String::new(),
                modify_time: j_str(item, "server_mtime"),
                source_fid: raw_fs_id,
            });
        }
    }
    BaiduShareList {
        title: j_str(json, "title"),
        share_id: j_str(json, "share_id"),
        uk: j_str(json, "uk"),
        files,
    }
}

// ---------------------------------------------------------------------------
// 个人网盘 / 转存
// ---------------------------------------------------------------------------

/// 创建目录（个人网盘根目录下）。官方新建文件夹用 api/create?a=commit。
async fn create_dir(path: &str, cookie: &str) -> crate::ApiResult<bool> {
    let Some(bdstoken) = get_bdstoken(cookie).await else {
        return Ok(false);
    };
    let body = format!(
        "path={}&isdir=1&size&block_list=%5B%5D&method=post&dataType=json",
        url_encode(path)
    );
    let json = execute_json(|c| {
        c.post(format!(
            "https://pan.baidu.com/api/create?a=commit&channel=chunlei&web=1&app_id={APP_ID}&clienttype=0&bdstoken={bdstoken}"
        ))
        .header("Cookie", cookie)
        .header("User-Agent", UA_WEB)
        .header("Referer", "https://pan.baidu.com/disk/main")
        .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
        .body(body.clone())
    })
    .await?;
    Ok(j_long(&json, "errno") == 0)
}

/// 列出个人网盘目录（检查临时转存目录是否存在），返回子项 path 集合。
async fn list_dir(dir: &str, cookie: &str) -> Vec<String> {
    let url = format!(
        "https://pan.baidu.com/api/list?clienttype=0&app_id={APP_ID}&web=1&order=time&desc=1&dir={}&num=100&page=1",
        url_encode(dir)
    );
    let Ok(json) = execute_json(|c| {
        c.get(&url)
            .header("Cookie", cookie)
            .header("User-Agent", UA_WEB)
    })
    .await
    else {
        return Vec::new();
    };
    if j_long(&json, "errno") != 0 {
        return Vec::new();
    }
    json.get("list")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|item| j_str(item, "path")).collect())
        .unwrap_or_default()
}

/// 转存分享文件到指定目录（同步返回结果）：转存后的新 fs_id + 新路径。
async fn transfer(
    share_id: &str,
    uk: &str,
    sekey: &str,
    fs_id: &str,
    to_dir: &str,
    cookie: &str,
) -> crate::ApiResult<BaiduTransferResult> {
    let bdstoken = get_bdstoken(cookie)
        .await
        .ok_or("获取 bdstoken 失败，请重新登录")?;
    let url = format!(
        "https://pan.baidu.com/share/transfer?shareid={share_id}&from={uk}&channel=chunlei&sekey={sekey}&ondup=newcopy&web=1&app_id={APP_ID}&bdstoken={bdstoken}&clienttype=0"
    );
    let body = format!("fsidlist=%5B%22{fs_id}%22%5D&path={}", url_encode(to_dir));
    // verify 响应会 Set-Cookie: BDCLND=<randsk>，transfer 必须携带（缺失会 errno=2）
    let auth_cookie = if cookie.contains("BDCLND=") {
        cookie.to_string()
    } else {
        format!("{cookie}; BDCLND={sekey}")
    };
    let json = execute_json(|c| {
        c.post(&url)
            .header("Cookie", auth_cookie.clone())
            .header("User-Agent", UA_WEB)
            .header("Origin", "https://pan.baidu.com")
            .header("Referer", "https://pan.baidu.com/s/")
            .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
            .body(body.clone())
    })
    .await?;
    check_errno(&json, "转存失败")?;
    let first = json
        .pointer("/extra/list")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let Some(first) = first else {
        return Err("转存失败：未返回新文件".into());
    };
    let fs_id_new = {
        let s = j_str(first, "to_fs_id");
        if s.is_empty() {
            return Err("转存失败：未返回新文件".into());
        }
        s
    };
    let path_new = {
        let s = j_str(first, "to");
        if s.is_empty() { format!("{to_dir}/") } else { s }
    };
    Ok(BaiduTransferResult { fs_id: fs_id_new, path: path_new })
}

// ---------------------------------------------------------------------------
// 下载直链
// ---------------------------------------------------------------------------

/// 获取高速下载直链（官方 locatedownload 接口）：仅选 appall 明文直链（encrypt=0 优先）。
async fn locate_download(path: &str, cookie: &str) -> crate::ApiResult<String> {
    let time = now_secs();
    let url = format!(
        "https://d.pcs.baidu.com/rest/2.0/pcs/file?method=locatedownload&app_id={APP_ID}\
&clienttype=17&ver=4.0&ant=1&check_blue=1&es=1&esl=1&apn_id=1_-1&freeisp=0&queryfree=0&use=1&dtype=1&eck=1&ehps=1\
&err_ver=1.0&network_type=WIFI&channel=0&path={path_enc}&time={time}\
&rand=5ed606e9da222cde0474cdf70eda884b&devuid=0F1E9FC2E084472DA5A61C4CF4C759AF&cuid=0F1E9FC2E084472DA5A61C4CF4C759AF\
&deviceid=348642637967375013&psign=860a071f77c860e8cea06e4e54c518f3&version=2.2.111.34&version_app=12.24.6&vip=0",
        path_enc = url_encode(path)
    );
    let json = execute_json(|c| {
        c.post(&url)
            .header("Cookie", cookie)
            .header("User-Agent", UA_NETDISK)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body("0")
    })
    .await?;
    check_errno(&json, "获取高速下载链接失败")?;
    select_locate_url(&json).ok_or("未返回下载链接".into())
}

/// locatedownload 响应候选选择（纯函数，可单测）：
/// 优先 encrypt=0（明文，无需解密）的 https 直链（appall01/02）；
/// rank1 的 d2-ant 为 encrypt=1 加密通道（需 AES-CTR 解密且部分网络 TLS 握手失败），排除；
/// 全部为加密通道时退回第一个 https 候选，最后兜底第一个候选。
fn select_locate_url(json: &Value) -> Option<String> {
    let urls = json.get("urls")?.as_array()?;
    let candidates: Vec<&Value> = urls
        .iter()
        .filter(|u| !j_str(u, "url").trim().is_empty())
        .collect();
    // Kotlin：`it.optInt("encrypt", 1) == 0`——字段缺失默认 1（视为加密通道）
    let is_plain = |u: &Value| -> bool {
        match u.get("encrypt") {
            Some(Value::Number(_)) | Some(Value::String(_)) => j_long(u, "encrypt") == 0,
            _ => false,
        }
    };
    let best = candidates
        .iter()
        .filter(|u| is_plain(u))
        .min_by_key(|u| !j_str(u, "url").starts_with("https"))
        .copied()
        .or_else(|| candidates.iter().copied().find(|u| j_str(u, "url").starts_with("https")))
        .or_else(|| candidates.first().copied())?;
    Some(j_str(best, "url"))
}

/// 获取下载直链：filemetas（按 fs_id 取链）。
/// 注意：该 dlink（d.pcs.baidu.com）在文件被删除后立即失效，仅限文件仍存在时下载。
async fn file_metas_dlink(fs_id: &str, cookie: &str) -> crate::ApiResult<String> {
    let bdstoken = get_bdstoken(cookie)
        .await
        .ok_or("获取 bdstoken 失败，请重新登录")?;
    let fsids = url_encode(&format!("[\"{fs_id}\"]"));
    let url = format!(
        "https://pan.baidu.com/api/filemetas?dlink=1&fsids={fsids}&bdstoken={bdstoken}&clienttype=0&app_id={APP_ID}&web=1"
    );
    let json = execute_json(|c| {
        c.get(&url)
            .header("Cookie", cookie)
            .header("User-Agent", UA_WEB)
    })
    .await?;
    check_errno(&json, "获取下载链接失败")?;
    let dlink = json
        .pointer("/info/0")
        .map(|info| j_str(info, "dlink"))
        .filter(|s| !s.is_empty())
        .ok_or("未返回下载链接")?;
    Ok(dlink)
}

/// 删除个人网盘文件（转存后清理），按完整路径删除。
async fn delete_file(path: &str, cookie: &str) -> crate::ApiResult<bool> {
    let Some(bdstoken) = get_bdstoken(cookie).await else {
        return Ok(false);
    };
    let body = format!("filelist={}", url_encode(&json!([path]).to_string()));
    let json = execute_json(|c| {
        c.post(format!(
            "https://pan.baidu.com/api/filemanager?async=2&onnest=fail&opera=delete&bdstoken={bdstoken}&newVerify=1&clienttype=0&app_id={APP_ID}&web=1"
        ))
        .header("Cookie", cookie)
        .header("User-Agent", UA_WEB)
        // 纯 Cookie 会话下缺站内 Referer 会静默删除失败（#315）
        .header("Referer", "https://pan.baidu.com/disk/main")
        .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
        .body(body.clone())
    })
    .await?;
    Ok(j_long(&json, "errno") == 0)
}

// ---------------------------------------------------------------------------
// 云盘文件管理
// ---------------------------------------------------------------------------

/// 列出个人网盘目录（修复版）：pan.baidu.com + bdstoken + channel=chunlei + showempty=0；
/// errno=-6（bdstoken 失效）→ 强制 refreshBdstoken 后重试一次；其它非零 errno → 抛错。
async fn list_cloud_files(dir: &str, cookie: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let bdstoken = get_bdstoken(cookie).await;
    let (mut array, mut errno) = request_list_cloud_files(dir, cookie, bdstoken.as_deref()).await?;
    if errno == -6 {
        let fresh = refresh_bdstoken(cookie).await.or(bdstoken);
        let (array2, errno2) = request_list_cloud_files(dir, cookie, fresh.as_deref()).await?;
        array = array2;
        errno = errno2;
    }
    if errno != 0 {
        return Err(format!("百度网盘接口错误 (errno={errno})"));
    }
    Ok(array
        .iter()
        .map(|item| CloudFile {
            fid: j_str(item, "fs_id"),
            fname: j_str(item, "server_filename"),
            fsize: j_long(item, "size"),
            isdir: j_long(item, "isdir") == 1,
            pdir_fid: dir.to_string(),
            fid_token: j_str(item, "path"),
            modify_time: j_str(item, "server_mtime"),
            source_fid: String::new(),
        })
        .collect())
}

/// 构造并发送一次 list 请求（不重试不缓存）：返回 (list 数组, errno)。
async fn request_list_cloud_files(dir: &str, cookie: &str, bdstoken: Option<&str>) -> crate::ApiResult<(Vec<Value>, i64)> {
    let bdstoken_part = bdstoken
        .filter(|t| !t.trim().is_empty())
        .map(|t| format!("&bdstoken={t}"))
        .unwrap_or_default();
    let url = format!(
        "https://pan.baidu.com/api/list?clienttype=0&app_id={APP_ID}&web=1&channel=chunlei&showempty=0&order=time&desc=1&dir={}&num=100&page=1{bdstoken_part}",
        url_encode(dir)
    );
    let json = execute_json(|c| {
        c.get(&url)
            .header("Cookie", cookie)
            .header("User-Agent", UA_WEB)
            .header("Accept", "*/*")
            .header("Accept-Language", "zh-CN,zh;q=0.9")
            .header("X-Requested-With", "XMLHttpRequest")
            .header("Referer", "https://pan.baidu.com/disk/main")
    })
    .await?;
    let array = json
        .get("list")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok((array, j_long(&json, "errno")))
}

/// 重命名（filemanager opera=rename，按完整路径）。
async fn rename_file(path: &str, new_name: &str, cookie: &str) -> crate::ApiResult<bool> {
    let Some(bdstoken) = get_bdstoken(cookie).await else {
        return Ok(false);
    };
    let filelist = json!([{ "path": path, "newname": new_name }]).to_string();
    let body = format!("filelist={}", url_encode(&filelist));
    let json = execute_json(|c| {
        c.post(format!(
            "https://pan.baidu.com/api/filemanager?async=0&onnest=fail&opera=rename&bdstoken={bdstoken}&clienttype=0&app_id={APP_ID}&web=1"
        ))
        .header("Cookie", cookie)
        .header("User-Agent", UA_WEB)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Referer", "https://pan.baidu.com/disk/main")
        .body(body.clone())
    })
    .await?;
    Ok(j_long(&json, "errno") == 0)
}

/// 移动单个/多个文件（filemanager opera=move，path→dest，newname 保持原名）。
async fn move_files(paths: &[String], dest: &str, cookie: &str) -> crate::ApiResult<bool> {
    let Some(bdstoken) = get_bdstoken(cookie).await else {
        return Ok(false);
    };
    let items: Vec<String> = paths
        .iter()
        .map(|p| {
            let name = p.rsplit('/').next().unwrap_or(p);
            json!({ "path": p, "dest": dest, "newname": name }).to_string()
        })
        .collect();
    let body = format!("filelist={}", url_encode(&format!("[{}]", items.join(","))));
    let json = execute_json(|c| {
        c.post(format!(
            "https://pan.baidu.com/api/filemanager?async=2&onnest=fail&opera=move&bdstoken={bdstoken}&clienttype=0&app_id={APP_ID}&web=1"
        ))
        .header("Cookie", cookie)
        .header("User-Agent", UA_WEB)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Referer", "https://pan.baidu.com/disk/main")
        .body(body.clone())
    })
    .await?;
    Ok(j_long(&json, "errno") == 0)
}

/// 批量删除（filemanager opera=delete，按完整路径）。
async fn delete_files(paths: &[String], cookie: &str) -> crate::ApiResult<bool> {
    let Some(bdstoken) = get_bdstoken(cookie).await else {
        return Ok(false);
    };
    let body = format!("filelist={}", url_encode(&json!(paths).to_string()));
    let json = execute_json(|c| {
        c.post(format!(
            "https://pan.baidu.com/api/filemanager?async=2&onnest=fail&opera=delete&bdstoken={bdstoken}&newVerify=1&clienttype=0&app_id={APP_ID}&web=1"
        ))
        .header("Cookie", cookie)
        .header("User-Agent", UA_WEB)
        .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
        .header("Referer", "https://pan.baidu.com/disk/main")
        .body(body.clone())
    })
    .await?;
    Ok(j_long(&json, "errno") == 0)
}

/// 创建分享（share/set，按 fs_id 列表 + 有效期 period + 4 位提取码）。
/// period 是百度 API 的有效期字面值：0=永久、1=一天、7=七天、30=三十天（非 UI 中性码）。
async fn create_share_api(fs_ids: &[String], period: i32, pwd: &str, cookie: &str) -> crate::ApiResult<BaiduShareResult> {
    let bdstoken = get_bdstoken(cookie)
        .await
        .ok_or("获取 bdstoken 失败，请重新登录")?;
    let fid_list = format!("[{}]", fs_ids.join(","));
    let body = format!(
        "fid_list={}&schannel=4&channel_list=%5B%5D&period={period}&pwd={}",
        url_encode(&fid_list),
        url_encode(pwd)
    );
    let json = execute_json(|c| {
        c.post(format!(
            "https://pan.baidu.com/share/set?channel=chunlei&web=1&app_id={APP_ID}&bdstoken={bdstoken}&clienttype=0"
        ))
        .header("Cookie", cookie)
        .header("User-Agent", UA_WEB)
        .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
        .header("Referer", "https://pan.baidu.com/disk/main")
        .body(body.clone())
    })
    .await?;
    check_errno(&json, "创建分享失败")?;
    let link = {
        let l = j_str(&json, "shorturl");
        if l.is_empty() { j_str(&json, "link") } else { l }
    };
    if link.is_empty() {
        return Err("未返回分享链接".into());
    }
    Ok(BaiduShareResult {
        link,
        share_id: j_str(&json, "shareid"),
        expired_type: json.get("expiredType").and_then(Value::as_i64).map(|v| v as i32),
    })
}

/// 网盘空间详情（GET pan.baidu.com/api/quota：total / used）。
async fn get_quota(cookie: &str) -> Option<QuotaInfo> {
    let url = format!(
        "https://pan.baidu.com/api/quota?clienttype=0&app_id={APP_ID}&web=1&channel=chunlei&version={}",
        crate::db::now_millis()
    );
    let client = crate::http::api_client().await;
    let resp = client
        .get(&url)
        .header("Cookie", cookie)
        .header("User-Agent", UA_WEB)
        .header("X-Requested-With", "XMLHttpRequest")
        .header("Referer", "https://pan.baidu.com/disk/main")
        .send()
        .await
        .ok()?;
    let json: Value = serde_json::from_str(&resp.text().await.ok()?).ok()?;
    if j_long(&json, "errno") != 0 {
        return None;
    }
    Some(QuotaInfo {
        used: j_long(&json, "used"),
        total: j_long(&json, "total"),
        used_in_trash: 0,
    })
}

// ---------------------------------------------------------------------------
// 公共请求执行
// ---------------------------------------------------------------------------

/// 执行 JSON 请求（支持 errno=8888 限流自动重试）：
/// 百度网盘偶发 errno=8888（接口限流），自动重试 3 次（间隔 2 秒），重试补 Accept 头。
async fn execute_json(build: impl Fn(reqwest::Client) -> reqwest::RequestBuilder) -> crate::ApiResult<Value> {
    let client = crate::http::api_client().await;
    let mut json = do_execute_once(build(client.clone())).await?;
    if j_long(&json, "errno") == 8888 {
        for _ in 0..3 {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let retry_client = crate::http::api_client().await;
            json = do_execute_once(
                build(retry_client)
                    .header("Accept", "*/*")
                    .header("Accept-Language", "zh-CN,zh;q=0.9"),
            )
            .await?;
            if j_long(&json, "errno") != 8888 {
                break;
            }
        }
    }
    Ok(json)
}

/// 单次执行并解析 JSON（不重试，仅做基础响应校验）。
async fn do_execute_once(req: reqwest::RequestBuilder) -> crate::ApiResult<Value> {
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if body.is_empty() {
        return Err("请求失败：响应为空".into());
    }
    serde_json::from_str(&body).map_err(|_| "响应解析失败".into())
}

/// 管理接口成功判定：errno!=0 抛错（常见：-12 提取码错误 / 403 分享已失效 / 31066 文件不存在）。
fn check_errno(json: &Value, fallback: &str) -> crate::ApiResult<()> {
    let errno = j_long(json, "errno");
    if errno != 0 {
        let msg = {
            let m = j_str(json, "err_msg");
            if m.is_empty() { j_str(json, "show_msg") } else { m }
        };
        let msg = if msg.is_empty() { fallback.to_string() } else { msg };
        return Err(format!("{msg}（errno={errno}）"));
    }
    Ok(())
}

/// 根目录约定：mod 层传 "" 时映射为 "/"。
pub(super) fn map_dir(dir: &str) -> String {
    if dir.trim().is_empty() || dir == "/" { "/".to_string() } else { dir.to_string() }
}

// ---------------------------------------------------------------------------
// 冻结签名实现（默认经 BaiduPCS-Rust 防风控核心分发；设为 "yunx" 时走原版内置）
// ---------------------------------------------------------------------------

pub async fn create_session(url: &str, pwd: Option<&str>, cred: &str) -> crate::ApiResult<ShareSession> {
    if use_baidupcs_engine() {
        return super::baidu_pcs::create_session(url, pwd, cred).await;
    }
    let parsed = crate::share_link::parse_share(url).ok_or("无法识别分享链接")?;
    let surl = parsed.share_id;
    if surl.starts_with("apaas:") {
        return Err("企业版分享（/apaas/share）需使用 BaiduPCS-Rust 引擎，请在设置中切换百度网盘引擎".into());
    }
    // 公共分享（pwd 为空）不强制提取码——跳过 verify，sekey 置空，
    // listShare 将不带 sekey 直接列出（抓包实证：公共分享无需 sekey/Cookie 即 errno=0）
    let effective_pwd = pwd.filter(|p| !p.trim().is_empty()).or(parsed.pwd.as_deref());
    let sekey = match effective_pwd {
        None => String::new(),
        Some(p) => verify_share(&surl, p, cred).await?,
    };
    sekeys()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(surl.clone(), sekey.clone());
    Ok(ShareSession {
        share_id: surl,
        stoken: sekey,
        title: String::new(),
    })
}

pub async fn list_files(session: &ShareSession, dir_fid: &str, cred: &str) -> crate::ApiResult<Vec<CloudFile>> {
    if use_baidupcs_engine() {
        return super::baidu_pcs::list_files(session, dir_fid, cred).await;
    }
    let cookie = require_cred(cred).await?;
    let sekey = {
        let s = session.stoken.clone();
        if s.is_empty() {
            sekeys()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&session.share_id)
                .cloned()
                .unwrap_or_default()
        } else {
            s
        }
    };
    let mut all = Vec::new();
    let mut page = 1;
    loop {
        let result = list_share(&session.share_id, &sekey, dir_fid, &cookie, page).await?;
        let count = result.files.len();
        all.extend(result.files);
        page += 1;
        if count != 100 || page > 100 {
            // 缓存 share_id/uk（转存需要）
            share_infos()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(session.share_id.clone(), (result.share_id, result.uk));
            break;
        }
    }
    Ok(all)
}

/// 取 share_id/uk：优先用列表接口缓存的，否则先列一次根目录。
async fn require_share_info(session: &ShareSession, cookie: &str) -> crate::ApiResult<(String, String)> {
    if let Some(info) = share_infos()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&session.share_id)
        .cloned()
    {
        return Ok(info);
    }
    let sekey = {
        let s = session.stoken.clone();
        if s.is_empty() {
            sekeys()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&session.share_id)
                .cloned()
                .unwrap_or_default()
        } else {
            s
        }
    };
    let result = list_share(&session.share_id, &sekey, "/", cookie, 1).await?;
    let info = (result.share_id, result.uk);
    share_infos()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session.share_id.clone(), info.clone());
    Ok(info)
}

/// 确保「/YunX临时转存」目录存在：已存在直接复用；不存在则创建；创建失败回退根目录。
async fn ensure_temp_dir(cookie: &str) -> crate::ApiResult<String> {
    let dir = format!("/{TEMP_DIR_NAME}");
    let exists = list_dir("/", cookie).await.iter().any(|p| p == &dir);
    let ok = exists || create_dir(&dir, cookie).await?;
    Ok(if ok { dir } else { "/".to_string() })
}

async fn check_space(file: &CloudFile, cookie: &str) -> crate::ApiResult<()> {
    let required = (file.fsize > 0).then_some(file.fsize);
    crate::share_link::ensure_enough_space(required, "百度", get_quota(cookie).await)
}

/// 百度取直链：转存临时目录 → locatedownload 拿 appall 高速链 → 立即删除临时转存（失败不阻断）。
/// appall 直链 URL 自带签名、删除转存后仍有效。
pub async fn get_share_download_link(
    session: &ShareSession,
    file: &CloudFile,
    cred: &str,
) -> crate::ApiResult<DownloadLink> {
    get_share_download_link_inner(session, file, cred, false).await
}

/// 免转存取链：百度无此通道，接口默认实现回退转存取链（对齐 ShareResolveRepository 默认）。
pub async fn get_share_download_link_without_save(
    session: &ShareSession,
    file: &CloudFile,
    cred: &str,
) -> crate::ApiResult<DownloadLink> {
    get_share_download_link_inner(session, file, cred, false).await
}

/// 百度不支持游客取链（需 BDUSS 登录态）。
pub async fn get_guest_share_download_link(
    _session: &ShareSession,
    _file: &CloudFile,
) -> crate::ApiResult<DownloadLink> {
    Err("该平台未登录时无法下载，请先登录百度网盘".into())
}

async fn get_share_download_link_inner(
    session: &ShareSession,
    file: &CloudFile,
    cred: &str,
    skip_space_check: bool,
) -> crate::ApiResult<DownloadLink> {
    if use_baidupcs_engine() {
        return super::baidu_pcs::get_share_download_link(session, file, cred, skip_space_check).await;
    }
    let cookie = require_cred(cred).await?;
    // 下载路径同样要先转存（占用空间）：单文件下载在此校验；批量时由调用方整批校验后跳过
    if !skip_space_check {
        check_space(file, &cookie).await?;
    }
    let (share_id, uk) = require_share_info(session, &cookie).await?;
    let dir_path = ensure_temp_dir(&cookie).await?;
    let transferred = transfer(
        &share_id,
        &uk,
        &session.stoken,
        file.effective_source_fid(),
        &dir_path,
        &cookie,
    )
    .await?;
    // locatedownload 按转存后的完整路径取链（appall CDN 直链自带 sign/expires）
    let locate_res = locate_download(&transferred.path, &cookie).await;
    // 无论取链成功或失败都清理临时转存，防止重试在网盘堆满副本（#315）
    delete_transferred(&transferred.path, &cookie).await;
    let dlink = locate_res?;
    Ok(DownloadLink {
        fid: transferred.fs_id,
        filename: file.fname.clone(),
        download_url: dlink,
        size: file.fsize,
        ..Default::default()
    })
}

/// 删除转存文件（失败不阻断，但记脱敏告警）；转存在临时目录时，删完文件后尝试删空目录。
async fn delete_transferred(path: &str, cookie: &str) {
    match delete_file(path, cookie).await {
        Ok(true) => {}
        Ok(false) => {
            eprintln!("[yunx-core] baidu_temp_cleanup_failed: delete returned false");
        }
        Err(_) => {
            eprintln!("[yunx-core] baidu_temp_cleanup_failed: delete request error");
        }
    }
    let temp_dir = format!("/{TEMP_DIR_NAME}");
    if path.starts_with(&format!("{temp_dir}/")) {
        let _ = delete_file(&temp_dir, cookie).await;
    }
}

pub async fn transfer_file(
    session: &ShareSession,
    file: &CloudFile,
    to_dir_fid: &str,
    cred: &str,
    skip_space_check: bool,
) -> crate::ApiResult<Option<String>> {
    if use_baidupcs_engine() {
        return super::baidu_pcs::transfer_file(session, file, to_dir_fid, cred, skip_space_check).await;
    }
    let cookie = require_cred(cred).await?;
    if !skip_space_check {
        check_space(file, &cookie).await?;
    }
    let (share_id, uk) = require_share_info(session, &cookie).await?;
    let result = transfer(
        &share_id,
        &uk,
        &session.stoken,
        file.effective_source_fid(),
        to_dir_fid,
        &cookie,
    )
    .await?;
    Ok(Some(result.fs_id))
}

pub async fn cleanup_temp_dir(dir_fid: &str, cred: &str) -> crate::ApiResult<()> {
    if use_baidupcs_engine() {
        return super::baidu_pcs::cleanup_temp_dir(dir_fid, cred).await;
    }
    // YunX 原生模式取链后立即删除转存（deleteTransferred），无需事后清理
    Ok(())
}

pub async fn ensure_batch_space(sizes: &[i64], cred: &str) -> crate::ApiResult<()> {
    if use_baidupcs_engine() {
        return super::baidu_pcs::ensure_batch_space(sizes, cred).await;
    }
    crate::share_link::ensure_enough_space_for_batch(sizes, "百度", get_quota(cred).await).map(|_| ())
}

pub async fn cloud_list(dir_fid: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let cookie = require_cred(&current_cookie().await).await?;
    if use_baidupcs_engine() {
        return super::baidu_pcs::cloud_list(dir_fid, &cookie).await;
    }
    list_cloud_files(&map_dir(dir_fid), &cookie).await
}

pub async fn cloud_mkdir(dir_fid: &str, name: &str) -> crate::ApiResult<()> {
    let cookie = require_cred(&current_cookie().await).await?;
    if use_baidupcs_engine() {
        return super::baidu_pcs::cloud_mkdir(dir_fid, name, &cookie).await;
    }
    let dir = map_dir(dir_fid);
    let path = if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    };
    if create_dir(&path, &cookie).await? {
        Ok(())
    } else {
        Err("创建目录失败".into())
    }
}

pub async fn cloud_rename(file: &CloudFile, new_name: &str) -> crate::ApiResult<()> {
    let cookie = require_cred(&current_cookie().await).await?;
    if use_baidupcs_engine() {
        return super::baidu_pcs::cloud_rename(file, new_name, &cookie).await;
    }
    let path = if file.fid_token.is_empty() { file.fid.clone() } else { file.fid_token.clone() };
    if rename_file(&path, new_name, &cookie).await? {
        Ok(())
    } else {
        Err("重命名失败".into())
    }
}

pub async fn cloud_move(files: &[CloudFile], _target_fid: &str, target_path: Option<&str>) -> crate::ApiResult<()> {
    let cookie = require_cred(&current_cookie().await).await?;
    if use_baidupcs_engine() {
        return super::baidu_pcs::cloud_move(files, target_path, &cookie).await;
    }
    let paths: Vec<String> = files
        .iter()
        .map(|f| if f.fid_token.is_empty() { f.fid.clone() } else { f.fid_token.clone() })
        .collect();
    // 对齐 CloudGateway.kt:224：百度移动目标只认完整路径（targetPath ?: "/"），fid 形态不适用
    let dest = target_path.map(map_dir).unwrap_or_else(|| "/".to_string());
    if move_files(&paths, &dest, &cookie).await? {
        Ok(())
    } else {
        Err("移动失败".into())
    }
}

pub async fn cloud_delete(files: &[CloudFile]) -> crate::ApiResult<()> {
    let cookie = require_cred(&current_cookie().await).await?;
    if use_baidupcs_engine() {
        return super::baidu_pcs::cloud_delete(files, &cookie).await;
    }
    let paths: Vec<String> = files
        .iter()
        .map(|f| if f.fid_token.is_empty() { f.fid.clone() } else { f.fid_token.clone() })
        .collect();
    if delete_files(&paths, &cookie).await? {
        Ok(())
    } else {
        Err("删除失败".into())
    }
}

pub async fn cloud_quota() -> crate::ApiResult<Option<QuotaInfo>> {
    let cookie = current_cookie().await;
    if cookie.is_empty() {
        return Ok(None);
    }
    if use_baidupcs_engine() {
        return super::baidu_pcs::cloud_quota(&cookie).await;
    }
    Ok(get_quota(&cookie).await)
}

pub async fn cloud_download_link(file: &CloudFile) -> crate::ApiResult<DownloadLink> {
    let cookie = require_cred(&current_cookie().await).await?;
    if use_baidupcs_engine() {
        return super::baidu_pcs::cloud_download_link(file, &cookie).await;
    }
    let dlink = file_metas_dlink(&file.fid, &cookie).await?;
    Ok(DownloadLink {
        fid: file.fid.clone(),
        filename: String::new(),
        download_url: dlink,
        size: 0,
        ..Default::default()
    })
}

pub async fn cloud_create_share(fids: &[String], _title: &str, passcode: &str, expired_type: i32) -> crate::ApiResult<String> {
    let cookie = require_cred(&current_cookie().await).await?;
    let period = crate::share_link::share_expire::baidu_period(expired_type)?;
    if use_baidupcs_engine() {
        if let Some(link) = super::baidu_pcs::try_cloud_create_share(fids, period, passcode, &cookie).await? {
            return Ok(link);
        }
    }
    let result = create_share_api(fids, period, passcode, &cookie).await?;
    Ok(result.link)
}

// ---------------------------------------------------------------------------
// 账号
// ---------------------------------------------------------------------------

/// 当前登录 Cookie；空串 = 游客。
pub async fn credential() -> String {
    crate::db::global().baidu_primary().map(|a| a.cookie).unwrap_or_default()
}

/// 校验 Cookie 有效性，**服务端校验通过才落库**（绝不用默认昵称掩盖校验失败 #317）。
pub async fn login_cookie(credential: &str, new_account: bool) -> crate::ApiResult<bool> {
    let cleaned = sanitize_cookie(credential);
    let nickname = if use_baidupcs_engine() {
        if !has_login_cookie(&cleaned) {
            return Ok(false);
        }
        // 校验前清空 bdstoken 与 BaiduPCS 客户端缓存，避免跨账号复用导致 errno=-6
        clear_session_cache();
        match super::baidu_pcs::fetch_nickname_and_warm(&cleaned).await {
            Some(name) => name,
            None if is_complete_login_cookie(&cleaned) => match fetch_nickname(&cleaned).await {
                Some(name) => name,
                None => return Ok(false),
            },
            None => return Ok(false),
        }
    } else {
        if !is_complete_login_cookie(&cleaned) {
            return Ok(false);
        }
        clear_session_cache();
        match fetch_nickname(&cleaned).await {
            Some(name) => name,
            None => return Ok(false),
        }
    };
    let final_nickname = if nickname.trim().is_empty() {
        "百度用户".to_string()
    } else {
        nickname
    };
    let db = crate::db::global();
    let existing = db.baidu_primary();
    let (id, is_primary, remark) = resolve_account_slot(existing.as_ref(), new_account, "baidu");
    let _ = db.baidu_upsert(&QuarkAccount {
        id,
        cookie: cleaned,
        nickname: final_nickname,
        updated_at: crate::db::now_millis(),
        is_primary,
        remark,
    });
    Ok(true)
}

// ---------------------------------------------------------------------------
// 数据结构与测试
// ---------------------------------------------------------------------------

/// 百度网盘分享解析数据（xpan/share list 响应；title 字段对齐 Kotlin 模型保留）。
#[allow(dead_code)]
struct BaiduShareList {
    title: String,
    share_id: String,
    uk: String,
    files: Vec<CloudFile>,
}

/// 百度转存结果：转存后的新 fs_id + 新路径（locatedownload 用路径）。
struct BaiduTransferResult {
    fs_id: String,
    path: String,
}

/// 百度创建分享结果（share_id/expiredType 对齐 Kotlin 模型保留）。
#[allow(dead_code)]
struct BaiduShareResult {
    link: String,
    share_id: String,
    expired_type: Option<i32>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 分享列表解析_目录用path文件用fs_id() {
        let json = json!({
            "errno": 0,
            "title": "我的分享",
            "share_id": "123456",
            "uk": "654321",
            "list": [
                { "path": "/folder1", "server_filename": "folder1", "size": 0, "isdir": "1", "fs_id": "111", "server_mtime": "1700000000" },
                { "path": "/file.zip", "server_filename": "file.zip", "size": 1024, "isdir": "0", "fs_id": "222", "server_mtime": "1700000001" }
            ]
        });
        let parsed = parse_share_list(&json);
        assert_eq!(parsed.title, "我的分享");
        assert_eq!(parsed.share_id, "123456");
        assert_eq!(parsed.uk, "654321");
        assert_eq!(parsed.files.len(), 2);
        assert!(parsed.files[0].isdir);
        assert_eq!(parsed.files[0].fid, "/folder1"); // 目录用 path 作 fid
        assert_eq!(parsed.files[0].pdir_fid, "/folder1");
        assert_eq!(parsed.files[0].source_fid, "111"); // 目录保留原始 fs_id 供转存
        assert_eq!(parsed.files[0].effective_source_fid(), "111");
        assert!(!parsed.files[1].isdir);
        assert_eq!(parsed.files[1].fid, "222"); // 文件用 fs_id
        assert_eq!(parsed.files[1].source_fid, "222");
        assert_eq!(parsed.files[1].effective_source_fid(), "222");
        assert_eq!(parsed.files[1].fsize, 1024);
        assert_eq!(parsed.files[1].fname, "file.zip");
        // 空列表
        assert!(parse_share_list(&json!({"errno": 0})).files.is_empty());
    }

    #[test]
    fn locatedownload候选选择_优先明文https() {
        let json = json!({
            "urls": [
                { "url": "https://d2-ant.baidu.com/file?sign=1", "encrypt": 1 },
                { "url": "http://appall01.baidupcs.com/file?sign=2", "encrypt": 0 },
                { "url": "https://appall02.baidupcs.com/file?sign=3", "encrypt": 0 }
            ]
        });
        // encrypt=0 之中 https 优先
        assert_eq!(
            select_locate_url(&json).as_deref(),
            Some("https://appall02.baidupcs.com/file?sign=3")
        );
        // 只有加密通道时退回第一个 https 候选
        let all_enc = json!({
            "urls": [
                { "url": "http://d2-ant.baidu.com/a", "encrypt": 1 },
                { "url": "https://d2-ant.baidu.com/b", "encrypt": 1 }
            ]
        });
        assert_eq!(select_locate_url(&all_enc).as_deref(), Some("https://d2-ant.baidu.com/b"));
        // 全不是 https 时兜底第一个候选
        let no_https = json!({ "urls": [ { "url": "http://x.baidu.com/a", "encrypt": 1 } ] });
        assert_eq!(select_locate_url(&no_https).as_deref(), Some("http://x.baidu.com/a"));
        // encrypt 缺失按 1（加密通道）处理，不选中
        let missing = json!({ "urls": [ { "url": "https://plain.baidu.com/a" } ] });
        assert_eq!(select_locate_url(&missing).as_deref(), Some("https://plain.baidu.com/a")); // 兜底 https 候选
        // 无候选
        assert_eq!(select_locate_url(&json!({ "urls": [] })), None);
        assert_eq!(select_locate_url(&json!({})), None);
    }

    #[test]
    fn errno错误文案_服务端消息优先() {
        let json = json!({ "errno": -12, "err_msg": "提取码错误" });
        assert_eq!(check_errno(&json, "转存失败").unwrap_err(), "提取码错误（errno=-12）");
        let json = json!({ "errno": -6, "show_msg": "身份验证失败" });
        assert_eq!(check_errno(&json, "转存失败").unwrap_err(), "身份验证失败（errno=-6）");
        let json = json!({ "errno": 12 });
        assert_eq!(check_errno(&json, "转存失败").unwrap_err(), "转存失败（errno=12）");
        assert!(check_errno(&json!({ "errno": 0 }), "转存失败").is_ok());
        // errno 为数字字符串时也按数字读（org.json optInt 的宽容转换）
        let json = json!({ "errno": "-12", "err_msg": "提取码错误" });
        assert_eq!(check_errno(&json, "x").unwrap_err(), "提取码错误（errno=-12）");
    }

    #[test]
    fn url编码对齐java_urlencoder() {
        assert_eq!(url_encode("a b"), "a+b");
        assert_eq!(url_encode("文件/名.mp4"), "%E6%96%87%E4%BB%B6%2F%E5%90%8D.mp4");
        assert_eq!(url_encode(".*-_"), ".*-_");
        assert_eq!(url_encode("~"), "%7E"); // Java URLEncoder 会编码波浪线
        assert_eq!(url_encode("[\"123\"]"), "%5B%22123%22%5D");
    }

    #[test]
    fn 账号槽位规则() {
        // 无账号 → 平台主键 + 主账号
        let (id, primary, _) = resolve_account_slot(None, false, "baidu");
        assert_eq!(id, "baidu");
        assert!(primary);
        // 添加账号 → 新主键 + 非主账号
        let existing = QuarkAccount::new("baidu", "BDUSS=x", "老账号");
        let (id, primary, remark) = resolve_account_slot(Some(&existing), true, "baidu");
        assert_ne!(id, "baidu");
        assert!(id.starts_with("baidu-"));
        assert!(!primary);
        assert_eq!(remark, "");
        // 日常重登 → 覆盖主账号行，继承主账号标记与备注
        let mut with_remark = QuarkAccount::new("baidu2", "BDUSS=y", "二号");
        with_remark.remark = "备注".into();
        with_remark.is_primary = false;
        let (id, primary, remark) = resolve_account_slot(Some(&with_remark), false, "baidu");
        assert_eq!(id, "baidu2");
        assert!(!primary);
        assert_eq!(remark, "备注");
    }

    #[test]
    fn cookie有效性判定() {
        assert!(is_valid_cookie("BDUSS=abc; STOKEN=xyz"));
        assert!(!is_valid_cookie("BDUSS=abc"));
        assert!(!is_valid_cookie("STOKEN=xyz"));
        assert!(!is_valid_cookie("BDUSS=null; STOKEN=xyz"));
        assert!(!is_valid_cookie(""));
        assert!(has_login_cookie("BDUSS=abc"));
        assert!(!has_login_cookie("BDUSS=undefined"));
        assert!(!has_login_cookie("STOKEN=xyz"));
        assert_eq!(
            sanitize_cookie("Cookie: BDUSS=abc; STOKEN=xyz; BAD=null; DROP=a\rb"),
            "BDUSS=abc; STOKEN=xyz"
        );
        // 含多字节 CJK 字符不得在字节切片处 panic（P1-1）
        assert_eq!(
            sanitize_cookie("BDUSS=中文字; STOKEN=xyz"),
            "BDUSS=中文字; STOKEN=xyz"
        );
    }

    #[test]
    fn 根目录映射() {
        assert_eq!(map_dir(""), "/");
        assert_eq!(map_dir("/"), "/");
        assert_eq!(map_dir("/YunX临时转存"), "/YunX临时转存");
    }
}
