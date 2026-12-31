//! 蓝奏云优享版（ILanzouApi.kt（AES-128-ECB/PKCS7）+ ILanzouConstants.kt +
//! ILanzouAccountRepository.kt + ILanzouResolveRepository.kt 的 Rust 移植）。
//!
//! ⚠️ 本文件签名已冻结（cloud/mod.rs 依赖）；内部实现可自由组织。
//!
//! 认证参数 appToken + uuid 走 URL query；appToken 特殊编码（标准编码后把 %3A 还原为冒号）。
//! 个人盘接口在 `apis.ilanzou.com`，分享接口在 `apix.ilanzou.com`（两套主机）。

use serde_json::{Value, json};

use crate::share_link::{CloudFile, DownloadLink, QuotaInfo, ShareSession};

/// 蓝奏优享版网页 User-Agent。
pub const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
/// 个人盘根目录 id。
pub const ROOT_FOLDER_ID: &str = "0";

// ---------- 常量（ILanzouConstants） ----------

#[allow(dead_code)] // 对齐 Kotlin 常量表保留，供协议演进复用
const API_BASE: &str = "https://apis.ilanzou.com";
#[allow(dead_code)] // 对齐 Kotlin 常量表保留，供协议演进复用
const WEB_SITE: &str = "https://www.ilanzou.com";
const DOWNLOAD_REFERER: &str = "https://www.ilanzou.com/";
const DOWNLOAD_ORIGIN: &str = "https://www.ilanzou.com";

const DEV_TYPE: &str = "6";
const DEV_MODEL: &str = "chrome";
const DEV_VERSION: &str = "125";
/// 分享页 devModel 与网页一致（首字母大写）。
const SHARE_DEV_MODEL: &str = "Chrome";
/// 页大小固定 60。
const PAGE_SIZE: i64 = 60;

const GET_UUID: &str = "https://apis.ilanzou.com/unproved/getUuid";
const LOGIN: &str = "https://apis.ilanzou.com/unproved/login";
const ACCOUNT_MAP: &str = "https://apis.ilanzou.com/proved/user/account/map";
const FILE_LIST: &str = "https://apis.ilanzou.com/proved/record/file/list";
const FOLDER_SAVE: &str = "https://apis.ilanzou.com/proved/file/folder/save";
const FOLDER_EDIT: &str = "https://apis.ilanzou.com/proved/file/folder/edit";
const FILE_EDIT: &str = "https://apis.ilanzou.com/proved/file/edit";
const FOLDER_MOVE: &str = "https://apis.ilanzou.com/proved/file/folder/move";
const FILE_DELETE: &str = "https://apis.ilanzou.com/proved/file/delete";
const FILE_REDIRECT: &str = "https://apis.ilanzou.com/unproved/file/redirect";

/// 分享业务主机（分享页 JS config.apiBaseURL）。
#[allow(dead_code)] // 对齐 Kotlin 常量表保留，供协议演进复用
const SHARE_API_BASE: &str = "https://apix.ilanzou.com";
const SHARE_LIST: &str = "https://apix.ilanzou.com/unproved/share/list";
const SHARE_REDIRECT: &str = "https://apix.ilanzou.com/unproved/file/redirect";
const FILE_TRANSFER: &str = "https://apis.ilanzou.com/proved/file/transfer";
const FILE_TRANSFER_NUM: &str = "https://apis.ilanzou.com/proved/file/transfer/num";

/// 目录 id 前缀 d: / 文件 id 前缀 f:（ID 规范）。
const FOLDER_PREFIX: &str = "d:";
const FILE_PREFIX: &str = "f:";

/// AES 密钥（文档 §6.1）。
const AES_KEY: &[u8] = b"lanZouY-disk-app";

// ---------------------------------------------------------------------------
// 内部小工具
// ---------------------------------------------------------------------------

fn jstr(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn first_non_blank(values: &[&str]) -> String {
    values
        .iter()
        .find(|v| !v.trim().is_empty())
        .map(|v| v.trim().to_string())
        .unwrap_or_default()
}

/// appToken 特殊编码：标准 query 编码后把 %3A 还原为字面冒号。
fn encode_token(value: &str) -> String {
    urlencode(value).replace("%3A", ":")
}

fn urlencode(v: &str) -> String {
    url::form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>()
}

/// AES/ECB/PKCS5Padding → 小写十六进制（下载取链的 auth / downloadId / timestamp 参数）。
fn aes_hex(plain: &str) -> String {
    let out = crate::security::aes128_ecb_encrypt(AES_KEY, plain.as_bytes())
        .unwrap_or_default();
    out.iter().map(|b| format!("{b:02x}")).collect()
}

/// 公共请求头（Chrome 客户端提示头补全：该站 CDN/WAF 对「裸」HTTP 客户端返回空列表）。
fn apply_common_headers(builder: reqwest::RequestBuilder, json_body: bool) -> reqwest::RequestBuilder {
    let mut b = builder
        .header("User-Agent", WEB_UA)
        .header("Origin", DOWNLOAD_ORIGIN)
        .header("Referer", DOWNLOAD_REFERER)
        .header("Accept", "application/json, text/plain, */*")
        .header("Accept-Language", "zh-CN,zh;q=0.9")
        .header("sec-ch-ua", "\"Google Chrome\";v=\"131\", \"Chromium\";v=\"131\", \"Not_A Brand\";v=\"24\"")
        .header("sec-ch-ua-mobile", "?0")
        .header("sec-ch-ua-platform", "\"Windows\"")
        .header("sec-fetch-dest", "empty")
        .header("sec-fetch-mode", "cors")
        .header("sec-fetch-site", "same-site");
    if json_body {
        b = b.header("Content-Type", "application/json; charset=utf-8");
    }
    b
}

fn now_millis() -> i64 {
    crate::db::now_millis()
}

/// 登录失效标记（服务端 code -1 / -2 或 401/403）。
const LOGIN_EXPIRED: &str = "\u{1}login_expired";
/// 访问验证（409 + text/html）标记。
const ACCESS_CHALLENGE: &str = "\u{1}access_challenge";

/// 个人盘 URL 组装：公共头参数 + 业务参数（可带 appToken）。
fn build_url(path: &str, uuid: &str, app_token: Option<&str>, extra: bool, params: &[(&str, &str)]) -> String {
    build_url_at_ts(path, uuid, app_token, extra, params, aes_hex(&now_millis().to_string()))
}

fn build_url_at_ts(path: &str, uuid: &str, app_token: Option<&str>, extra: bool, params: &[(&str, &str)], timestamp: String) -> String {
    let mut parts: Vec<(String, String)> = vec![
        ("uuid".into(), uuid.to_string()),
        ("devType".into(), DEV_TYPE.into()),
        ("devCode".into(), uuid.to_string()),
        ("devModel".into(), DEV_MODEL.into()),
        ("devVersion".into(), DEV_VERSION.into()),
        ("appVersion".into(), String::new()),
        ("timestamp".into(), timestamp),
    ];
    if let Some(token) = app_token.filter(|t| !t.trim().is_empty()) {
        parts.push(("appToken".into(), token.to_string()));
    }
    if extra {
        parts.push(("extra".into(), "2".into()));
    }
    for (k, v) in params {
        parts.push((k.to_string(), v.to_string()));
    }
    let query = parts
        .iter()
        .map(|(k, v)| format!("{k}={}", encode_token(v)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{path}?{query}")
}

/// 分享 URL 组装：公共参数 + shareId + 业务参数（不带 appToken；devModel 首字母大写）。
fn share_url(path: &str, uuid: &str, share_id: &str, params: &[(&str, &str)]) -> String {
    let mut parts: Vec<(String, String)> = vec![
        ("uuid".into(), uuid.to_string()),
        ("devType".into(), DEV_TYPE.into()),
        ("devCode".into(), uuid.to_string()),
        ("devModel".into(), SHARE_DEV_MODEL.into()),
        ("devVersion".into(), DEV_VERSION.into()),
        ("appVersion".into(), String::new()),
        ("timestamp".into(), aes_hex(&now_millis().to_string())),
        ("extra".into(), "2".into()),
        ("shareId".into(), share_id.to_string()),
    ];
    for (k, v) in params {
        parts.push((k.to_string(), v.to_string()));
    }
    let query = parts
        .iter()
        .map(|(k, v)| format!("{k}={}", encode_token(v)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{path}?{query}")
}

/// 登录专用执行：code -1/-2 统一报「登录已过期」，但登录失败（如「用户账号不存在」「密码错误」）
/// 应原样透出服务端 msg；仍保留 409 访问验证重试。
async fn exec_login(request: reqwest::RequestBuilder) -> crate::ApiResult<Value> {
    let retry = request.try_clone();
    match do_exec_login(request).await {
        Ok(v) => Ok(v),
        Err(e) if e == ACCESS_CHALLENGE => {
            if let Some(r) = retry
                && let Ok(v) = do_exec_login(r).await
            {
                return Ok(v);
            }
            Err("蓝奏优享的访问验证未通过，请稍后重试".into())
        }
        Err(e) => Err(e),
    }
}

/// 执行请求并校验业务码；409 + text/html 访问验证自动重试一次。
async fn exec(request: reqwest::RequestBuilder) -> crate::ApiResult<Value> {
    let retry = request.try_clone();
    match do_exec(request).await {
        Ok(v) => Ok(v),
        Err(e) if e == ACCESS_CHALLENGE => {
            if let Some(r) = retry
                && let Ok(v) = do_exec(r).await
            {
                return Ok(v);
            }
            Err("蓝奏优享的访问验证未通过，请稍后重试或使用网页登录".into())
        }
        Err(e) => Err(e),
    }
}

async fn do_exec(request: reqwest::RequestBuilder) -> crate::ApiResult<Value> {
    let resp = request.send().await.map_err(|e| format!("蓝奏优享请求失败：{e}"))?;
    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        if status == 401 || status == 403 {
            return Err(LOGIN_EXPIRED.into());
        }
        if status == 409 && content_type.contains("text/html") {
            return Err(ACCESS_CHALLENGE.into());
        }
        return Err(format!("蓝奏优享请求失败（{status}），请检查登录信息或稍后重试"));
    }
    let json: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(_) => {
            if content_type.contains("text/html") {
                return Err(ACCESS_CHALLENGE.into());
            }
            return Err(format!("蓝奏优享请求失败（{status}），请检查登录信息或稍后重试"));
        }
    };
    check_code(&json)?;
    Ok(json)
}

async fn do_exec_login(request: reqwest::RequestBuilder) -> crate::ApiResult<Value> {
    let resp = request.send().await.map_err(|e| format!("蓝奏优享请求失败：{e}"))?;
    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        if status == 409 && content_type.contains("text/html") {
            return Err(ACCESS_CHALLENGE.into());
        }
        return Err(format!("蓝奏优享请求失败（{status}）"));
    }
    let json: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(_) => {
            if content_type.contains("text/html") {
                return Err(ACCESS_CHALLENGE.into());
            }
            return Err(format!("蓝奏优享请求失败（{status}）"));
        }
    };
    let code = json.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 200 {
        let msg = jstr(&json, "msg");
        return Err(if msg.is_empty() {
            "蓝奏优享登录失败，请检查账号密码".to_string()
        } else {
            msg
        });
    }
    Ok(json)
}

fn check_code(json: &Value) -> crate::ApiResult<()> {
    let code = json.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code == 200 {
        return Ok(());
    }
    if code == -1 || code == -2 {
        return Err(LOGIN_EXPIRED.into());
    }
    Err(format!("蓝奏优享请求失败（{code}），请检查登录信息或稍后重试"))
}

/// 分享接口执行：非 200 时用服务端 msg，不当成登录失效。
async fn exec_share(request: reqwest::RequestBuilder) -> crate::ApiResult<Value> {
    let resp = request.send().await.map_err(|e| format!("蓝奏优享分享请求失败：{e}"))?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    let json: Value = serde_json::from_str(&body)
        .map_err(|_| format!("蓝奏优享分享请求失败（{status}）"))?;
    let code = json.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 200 {
        let msg = jstr(&json, "msg");
        return Err(if msg.is_empty() {
            format!("蓝奏优享分享请求失败（{code}）")
        } else {
            msg
        });
    }
    Ok(json)
}

/// 解析列表项：fileType == 2 为目录。
fn parse_item(item: &Value) -> Option<CloudFile> {
    let file_type = item.get("fileType").and_then(Value::as_i64).unwrap_or(0);
    if file_type == 2 {
        let fid = first_non_blank(&[&jstr(item, "folderId")]);
        if fid.is_empty() || fid == "0" {
            return None;
        }
        Some(CloudFile {
            fid: format!("{FOLDER_PREFIX}{fid}"),
            fname: jstr(item, "folderName"),
            fsize: 0,
            isdir: true,
            pdir_fid: String::new(),
            fid_token: String::new(),
            modify_time: first_non_blank(&[&jstr(item, "updTime"), &jstr(item, "addTime")]),
            source_fid: String::new(),
        })
    } else {
        let fid = first_non_blank(&[&jstr(item, "fileId")]);
        if fid.is_empty() || fid == "0" {
            return None;
        }
        Some(CloudFile {
            fid: format!("{FILE_PREFIX}{fid}"),
            fname: jstr(item, "fileName"),
            fsize: item.get("fileSize").and_then(Value::as_i64).unwrap_or(0) * 1024,
            isdir: false,
            pdir_fid: String::new(),
            fid_token: String::new(),
            modify_time: first_non_blank(&[&jstr(item, "updTime"), &jstr(item, "addTime")]),
            source_fid: String::new(),
        })
    }
}

/// 设备标识（uuid）：优先复用账号里已保存的，其次请求服务端，最后进程内缓存（匿名解析也可用）。
async fn uuid() -> crate::ApiResult<String> {
    static CELL: std::sync::OnceLock<std::sync::RwLock<Option<String>>> = std::sync::OnceLock::new();
    let cell = CELL.get_or_init(|| std::sync::RwLock::new(None));
    if let Ok(guard) = cell.read()
        && let Some(v) = guard.as_ref()
    {
        return Ok(v.clone());
    }
    let existing = crate::db::global()
        .ilanzou_primary()
        .map(|a| a.uuid)
        .filter(|u| is_valid_uuid(u));
    let value = match existing {
        Some(v) => v,
        None => get_uuid().await?,
    };
    if let Ok(mut guard) = cell.write() {
        *guard = Some(value.clone());
    }
    Ok(value)
}

fn is_valid_uuid(uuid: &str) -> bool {
    // ^[A-Za-z0-9_-]{8,128}$
    let len = uuid.chars().count();
    (8..=128).contains(&len)
        && uuid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

// ---------------------------------------------------------------------------
// API 层（ILanzouApi.kt）
// ---------------------------------------------------------------------------

/// 获取设备标识（文档 §2.1）。
async fn get_uuid() -> crate::ApiResult<String> {
    let url = build_url(GET_UUID, "", None, true, &[]);
    let client = crate::http::api_client().await;
    let json = exec(apply_common_headers(client.get(&url), false)).await?;
    let uuid = jstr(&json, "uuid");
    if !is_valid_uuid(&uuid) {
        return Err("蓝奏优享未返回有效设备标识".into());
    }
    Ok(uuid)
}

/// 账号密码登录（文档 §2.2），返回 appToken。
async fn login(login_name: &str, login_pwd: &str, uuid: &str) -> crate::ApiResult<String> {
    let name = login_name.trim();
    if name.is_empty() || login_pwd.is_empty() {
        return Err("请输入蓝奏优享账号和密码".into());
    }
    if name.chars().count() > 254 {
        return Err("蓝奏优享用户名过长".into());
    }
    if login_pwd.chars().count() > 256 {
        return Err("蓝奏优享密码过长".into());
    }
    let url = build_url(LOGIN, uuid, None, true, &[]);
    let body = json!({ "loginName": name, "loginPwd": login_pwd }).to_string();
    let client = crate::http::api_client().await;
    let json = exec_login(apply_common_headers(client.post(&url), true).body(body)).await?;
    let token = jstr(json.get("data").unwrap_or(&Value::Null), "appToken");
    if token.chars().count() < 16 || !token.chars().all(|c| c.is_ascii_alphanumeric() || "._~+/=:!%&?-".contains(c)) {
        return Err("蓝奏优享未返回登录凭据，请稍后重试".into());
    }
    Ok(token)
}

/// 账号信息（文档 §2.3）。
async fn fetch_account_info(app_token: &str, uuid: &str) -> Option<(String, String, String)> {
    let url = build_url(ACCOUNT_MAP, uuid, Some(app_token), true, &[]);
    let client = crate::http::api_client().await;
    let json = exec(apply_common_headers(client.get(&url), false)).await.ok()?;
    let map = json.get("map")?;
    let user_id = jstr(map, "userId");
    if user_id.is_empty() {
        return None;
    }
    let nickname = first_non_blank(&[&jstr(map, "nickName"), &jstr(map, "nickname"), &jstr(map, "account")]);
    let nickname = if nickname.is_empty() { "蓝奏优享用户".to_string() } else { nickname };
    Some((user_id, jstr(map, "account"), nickname))
}

/// 容量信息（文档 §2.3）：服务端单位为 KiB，换算成字节。
async fn fetch_quota(app_token: &str, uuid: &str) -> Option<QuotaInfo> {
    let url = build_url(ACCOUNT_MAP, uuid, Some(app_token), true, &[]);
    let client = crate::http::api_client().await;
    let json = exec(apply_common_headers(client.get(&url), false)).await.ok()?;
    let map = json.get("map")?;
    let used = map.get("usedSize").and_then(Value::as_i64).unwrap_or(0) * 1024;
    let total = (map.get("totalSize").and_then(Value::as_i64).unwrap_or(0)
        + map.get("vipSize").and_then(Value::as_i64).unwrap_or(0)
        + map.get("rewardSize").and_then(Value::as_i64).unwrap_or(0))
        * 1024;
    Some(QuotaInfo {
        used,
        total,
        used_in_trash: 0,
    })
}

/// 文件列表（文档 §3.1）：自动翻页，合并文件夹与文件。
async fn list_files_api(app_token: &str, uuid: &str, folder_id: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let mut all = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut page: i64 = 1;
    while page <= 1000 {
        let params = [
            ("offset", page.to_string()),
            ("limit", PAGE_SIZE.to_string()),
            ("folderId", folder_id.to_string()),
            ("type", "0".to_string()),
        ];
        let params_ref: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let url = build_url(FILE_LIST, uuid, Some(app_token), true, &params_ref);
        let client = crate::http::api_client().await;
        let json = exec(apply_common_headers(client.get(&url), false)).await.map_err(|e| if e == LOGIN_EXPIRED { "蓝奏优享登录已过期，请重新登录".to_string() } else { e })?;
        let Some(list) = json.get("list").and_then(Value::as_array) else { break };
        if list.is_empty() {
            break;
        }
        let mut added = 0;
        for item in list {
            if let Some(file) = parse_item(item)
                && seen.insert(file.fid.clone())
            {
                all.push(file);
                added += 1;
            }
        }
        if added == 0 {
            return Err("蓝奏优享分页重复或不完整，请重新打开目录".into());
        }
        let total_page = json.get("totalPage").and_then(Value::as_i64).unwrap_or(0);
        if total_page > 0 && page >= total_page {
            break;
        }
        if total_page <= 0 && (list.len() as i64) < PAGE_SIZE {
            break;
        }
        page += 1;
    }
    Ok(all)
}

/// 新建目录（文档 §3.2）。
async fn create_dir(app_token: &str, uuid: &str, parent_id: &str, name: &str) -> crate::ApiResult<String> {
    let url = build_url(FOLDER_SAVE, uuid, Some(app_token), true, &[]);
    let body = json!({
        "folderDesc": "",
        "folderId": if parent_id.trim().is_empty() { ROOT_FOLDER_ID } else { parent_id },
        "folderName": name,
    })
    .to_string();
    let client = crate::http::api_client().await;
    let json = exec(apply_common_headers(client.post(&url), true).body(body)).await?;
    let first = json
        .get("list")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first().cloned())
        .unwrap_or(Value::Null);
    let id = first_non_blank(&[&jstr(&first, "id")]);
    let id = if id.is_empty() {
        let n = first.get("id").and_then(Value::as_i64).unwrap_or(0);
        n.to_string()
    } else {
        id
    };
    if id.is_empty() || id == "0" {
        return Err("蓝奏优享未返回新文件夹信息，请刷新确认".into());
    }
    Ok(id)
}

/// 目录重命名（文档 §3.3）。
async fn rename_folder(app_token: &str, uuid: &str, folder_id: &str, new_name: &str) -> crate::ApiResult<()> {
    let url = build_url(FOLDER_EDIT, uuid, Some(app_token), true, &[]);
    let body = json!({ "folderDesc": "", "folderId": folder_id, "folderName": new_name }).to_string();
    let client = crate::http::api_client().await;
    exec(apply_common_headers(client.post(&url), true).body(body)).await?;
    Ok(())
}

/// 文件重命名（文档 §3.3）。
async fn rename_file(app_token: &str, uuid: &str, file_id: &str, new_name: &str) -> crate::ApiResult<()> {
    let url = build_url(FILE_EDIT, uuid, Some(app_token), true, &[]);
    let body = json!({ "fileDesc": "", "fileId": file_id, "fileName": new_name }).to_string();
    let client = crate::http::api_client().await;
    exec(apply_common_headers(client.post(&url), true).body(body)).await?;
    Ok(())
}

/// 移动（文档 §3.4）：folderIds / fileIds 逗号连接。
async fn move_entries(
    app_token: &str,
    uuid: &str,
    folder_ids: &[String],
    file_ids: &[String],
    target_id: &str,
) -> crate::ApiResult<()> {
    let url = build_url(FOLDER_MOVE, uuid, Some(app_token), true, &[]);
    let body = json!({
        "folderIds": folder_ids.join(","),
        "fileIds": file_ids.join(","),
        "targetId": if target_id.trim().is_empty() { ROOT_FOLDER_ID } else { target_id },
    })
    .to_string();
    let client = crate::http::api_client().await;
    exec(apply_common_headers(client.post(&url), true).body(body)).await?;
    Ok(())
}

/// 删除（文档 §3.5）。
async fn delete_entries(app_token: &str, uuid: &str, folder_ids: &[String], file_ids: &[String]) -> crate::ApiResult<()> {
    let url = build_url(FILE_DELETE, uuid, Some(app_token), true, &[]);
    let body = json!({
        "folderIds": folder_ids.join(","),
        "fileIds": file_ids.join(","),
        "status": 0,
    })
    .to_string();
    let client = crate::http::api_client().await;
    exec(apply_common_headers(client.post(&url), true).body(body)).await?;
    Ok(())
}

/// 判断响应是否发生了重定向：原始 URL 与 `resp.url()` 按解析后的组件比较
/// （reqwest 会规范化 percent-编码/空路径，不能直接比字符串）。
fn redirected_from(original: &str, final_url: &reqwest::Url) -> bool {
    match reqwest::Url::parse(original) {
        Ok(parsed) => parsed != *final_url,
        Err(_) => true,
    }
}

/// 获取下载地址：302 Location 或 JSON url / data.url；大小未知（0，交给下载引擎探测）。
/// Rust 版 302 处理：api_client 自动跟随重定向，`resp.url()` 与原始 URL 不同即视为发生 302，
/// 直接取最终地址（等价于 Kotlin 读取 Location 后按基址解析）。
async fn get_download_link(app_token: &str, uuid: &str, file_id: &str, user_id: &str) -> crate::ApiResult<DownloadLink> {
    let ts = now_millis();
    let enc_ts = aes_hex(&ts.to_string());
    // downloadId = AES('<fileId>|<userId>')，auth = AES('<fileId>|<毫秒时间戳>')，timestamp 与 auth 共用同一 ts
    let params = [
        ("enable", "1".to_string()),
        ("downloadId", aes_hex(&format!("{file_id}|{user_id}"))),
        ("auth", aes_hex(&format!("{file_id}|{ts}"))),
        ("timestamp", enc_ts.clone()),
    ];
    let params_ref: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
    // 该接口不带 extra=2
    let url = build_url_at_ts(FILE_REDIRECT, uuid, Some(app_token), false, &params_ref, enc_ts);
    let client = crate::http::api_client().await;
    let resp = apply_common_headers(client.get(&url), false)
        .send()
        .await
        .map_err(|e| format!("蓝奏优享请求失败：{e}"))?;
    if redirected_from(&url, resp.url()) {
        return Ok(DownloadLink {
            fid: format!("{FILE_PREFIX}{file_id}"),
            filename: String::new(),
            download_url: resp.url().to_string(),
            size: 0,
            ..Default::default()
        });
    }
    let body = resp.text().await.unwrap_or_default();
    let json: Value = serde_json::from_str(&body).map_err(|_| "蓝奏优享未返回下载地址".to_string())?;
    check_code(&json).map_err(|e| if e == LOGIN_EXPIRED { "蓝奏优享登录已过期，请重新登录".to_string() } else { e })?;
    let link = first_non_blank(&[
        &jstr(&json, "url"),
        &jstr(json.get("data").unwrap_or(&Value::Null), "url"),
    ]);
    if link.is_empty() {
        return Err("蓝奏优享未返回下载地址，请检查文件权限".into());
    }
    Ok(DownloadLink {
        fid: format!("{FILE_PREFIX}{file_id}"),
        filename: String::new(),
        download_url: link,
        size: 0,
        ..Default::default()
    })
}

// ---------- 分享 ----------

/// 分享文件列表（匿名可用）：folderId 为空时返回分享根条目；自动翻页（页大小 60）。
async fn share_list(share_id: &str, folder_id: Option<&str>, uuid: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let mut all = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut page: i64 = 1;
    while page <= 1000 {
        let mut params: Vec<(&str, String)> = Vec::new();
        if let Some(folder) = folder_id.filter(|f| !f.trim().is_empty()) {
            params.push(("folderId", folder.to_string()));
        }
        params.push(("offset", page.to_string()));
        params.push(("limit", PAGE_SIZE.to_string()));
        let params_ref: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let url = share_url(SHARE_LIST, uuid, share_id, &params_ref);
        let client = crate::http::api_client().await;
        let json = exec_share(apply_common_headers(client.get(&url), false)).await?;
        let Some(list) = json.get("list").and_then(Value::as_array) else { break };
        if list.is_empty() {
            break;
        }
        let mut added = 0;
        for item in list {
            if let Some(file) = parse_item(item)
                && seen.insert(file.fid.clone())
            {
                all.push(file);
                added += 1;
            }
        }
        if added == 0 {
            break;
        }
        let total_page = json.get("totalPage").and_then(Value::as_i64).unwrap_or(0);
        if total_page > 0 && page >= total_page {
            break;
        }
        if total_page <= 0 && (list.len() as i64) < PAGE_SIZE {
            break;
        }
        page += 1;
    }
    Ok(all)
}

/// 分享文件下载取链（匿名可用）：302 Location 或 JSON url。
async fn share_download(share_id: &str, file_id: &str, user_id: &str, uuid: &str) -> crate::ApiResult<DownloadLink> {
    let ts = now_millis();
    let query = [
        ("downloadId", aes_hex(&format!("{file_id}|{user_id}"))),
        ("enable", "1".to_string()),
        ("devType", DEV_TYPE.to_string()),
        ("uuid", uuid.to_string()),
        ("timestamp", aes_hex(&ts.to_string())),
        ("auth", aes_hex(&format!("{file_id}|{ts}"))),
        ("shareId", share_id.to_string()),
    ];
    let query = query
        .iter()
        .map(|(k, v)| format!("{k}={}", encode_token(v)))
        .collect::<Vec<_>>()
        .join("&");
    let url = format!("{SHARE_REDIRECT}?{query}");
    let client = crate::http::api_client().await;
    let resp = apply_common_headers(client.get(&url), false)
        .send()
        .await
        .map_err(|e| format!("蓝奏优享分享请求失败：{e}"))?;
    if redirected_from(&url, resp.url()) {
        return Ok(DownloadLink {
            fid: format!("{FILE_PREFIX}{file_id}"),
            filename: String::new(),
            download_url: resp.url().to_string(),
            size: 0,
            ..Default::default()
        });
    }
    let body = resp.text().await.unwrap_or_default();
    let json: Value = serde_json::from_str(&body).map_err(|_| "蓝奏优享未返回下载地址".to_string())?;
    let link = first_non_blank(&[
        &jstr(&json, "url"),
        &jstr(json.get("data").unwrap_or(&Value::Null), "url"),
    ]);
    if link.is_empty() {
        let msg = jstr(&json, "msg");
        return Err(if msg.is_empty() {
            "蓝奏优享未返回下载地址，请检查文件权限".to_string()
        } else {
            msg
        });
    }
    Ok(DownloadLink {
        fid: format!("{FILE_PREFIX}{file_id}"),
        filename: String::new(),
        download_url: link,
        size: 0,
        ..Default::default()
    })
}

/// 分享转存（需登录）：返回 transferKey（可能为空，表示已同步完成）。
async fn transfer_share(
    app_token: &str,
    uuid: &str,
    share_id: &str,
    file_ids: &[String],
    folder_ids: &[String],
    target_folder_id: &str,
) -> crate::ApiResult<String> {
    let url = build_url(FILE_TRANSFER, uuid, Some(app_token), true, &[]);
    let body = json!({
        "targetFileId": file_ids.join(","),
        "targetFolderId": folder_ids.join(","),
        "folderId": if target_folder_id.trim().is_empty() { ROOT_FOLDER_ID } else { target_folder_id },
        "shareId": share_id,
    })
    .to_string();
    let client = crate::http::api_client().await;
    let json = exec(apply_common_headers(client.post(&url), true).body(body)).await?;
    Ok(first_non_blank(&[
        &jstr(json.get("data").unwrap_or(&Value::Null), "transferKey"),
        &jstr(json.get("map").unwrap_or(&Value::Null), "transferKey"),
        &jstr(&json, "transferKey"),
        &jstr(&json, "data"),
    ]))
}

/// 分享转存进度：map.num == 1 表示完成。
async fn transfer_count(app_token: &str, uuid: &str, transfer_key: &str) -> i64 {
    let url = build_url(FILE_TRANSFER_NUM, uuid, Some(app_token), true, &[("transferKey", transfer_key)]);
    let client = crate::http::api_client().await;
    let Ok(json) = exec(apply_common_headers(client.get(&url), false)).await else {
        return 0;
    };
    json.get("map")
        .and_then(|m| m.get("num"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// 分享解析（ILanzouResolveRepository.kt）
// ---------------------------------------------------------------------------

pub async fn create_session(url: &str, pwd: Option<&str>, cred: &str) -> crate::ApiResult<ShareSession> {
    let _ = (pwd, cred);
    // 该平台没有独立的「分享兑换 token」步骤，stoken 直接复用 shareId
    let share_id = crate::share_link::parse_share(url)
        .map(|p| p.share_id)
        .filter(|s| !s.is_empty())
        .ok_or("无法识别蓝奏云优享版分享链接")?;
    Ok(ShareSession {
        share_id: share_id.clone(),
        stoken: share_id,
        title: "蓝奏云优享版分享".into(),
    })
}

pub async fn list_files(session: &ShareSession, dir_fid: &str, cred: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let _ = cred;
    share_list(&session.stoken, folder_id_of(dir_fid).as_deref(), &uuid().await?).await
}

pub async fn get_share_download_link(session: &ShareSession, file: &CloudFile, cred: &str) -> crate::ApiResult<DownloadLink> {
    if file.isdir {
        return Err("文件夹无法直接下载".into());
    }
    let file_id = file.fid.strip_prefix(FILE_PREFIX).unwrap_or(&file.fid);
    // downloadId = AES('<fileId>|<userId>')：登录则用当前账号 userId
    let user_id = crate::db::global()
        .ilanzou_primary()
        .map(|a| a.user_id)
        .unwrap_or_default();
    let _ = cred;
    share_download(&session.stoken, file_id, &user_id, &uuid().await?).await
}

pub async fn get_share_download_link_without_save(session: &ShareSession, file: &CloudFile, cred: &str) -> crate::ApiResult<DownloadLink> {
    // 优享版分享免转存直接取链
    get_share_download_link(session, file, cred).await
}

pub async fn get_guest_share_download_link(session: &ShareSession, file: &CloudFile) -> crate::ApiResult<DownloadLink> {
    if file.isdir {
        return Err("文件夹无法直接下载".into());
    }
    let file_id = file.fid.strip_prefix(FILE_PREFIX).unwrap_or(&file.fid);
    share_download(&session.stoken, file_id, "", &uuid().await?).await
}

pub async fn transfer_file(
    session: &ShareSession,
    file: &CloudFile,
    to_dir_fid: &str,
    cred: &str,
    skip_space_check: bool,
) -> crate::ApiResult<Option<String>> {
    let _ = skip_space_check;
    let app_token = if !cred.trim().is_empty() {
        cred.to_string()
    } else {
        crate::db::global()
            .ilanzou_primary()
            .map(|a| a.app_token)
            .filter(|t| !t.is_empty())
            .ok_or("请先登录蓝奏云优享版")?
    };
    let target = if to_dir_fid.trim().is_empty() { ROOT_FOLDER_ID } else { to_dir_fid };
    let file_id = file.fid.strip_prefix(FILE_PREFIX).unwrap_or(&file.fid);
    let folder_id = file.fid.strip_prefix(FOLDER_PREFIX).unwrap_or(&file.fid);
    let (file_ids, folder_ids): (Vec<String>, Vec<String>) = if file.isdir {
        (Vec::new(), vec![folder_id.to_string()])
    } else {
        (vec![file_id.to_string()], Vec::new())
    };
    let dev_uuid = uuid().await?;
    let key = transfer_share(&app_token, &dev_uuid, &session.stoken, &file_ids, &folder_ids, target).await?;
    // 返回非空 transferKey 表示异步转存，轮询到 map.num == 1 视为完成（最多 15 秒）
    if !key.is_empty() {
        let mut done = false;
        for _ in 0..30 {
            if done {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            if transfer_count(&app_token, &dev_uuid, &key).await == 1 {
                done = true;
            }
        }
        if !done {
            return Err("蓝奏优享仍在处理转存，请稍后刷新列表".into());
        }
    }
    Ok(Some(target.to_string()))
}

pub async fn cleanup_temp_dir(dir_fid: &str, cred: &str) -> crate::ApiResult<()> {
    let _ = (dir_fid, cred);
    Ok(())
}

pub async fn ensure_batch_space(sizes: &[i64], cred: &str) -> crate::ApiResult<()> {
    let _ = sizes;
    let _ = cred;
    Ok(())
}

/// 目录 id 归一化：空 / "0" / 带 d: 前缀都转成分享接口需要的数字 id（根目录返回 None）。
fn folder_id_of(dir_fid: &str) -> Option<String> {
    if dir_fid.trim().is_empty() {
        return None;
    }
    if let Some(rest) = dir_fid.strip_prefix(FOLDER_PREFIX) {
        return (!rest.is_empty()).then(|| rest.to_string());
    }
    if dir_fid == ROOT_FOLDER_ID {
        return None;
    }
    Some(dir_fid.to_string())
}

// ---------------------------------------------------------------------------
// 云盘文件操作（CloudGateway 的优享版分支）
// ---------------------------------------------------------------------------

async fn require_login() -> crate::ApiResult<(String, String)> {
    let acc = crate::db::global()
        .ilanzou_primary()
        .filter(|a| !a.app_token.trim().is_empty())
        .ok_or_else(|| "未登录蓝奏云优享版".to_string())?;
    Ok((acc.app_token, acc.uuid))
}

pub async fn cloud_list(dir_fid: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let (token, uuid) = require_login().await?;
    list_files_api(&token, &uuid, dir_fid).await
}

pub async fn cloud_mkdir(dir_fid: &str, name: &str) -> crate::ApiResult<()> {
    let (token, uuid) = require_login().await?;
    create_dir(&token, &uuid, dir_fid, name).await?;
    Ok(())
}

pub async fn cloud_rename(file: &CloudFile, new_name: &str) -> crate::ApiResult<()> {
    let (token, uuid) = require_login().await?;
    let id = file.fid.strip_prefix(FOLDER_PREFIX).unwrap_or(&file.fid);
    let id = id.strip_prefix(FILE_PREFIX).unwrap_or(id);
    if file.isdir {
        rename_folder(&token, &uuid, id, new_name).await
    } else {
        rename_file(&token, &uuid, id, new_name).await
    }
}

pub async fn cloud_move(files: &[CloudFile], target_fid: &str, target_path: Option<&str>) -> crate::ApiResult<()> {
    let _ = target_path;
    let (token, uuid) = require_login().await?;
    let folder_ids: Vec<String> = files
        .iter()
        .filter(|f| f.isdir)
        .map(|f| f.fid.strip_prefix(FOLDER_PREFIX).unwrap_or(&f.fid).to_string())
        .collect();
    let file_ids: Vec<String> = files
        .iter()
        .filter(|f| !f.isdir)
        .map(|f| f.fid.strip_prefix(FILE_PREFIX).unwrap_or(&f.fid).to_string())
        .collect();
    move_entries(&token, &uuid, &folder_ids, &file_ids, target_fid).await
}

pub async fn cloud_delete(files: &[CloudFile]) -> crate::ApiResult<()> {
    let (token, uuid) = require_login().await?;
    let folder_ids: Vec<String> = files
        .iter()
        .filter(|f| f.isdir)
        .map(|f| f.fid.strip_prefix(FOLDER_PREFIX).unwrap_or(&f.fid).to_string())
        .collect();
    let file_ids: Vec<String> = files
        .iter()
        .filter(|f| !f.isdir)
        .map(|f| f.fid.strip_prefix(FILE_PREFIX).unwrap_or(&f.fid).to_string())
        .collect();
    delete_entries(&token, &uuid, &folder_ids, &file_ids).await
}

pub async fn cloud_quota() -> crate::ApiResult<Option<QuotaInfo>> {
    let (token, uuid) = require_login().await?;
    Ok(fetch_quota(&token, &uuid).await)
}

pub async fn cloud_download_link(file: &CloudFile) -> crate::ApiResult<DownloadLink> {
    let Some(acc) = crate::db::global().ilanzou_primary() else {
        return Err("取直链失败（未登录蓝奏云优享版）".into());
    };
    // 对齐 Kotlin CloudGateway：直接传 file.fid（可能带 f: 前缀，上游即如此）
    get_download_link(&acc.app_token, &acc.uuid, &file.fid, &acc.user_id).await
}

pub async fn cloud_create_share(fids: &[String], title: &str, passcode: &str, expired_type: i32) -> crate::ApiResult<String> {
    let _ = (fids, title, passcode, expired_type);
    Err("该平台暂不支持创建分享".into())
}

// ---------------------------------------------------------------------------
// 账号
// ---------------------------------------------------------------------------

/// 当前 appToken；空串 = 游客。
pub async fn credential() -> String {
    crate::db::global().ilanzou_primary().map(|a| a.app_token).unwrap_or_default()
}

pub async fn login_password(account: &str, password: &str) -> crate::ApiResult<()> {
    // 设备标识 uuid 首次获取后持久化；同时保存 password，供 appToken 失效后自动重新登录
    let existing = crate::db::global().ilanzou_primary();
    let dev_uuid = match existing.as_ref().map(|a| a.uuid.clone()).filter(|u| is_valid_uuid(u)) {
        Some(u) => u,
        None => get_uuid().await?,
    };
    let token = login(account, password, &dev_uuid).await?;
    let info = fetch_account_info(&token, &dev_uuid).await;
    let (user_id, _account, nickname) = info.unwrap_or_default();
    // resolveAccountSlot：无账号 → 平台常量主键 + 主账号；重登 → 覆盖主账号行并继承标记/备注
    let (slot_id, is_primary, remark) = match &existing {
        None => ("ilanzou".to_string(), true, String::new()),
        Some(a) => (a.id.clone(), a.is_primary, a.remark.clone()),
    };
    let entity = crate::db::ILanzouAccount {
        id: slot_id,
        app_token: token,
        uuid: dev_uuid,
        account: account.trim().to_string(),
        password: password.to_string(),
        user_id,
        nickname: if nickname.is_empty() { account.trim().to_string() } else { nickname },
        updated_at: now_millis(),
        is_primary,
        remark,
    };
    crate::db::global()
        .ilanzou_upsert(&entity)
        .map_err(|e| format!("登录态保存失败：{e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes_ecb_roundtrip() {
        // 密钥即常量 lanZouY-disk-app（16 字节）
        assert_eq!(AES_KEY.len(), 16);
        let plain = "12345|1734567890123";
        let hex = aes_hex(plain);
        // 17 字节明文 → PKCS7 补 15 字节到 32 → hex 长度 64
        assert_eq!(hex.len(), 64);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
        // 解密还原（AES-128-ECB + PKCS7）
        let bytes = crate::security::aes128_ecb_decrypt(AES_KEY, &{
            let mut v = Vec::new();
            for i in (0..hex.len()).step_by(2) {
                v.push(u8::from_str_radix(&hex[i..i + 2], 16).unwrap());
            }
            v
        })
        .unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), plain);
        // 恰好 16 字节：PKCS7 追加整块填充 → 32 字节
        assert_eq!(aes_hex("abcdefghijklmnop").len(), 64);
        // 不同输入不同密文
        assert_ne!(aes_hex("a"), aes_hex("b"));
    }

    #[test]
    fn url_building() {
        // appToken 特殊编码：%3A 还原为冒号
        assert_eq!(encode_token("a:b"), "a:b");
        assert_eq!(encode_token("a b"), "a+b");
        // 个人盘 URL 组装（timestamp 固定便于断言）
        let url = build_url_at_ts("https://apis.ilanzou.com/x", "uuid-1", Some("tok:en"), true, &[("p", "v")], "deadbeef".into());
        assert_eq!(
            url,
            "https://apis.ilanzou.com/x?uuid=uuid-1&devType=6&devCode=uuid-1&devModel=chrome&devVersion=125&appVersion=&timestamp=deadbeef&appToken=tok:en&extra=2&p=v"
        );
        // 无 token、无 extra
        let url = build_url_at_ts("https://apis.ilanzou.com/y", "u2", None, false, &[], "ts".into());
        assert_eq!(url, "https://apis.ilanzou.com/y?uuid=u2&devType=6&devCode=u2&devModel=chrome&devVersion=125&appVersion=&timestamp=ts");
        // 分享 URL：devModel 首字母大写、带 shareId
        let url = share_url("https://apix.ilanzou.com/z", "u3", "sh1", &[]);
        assert!(url.contains("devModel=Chrome"));
        assert!(url.contains("shareId=sh1"));
        assert!(url.contains("extra=2"));
    }

    #[test]
    fn folder_id_normalization() {
        assert_eq!(folder_id_of(""), None);
        assert_eq!(folder_id_of("0"), None);
        assert_eq!(folder_id_of("d:123"), Some("123".to_string()));
        assert_eq!(folder_id_of("123"), Some("123".to_string()));
    }

    #[test]
    fn parse_item_prefixes() {
        let dir = parse_item(&serde_json::json!({ "fileType": 2, "folderId": "77", "folderName": "dir" })).unwrap();
        assert!(dir.isdir);
        assert_eq!(dir.fid, "d:77");
        assert_eq!(dir.fname, "dir");
        let file = parse_item(&serde_json::json!({ "fileType": 1, "fileId": "88", "fileName": "a.zip", "fileSize": 2 })).unwrap();
        assert!(!file.isdir);
        assert_eq!(file.fid, "f:88");
        // fileSize 单位 KiB → 字节
        assert_eq!(file.fsize, 2048);
        // id 为 0 的条目丢弃
        assert!(parse_item(&serde_json::json!({ "fileType": 2, "folderId": "0" })).is_none());
        assert!(parse_item(&serde_json::json!({ "fileType": 1, "fileId": 0 })).is_none());
    }

    #[test]
    fn uuid_validation() {
        assert!(is_valid_uuid("abc123_-XYZ"));
        assert!(!is_valid_uuid("short"));
        assert!(!is_valid_uuid(""));
        assert!(!is_valid_uuid(&"x".repeat(129)));
    }
}
