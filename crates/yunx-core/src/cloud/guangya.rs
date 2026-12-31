//! 光鸭云盘（GuangYaApi.kt + GuangYaConstants.kt + GuangYaAccountRepository.kt +
//! GuangYaResolveRepository.kt 的 Rust 移植）。
//!
//! ⚠️ 本文件签名已冻结（cloud/mod.rs 依赖）；内部实现可自由组织。
//!
//! 光鸭分两套域名：业务 API（api.guangyapan.com）与账号 API（account.guangyapan.com）。
//! 业务请求带 did/dt/traceparent 头；账号请求带一整套 X-Device-* 头。
//! 分享下载业务码 207 = 分享者未开启免登录下载：已登录需「转存到临时目录 → 从个人盘取链」。

use std::sync::OnceLock;
use std::sync::RwLock;

use serde_json::{Value, json};

use crate::share_link::{CloudFile, DownloadLink, QuotaInfo, ShareSession};

/// 光鸭网页 User-Agent。
pub const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
/// 个人盘 / 分享根目录 id（空串）。
pub const ROOT_PARENT_ID: &str = "";

// ---------- 常量（GuangYaConstants） ----------

const CLIENT_ID: &str = "aMe-8VSlkrbQXpUR";
#[allow(dead_code)] // 对齐 Kotlin 常量表保留，供协议演进复用
const API_BASE: &str = "https://api.guangyapan.com";
#[allow(dead_code)] // 对齐 Kotlin 常量表保留，供协议演进复用
const ACCOUNT_BASE: &str = "https://account.guangyapan.com";
const WEB_SITE: &str = "https://www.guangyapan.com";
const DOWNLOAD_REFERER: &str = "https://www.guangyapan.com/";

const AUTH_TOKEN: &str = "https://account.guangyapan.com/v1/auth/token";
const USER_ME: &str = "https://account.guangyapan.com/v1/user/me";
const CAPTCHA_INIT: &str = "https://account.guangyapan.com/v1/shield/captcha/init";
const SIGNIN: &str = "https://account.guangyapan.com/v1/auth/signin";

const GET_ASSETS: &str = "https://api.guangyapan.com/assets/v1/get_assets";
const SHARE_SUMMARY: &str = "https://api.guangyapan.com/userres/v1/get_share_summary";
const SHARE_ACCESS_TOKEN: &str = "https://api.guangyapan.com/userres/v1/get_share_access_token";
const SHARE_FILES: &str = "https://api.guangyapan.com/userres/v1/get_share_page_files_list";
const SHARE_DOWNLOAD: &str = "https://api.guangyapan.com/userres/v1/get_share_download_url";
const RESTORE_SHARE: &str = "https://api.guangyapan.com/userres/v1/restore_share";
const SHARE_FILE: &str = "https://api.guangyapan.com/userres/v1/share_file";
const FILE_LIST: &str = "https://api.guangyapan.com/userres/v1/file/get_file_list";
const CREATE_DIR: &str = "https://api.guangyapan.com/userres/v1/file/create_dir";
const RENAME: &str = "https://api.guangyapan.com/userres/v1/file/rename";
const MOVE_FILE: &str = "https://api.guangyapan.com/userres/v1/file/move_file";
const DELETE_FILE: &str = "https://api.guangyapan.com/userres/v1/file/delete_file";
const RES_DOWNLOAD: &str = "https://api.guangyapan.com/userres/v1/get_res_download_url";
const TASK_STATUS: &str = "https://api.guangyapan.com/userres/v1/get_task_status";

/// 分享页大小。
const PAGE_SIZE: i64 = 100;
/// 任务轮询：首次前等待 750ms，最多 80 次。
const TASK_DELAY_MS: u64 = 750;
const TASK_MAX_POLLS: i32 = 80;

// 账号 API 公共头常量
const CLIENT_VERSION: &str = "0.0.1";
const SDK_VERSION: &str = "9.1.3";
const PROTOCOL_VERSION: &str = "301";
/// 已预编码的设备型号（原样透传，不再二次编码）。
const DEVICE_MODEL: &str = "chrome%2F131.0.0.0";
const DEVICE_NAME: &str = "PC-Chrome";
const OS_VERSION: &str = "Win32";
const PLATFORM_VERSION: &str = "1";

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

/// 取第一个非空字段（trim 后）。
fn first_non_blank(values: &[&str]) -> String {
    values
        .iter()
        .find(|v| !v.trim().is_empty())
        .map(|v| v.trim().to_string())
        .unwrap_or_default()
}

fn hex_rand(n: usize) -> String {
    crate::security::random_bytes((n + 1) / 2)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
        .chars()
        .take(n)
        .collect()
}

/// 生成 32 位十六进制设备 id。
fn new_device_id() -> String {
    hex_rand(32)
}

/// 形如 `wdi10.<deviceId><32位十六进制>` 的设备签名。
fn new_device_sign(device_id: &str) -> String {
    format!("wdi10.{device_id}{}", hex_rand(32))
}

/// X-Device-Id：取 deviceSign 中第一个 "." 之后的 32 个字符；不足则回退 deviceId。
fn device_id_from_sign(device_sign: &str, fallback: &str) -> String {
    match device_sign.find('.') {
        Some(idx) => {
            let rest = &device_sign[idx + 1..];
            if rest.chars().count() >= 32 {
                rest.chars().take(32).collect()
            } else {
                fallback.to_string()
            }
        }
        None => fallback.to_string(),
    }
}

/// 生成 traceparent（每次请求重新生成）。
fn new_traceparent() -> String {
    format!("00-{}-{}-01", hex_rand(32), hex_rand(16))
}

/// 账号规范化为接口要求的形态：11 位手机号 → "+86 xxx"；带 +86 前缀去空格。
fn normalize_account(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return s.to_string();
    }
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    if s.starts_with("+86") {
        format!("+86 {}", digits.strip_prefix("86").unwrap_or(&digits))
    } else if s.len() == 11 && s.chars().all(|c| c.is_ascii_digit()) {
        format!("+86 {s}")
    } else {
        s.to_string()
    }
}

/// 未登录（匿名分享）时业务请求兜底使用的设备 id（业务 API 始终需要 did）。
fn public_device_id() -> String {
    static CELL: OnceLock<RwLock<Option<String>>> = OnceLock::new();
    let cell = CELL.get_or_init(|| RwLock::new(None));
    if let Ok(guard) = cell.read()
        && let Some(v) = guard.as_ref()
    {
        return v.clone();
    }
    let value = new_device_id();
    if let Ok(mut guard) = cell.write() {
        *guard = Some(value.clone());
    }
    value
}

/// 令牌对（刷新 / 登录成功返回）。
struct Tokens {
    access_token: String,
    refresh_token: String,
    expires_in: i64,
}

/// access token 的本地到期时间（毫秒，0 = 未知）；进程级缓存。
fn access_expires_at() -> &'static RwLock<i64> {
    static CELL: OnceLock<RwLock<i64>> = OnceLock::new();
    CELL.get_or_init(|| RwLock::new(0))
}

fn is_success(json: &Value) -> bool {
    if !json.get("success").and_then(Value::as_bool).unwrap_or(true) {
        return false;
    }
    if !jstr(json, "error").is_empty() {
        return false;
    }
    let code = jstr(json, "code");
    code.is_empty() || code == "0"
}

fn data_of(json: &Value) -> Option<&Value> {
    json.get("data").filter(|d| d.is_object())
}

/// 业务码错误映射。
fn check_business(json: &Value, fallback: &str) -> crate::ApiResult<()> {
    if is_success(json) {
        return Ok(());
    }
    let code = jstr(json, "code");
    let server_msg = first_non_blank(&[&jstr(json, "msg"), &jstr(json, "message"), &jstr(json, "error_description")]);
    let mapped = match code.as_str() {
        "209" => "光鸭分享提取码错误或缺失".to_string(),
        "200" | "201" | "202" => "光鸭分享已取消、过期或不可访问".to_string(),
        "205" | "206" | "207" | "504" => "光鸭分享下载受限，请在官网确认该分享的下载权限".to_string(),
        "157" => "光鸭网盘空间不足".to_string(),
        _ => {
            if server_msg.is_empty() {
                format!("{fallback}（code={code}）")
            } else {
                server_msg
            }
        }
    };
    Err(mapped)
}

/// 账号 API 成功判定；失败时把验证码类错误映射为可读文案。
#[allow(dead_code)] // 完整移植保留（当前路由未触达）
fn ensure_account_success(json: &Value, fallback: &str) -> crate::ApiResult<()> {
    if is_success(json) {
        return Ok(());
    }
    let code = first_non_blank(&[&jstr(json, "code"), &jstr(json, "error")]);
    let server_msg = first_non_blank(&[&jstr(json, "msg"), &jstr(json, "message"), &jstr(json, "error_description")]);
    let mapped = if server_msg.to_lowercase().contains("captcha") || code.to_lowercase().contains("captcha") {
        "光鸭安全验证未通过，请重试或改用账号密码登录".to_string()
    } else if code.to_lowercase().contains("frequent") || code == "429" || server_msg.contains("频繁") {
        "验证码请求过于频繁，请稍后重试".to_string()
    } else if code.to_lowercase().contains("verification")
        || code.to_lowercase().contains("code")
        || server_msg.contains("验证码")
    {
        "短信验证码错误或已过期，请重新获取".to_string()
    } else if !server_msg.is_empty() {
        server_msg
    } else {
        fallback.to_string()
    };
    Err(mapped)
}

fn map_signin_error(json: &Value, error: &str) -> String {
    let code = first_non_blank(&[&jstr(json, "code"), error]);
    let server_msg = first_non_blank(&[&jstr(json, "msg"), &jstr(json, "message"), &jstr(json, "error_description")]);
    match code.as_str() {
        "too_many_requests" => "光鸭登录尝试过于频繁，请稍后重试".to_string(),
        "invalid_password" | "invalid_account_or_password" | "invalid_credentials" | "unauthenticated" | "user_not_found" => {
            "光鸭账号或密码不正确，请检查后重试".to_string()
        }
        "password_required" | "password_not_set" => "该光鸭账号尚未设置密码，请切换网页登录".to_string(),
        "verification_required" | "verification_code_required" => "光鸭需要短信验证，请切换网页登录继续".to_string(),
        _ => {
            if server_msg.is_empty() {
                "光鸭登录失败，请检查账号密码，或切换网页登录".to_string()
            } else {
                server_msg
            }
        }
    }
}

/// 设备标识（deviceId 32 位十六进制 + deviceSign）。
#[derive(Debug, Clone)]
struct Device {
    device_id: String,
    device_sign: String,
}

/// 业务 API 请求（did/dt/traceparent 头；device 为 None 时用兜底设备；token 仅在非空时携带）。
async fn business_request(
    url: &str,
    body: &str,
    device: Option<&Device>,
    token: Option<&str>,
) -> crate::ApiResult<Value> {
    let client = crate::http::api_client().await;
    let mut req = client
        .post(url)
        .header("Accept", "application/json, text/plain, */*")
        .header("Content-Type", "application/json")
        .header("User-Agent", WEB_UA)
        .header("Origin", WEB_SITE)
        .header("Referer", DOWNLOAD_REFERER)
        .header("dt", "4")
        .header("traceparent", new_traceparent())
        .body(body.to_string());
    // did 为业务 API 必需设备头：登录设备优先，最后匿名兜底设备
    let did = device
        .map(|d| d.device_id.clone())
        .unwrap_or_else(public_device_id);
    if !did.is_empty() {
        req = req.header("did", did);
    }
    if let Some(token) = token.filter(|t| !t.trim().is_empty()) {
        req = req.header("Authorization", format!("Bearer {token}"));
    }
    execute_json(req).await
}

/// 账号 API 请求（一整套 X-Device-* 头；body 为 None 时 GET）。
async fn account_request(url: &str, body: Option<&str>, device: &Device, token: Option<&str>) -> crate::ApiResult<Value> {
    let client = crate::http::api_client().await;
    let device_id = device_id_from_sign(&device.device_sign, &device.device_id);
    let mut req = client
        .request(
            if body.is_some() {
                reqwest::Method::POST
            } else {
                reqwest::Method::GET
            },
            url,
        )
        .header("X-Client-Id", CLIENT_ID)
        .header("X-Client-Version", CLIENT_VERSION)
        // X-Device-Id / X-Device-Sign 需 URL 编码
        .header("X-Device-Id", urlencode(&device_id))
        .header("X-Device-Model", DEVICE_MODEL)
        .header("X-Device-Name", DEVICE_NAME)
        .header("X-Device-Sign", urlencode(&device.device_sign))
        .header("X-Os-Version", OS_VERSION)
        .header("X-Platform-Version", PLATFORM_VERSION)
        .header("X-Protocol-Version", PROTOCOL_VERSION)
        .header("X-Sdk-Version", SDK_VERSION)
        .header("Accept", "application/json, text/plain, */*")
        .header("User-Agent", WEB_UA);
    if let Some(token) = token.filter(|t| !t.trim().is_empty()) {
        req = req.header("Authorization", format!("Bearer {token}"));
    }
    if let Some(body) = body {
        req = req.header("Content-Type", "application/json").body(body.to_string());
    }
    execute_json(req).await
}

async fn execute_json(request: reqwest::RequestBuilder) -> crate::ApiResult<Value> {
    let resp = request.send().await.map_err(|e| format!("网络请求失败：{e}"))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if text.trim().is_empty() {
        if !(200..300).contains(&status) {
            return Err(format!("请求失败（HTTP {status}）"));
        }
        return Err("请求失败：响应为空".into());
    }
    serde_json::from_str(&text).map_err(|_| format!("请求失败（HTTP {status}）：响应不是合法 JSON"))
}

fn urlencode(v: &str) -> String {
    url::form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>()
}

// ---------------------------------------------------------------------------
// API 层（GuangYaApi.kt）
// ---------------------------------------------------------------------------

/// 初始化人机验证（action：登录用 POST:/v1/auth/signin）；返回 (token, url)。
async fn init_captcha(device: &Device, meta: &Value, action: &str) -> crate::ApiResult<(Option<String>, Option<String>)> {
    let body = json!({
        "client_id": CLIENT_ID,
        "action": action,
        "device_id": device.device_id,
        "captcha_token": "",
        "meta": meta,
    });
    let json = account_request(CAPTCHA_INIT, Some(&body.to_string()), device, None).await?;
    Ok((
        jopt(&json, "captcha_token"),
        jopt(&json, "url"),
    ))
}

fn jopt(v: &Value, key: &str) -> Option<String> {
    let s = jstr(v, key);
    (!s.trim().is_empty()).then_some(s)
}

/// 人机验证挑战标记（内部用 sentinel Err 文案区分）。
const CAPTCHA_CHALLENGE: &str = "\u{1}captcha";

/// 密码登录：先初始化人机验证再 signin；仅在 captcha_required / captcha_invalid 时重试（最多 2 次）。
async fn sign_in(username: &str, password: &str, device: &Device) -> crate::ApiResult<Tokens> {
    let normalized = normalize_account(username);
    let meta = meta_for(&normalized);
    let mut captcha = init_captcha(device, &meta, "POST:/v1/auth/signin").await?;
    let mut attempt = 0;
    loop {
        match do_sign_in(&normalized, password, captcha.0.as_deref(), device).await {
            Ok(tokens) => return Ok(tokens),
            Err(e) if e == CAPTCHA_CHALLENGE => {
                if attempt >= 2 {
                    return Err("光鸭安全验证未通过，请重试或切换网页登录".into());
                }
                attempt += 1;
                captcha = init_captcha(device, &meta, "POST:/v1/auth/signin").await?;
            }
            Err(e) => return Err(e),
        }
    }
}

async fn do_sign_in(username: &str, password: &str, captcha_token: Option<&str>, device: &Device) -> crate::ApiResult<Tokens> {
    let body = json!({
        "client_id": CLIENT_ID,
        "username": username,
        "password": password,
    });
    let headers_extra: Vec<(String, String)> = captcha_token
        .filter(|t| !t.trim().is_empty())
        .map(|token| vec![("X-Captcha-Token".to_string(), token.to_string())])
        .unwrap_or_default();
    // account_request 不直接支持额外头，这里手工构造等价请求
    let json = account_request_with_headers(SIGNIN, Some(&body.to_string()), device, None, &headers_extra).await?;
    let code = jstr(&json, "code");
    let error = jstr(&json, "error");
    if code == "captcha_required" || error == "captcha_required" || code == "captcha_invalid" || error == "captcha_invalid" {
        return Err(CAPTCHA_CHALLENGE.into());
    }
    if !is_success(&json) {
        return Err(map_signin_error(&json, &error));
    }
    parse_tokens(&json)
}

/// account_request + 追加请求头（登录的 X-Captcha-Token）。
async fn account_request_with_headers(
    url: &str,
    body: Option<&str>,
    device: &Device,
    token: Option<&str>,
    extra: &[(String, String)],
) -> crate::ApiResult<Value> {
    let client = crate::http::api_client().await;
    let device_id = device_id_from_sign(&device.device_sign, &device.device_id);
    let mut req = client
        .request(
            if body.is_some() {
                reqwest::Method::POST
            } else {
                reqwest::Method::GET
            },
            url,
        )
        .header("X-Client-Id", CLIENT_ID)
        .header("X-Client-Version", CLIENT_VERSION)
        .header("X-Device-Id", urlencode(&device_id))
        .header("X-Device-Model", DEVICE_MODEL)
        .header("X-Device-Name", DEVICE_NAME)
        .header("X-Device-Sign", urlencode(&device.device_sign))
        .header("X-Os-Version", OS_VERSION)
        .header("X-Platform-Version", PLATFORM_VERSION)
        .header("X-Protocol-Version", PROTOCOL_VERSION)
        .header("X-Sdk-Version", SDK_VERSION)
        .header("Accept", "application/json, text/plain, */*")
        .header("User-Agent", WEB_UA);
    if let Some(token) = token.filter(|t| !t.trim().is_empty()) {
        req = req.header("Authorization", format!("Bearer {token}"));
    }
    for (k, v) in extra {
        req = req.header(k.as_str(), v.as_str());
    }
    if let Some(body) = body {
        req = req.header("Content-Type", "application/json").body(body.to_string());
    }
    execute_json(req).await
}

fn parse_tokens(json: &Value) -> crate::ApiResult<Tokens> {
    let data = json.get("data").unwrap_or(json);
    let access = first_non_blank(&[&jstr(data, "access_token"), &jstr(data, "accessToken")]);
    if access.is_empty() {
        return Err("光鸭登录失败，请检查账号密码，或切换网页登录".into());
    }
    let refresh = first_non_blank(&[&jstr(data, "refresh_token"), &jstr(data, "refreshToken")]);
    Ok(Tokens {
        access_token: access,
        refresh_token: refresh,
        expires_in: expires_in_seconds(data),
    })
}

/// 令牌有效期（秒）：优先 expires_in；否则用绝对时间 expire_time/expires_at 反推（毫秒或秒都兼容）。
fn expires_in_seconds(data: &Value) -> i64 {
    let now_millis = crate::db::now_millis();
    let direct = data
        .get("expires_in")
        .map(|v| match v {
            Value::Number(n) => n.as_i64().unwrap_or(0),
            Value::String(s) => s.parse::<i64>().unwrap_or(0),
            _ => 0,
        })
        .unwrap_or(0);
    if direct > 0 {
        return direct.min(31_536_000);
    }
    let absolute = data
        .get("expire_time")
        .or_else(|| data.get("expires_at"))
        .map(|v| match v {
            Value::Number(n) => n.as_i64().unwrap_or(0),
            Value::String(s) => s.parse::<i64>().unwrap_or(0),
            _ => 0,
        })
        .unwrap_or(0);
    if absolute <= 0 {
        return 0;
    }
    // > 1e12 视为毫秒绝对时间，否则视为秒绝对时间
    let millis = if absolute > 1_000_000_000_000 { absolute } else { absolute * 1000 };
    ((millis - now_millis) / 1000).clamp(0, 31_536_000)
}

/// 刷新 Token；凭据失效返回 None。
async fn refresh_token(refresh_token: &str, device: &Device) -> Option<Tokens> {
    let body = json!({
        "client_id": CLIENT_ID,
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
    });
    let json = account_request_with_headers(AUTH_TOKEN, Some(&body.to_string()), device, None, &[("X-Action".into(), "401".into())])
        .await
        .ok()?;
    if !is_success(&json) {
        return None;
    }
    parse_tokens(&json).ok()
}

/// 账号信息：GET /v1/user/me（userId + nickname）。
async fn fetch_account_info(access_token: &str, device: &Device) -> Option<(String, String)> {
    let json = account_request(USER_ME, None, device, Some(access_token)).await.ok()?;
    if !is_success(&json) {
        return None;
    }
    let user_id = first_non_blank(&[&jstr(&json, "sub"), &jstr(&json, "user_id"), &jstr(&json, "userId")]);
    if user_id.is_empty() {
        return None;
    }
    let nickname = first_non_blank(&[
        &jstr(&json, "nickname"),
        &jstr(&json, "nick_name"),
        &jstr(&json, "name"),
        &jstr(&json, "username"),
    ]);
    Some((user_id, nickname))
}

/// 容量信息：POST /assets/v1/get_assets。
async fn fetch_quota(access_token: &str, device: &Device) -> Option<QuotaInfo> {
    let json = business_request(GET_ASSETS, "{}", Some(device), Some(access_token))
        .await
        .ok()?;
    check_business(&json, "获取容量信息失败").ok()?;
    let data = data_of(&json)?;
    let total = match jstr(data, "totalSpaceSize").parse::<i64>() {
        Ok(v) => v,
        Err(_) => data.get("totalSpaceSize").and_then(Value::as_i64).unwrap_or(-1),
    };
    if total < 0 {
        return None;
    }
    let used = jstr(data, "usedSpaceSize").parse::<i64>().unwrap_or(0);
    Some(QuotaInfo {
        used,
        total,
        used_in_trash: 0,
    })
}

// ---------- 分享 ----------

/// 分享摘要标题。
async fn get_share_summary(share_id: &str) -> Option<String> {
    let json = business_request(SHARE_SUMMARY, &json!({ "shareId": share_id }).to_string(), None, None)
        .await
        .ok()?;
    check_business(&json, "获取分享信息失败").ok()?;
    let data = json.get("data").unwrap_or(&json);
    let title = first_non_blank(&[&jstr(data, "title"), &jstr(data, "shareName")]);
    (!title.is_empty()).then_some(title)
}

/// 用提取码换取分享访问令牌（code 209 = 提取码错误）。
async fn get_share_access_token(share_id: &str, code: &str) -> crate::ApiResult<String> {
    let json = business_request(
        SHARE_ACCESS_TOKEN,
        &json!({ "shareId": share_id, "code": if code.trim().is_empty() { "" } else { code } }).to_string(),
        None,
        None,
    )
    .await?;
    check_business(&json, "获取分享访问令牌失败")?;
    let data = data_of(&json).ok_or("光鸭分享链接无效")?;
    let token = first_non_blank(&[&jstr(data, "accessToken"), &jstr(data, "access_token")]);
    if token.is_empty() {
        return Err("光鸭分享链接无效".into());
    }
    Ok(token)
}

/// 列出阵列字段：光鸭不同接口/版本用 list / items / files / records / content 等多种命名。
fn list_array(data: &Value) -> Option<&Vec<Value>> {
    ["list", "items", "files", "records", "content"]
        .iter()
        .find_map(|k| data.get(*k).and_then(Value::as_array))
}

fn parse_file(item: &Value) -> CloudFile {
    let fid = first_non_blank(&[
        &jstr(item, "fileId"),
        &jstr(item, "file_id"),
        &jstr(item, "id"),
        &jstr(item, "resId"),
        &jstr(item, "resourceId"),
    ]);
    let name = first_non_blank(&[
        &jstr(item, "fileName"),
        &jstr(item, "name"),
        &jstr(item, "filename"),
        &jstr(item, "dirName"),
        &jstr(item, "title"),
    ]);
    let size = first_non_blank(&[&jstr(item, "fileSize"), &jstr(item, "size"), &jstr(item, "file_size")])
        .parse::<i64>()
        .unwrap_or(0);
    let res_type = jstr(item, "resType");
    let dir_type = jstr(item, "dirType");
    let is_dir = match res_type.as_str() {
        "2" => true,
        "1" => false,
        _ => {
            item.get("isDir").and_then(Value::as_bool).unwrap_or(false)
                || item.get("isdir").and_then(Value::as_bool).unwrap_or(false)
                || item.get("dir").and_then(Value::as_bool).unwrap_or(false)
                || item.get("isFolder").and_then(Value::as_bool).unwrap_or(false)
                || item.get("folder").and_then(Value::as_bool).unwrap_or(false)
                || !jstr(item, "dirName").is_empty()
                || ["folder", "dir", "directory", "0"].contains(&jstr(item, "type").to_lowercase().as_str())
                || ["folder", "dir", "directory", "0"].contains(&jstr(item, "fileType").to_lowercase().as_str())
                || (!name.contains('.') && dir_type == "1")
        }
    };
    CloudFile {
        fid,
        fname: name,
        fsize: size,
        isdir: is_dir,
        pdir_fid: first_non_blank(&[&jstr(item, "parentId"), &jstr(item, "parentFileId"), &jstr(item, "parent_id")]),
        fid_token: String::new(),
        modify_time: first_non_blank(&[
            &jstr(item, "updatedAt"),
            &jstr(item, "updateAt"),
            &jstr(item, "updated_at"),
            &jstr(item, "updateTime"),
            &jstr(item, "mtime"),
            &jstr(item, "utime"),
            &jstr(item, "createdAt"),
            &jstr(item, "createTime"),
            &jstr(item, "ctime"),
        ]),
        source_fid: String::new(),
    }
}

/// 分享列目录翻页判定三级回落（#229）：`hasMore` → `total`/游标偏移 → 满页且有游标。
fn resolve_share_next_cursor(data: &Value, list_len: usize) -> Option<String> {
    let next = jopt(data, "cursor");
    let has_more = if data.get("hasMore").is_some() {
        data.get("hasMore").and_then(Value::as_bool).unwrap_or(false)
    } else if data.get("total").is_some() {
        let total = data.get("total").and_then(Value::as_i64).unwrap_or(0);
        let offset = next
            .as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(list_len as i64);
        list_len > 0 && total > 0 && offset < total
    } else {
        list_len >= PAGE_SIZE as usize && next.is_some()
    };
    if has_more { next } else { None }
}

/// 分享列目录请求体游标：网页端是数值偏移时原样发数字，非数字时按字符串发送（#229）。
fn encode_share_cursor(cursor: &str) -> Value {
    let trimmed = cursor.trim();
    match trimmed.parse::<i64>() {
        Ok(num) => json!(num),
        Err(_) => json!(trimmed),
    }
}

/// 分享列目录：返回 (文件列表, 下一页游标 or null=无更多)。
async fn list_share_files(access_token: &str, parent_id: &str, cursor: Option<&str>) -> crate::ApiResult<(Vec<CloudFile>, Option<String>)> {
    let mut body = json!({
        "parentId": parent_id,
        "pageSize": PAGE_SIZE,
        "orderBy": 0,
        "sortType": 0,
        "accessToken": access_token,
    });
    if let Some(cursor) = cursor.filter(|c| !c.trim().is_empty()) {
        body["cursor"] = encode_share_cursor(cursor);
    }
    let json = business_request(SHARE_FILES, &body.to_string(), None, None).await?;
    check_business(&json, "获取分享文件列表失败")?;
    let Some(data) = data_of(&json) else {
        return Ok((Vec::new(), None));
    };
    let list: Vec<CloudFile> = list_array(data)
        .map(|arr| arr.iter().map(parse_file).collect())
        .unwrap_or_default();
    let effective_next = resolve_share_next_cursor(data, list.len());
    Ok((list, effective_next))
}

/// 分享取下载地址；业务码 207（分享者未开启免登录下载）以 sentinel Err 带回。
const SHARE_RESTRICTED: &str = "\u{1}restricted";

async fn get_share_download_url(file: &CloudFile, access_token: &str) -> crate::ApiResult<DownloadLink> {
    let json = business_request(
        SHARE_DOWNLOAD,
        &json!({ "fileId": file.fid, "accessToken": access_token }).to_string(),
        None,
        None,
    )
    .await?;
    if jstr(&json, "code") == "207" {
        return Err(SHARE_RESTRICTED.into());
    }
    check_business(&json, "获取下载地址失败")?;
    let data = data_of(&json).ok_or("光鸭未返回有效下载地址，请确认下载权限")?;
    let url = first_non_blank(&[
        &jstr(data, "signedURL"),
        &jstr(data, "signedUrl"),
        &jstr(data, "downloadUrl"),
        &jstr(data, "download_url"),
        &jstr(data, "url"),
        &jstr(data, "cdnUrl"),
    ]);
    if url.is_empty() {
        return Err("光鸭未返回有效下载地址，请确认下载权限".into());
    }
    let size = jstr(data, "size").parse::<i64>().unwrap_or(file.fsize);
    Ok(DownloadLink {
        fid: file.fid.clone(),
        filename: file.fname.clone(),
        download_url: url,
        size,
        ..Default::default()
    })
}

/// 转存分享：body 的 accessToken 是分享访问令牌，Authorization 用账号 access token。
async fn restore_share(account_token: &str, share_token: &str, file_ids: &[String], parent_id: &str) -> crate::ApiResult<()> {
    let body = json!({
        "accessToken": share_token,
        "fileIds": file_ids,
        "parentId": parent_id,
    });
    let json = business_request(RESTORE_SHARE, &body.to_string(), None, Some(account_token)).await?;
    check_business(&json, "转存失败")?;
    if let Some(task_id) = data_of(&json).and_then(|d| jopt(d, "taskId")) {
        wait_task(account_token, &task_id).await?;
    }
    Ok(())
}

/// 任务状态轮询：status 2 且 detail.code 0 = 成功。
async fn wait_task(access_token: &str, task_id: &str) -> crate::ApiResult<()> {
    tokio::time::sleep(std::time::Duration::from_millis(TASK_DELAY_MS)).await;
    for _ in 0..TASK_MAX_POLLS {
        let json = business_request(
            TASK_STATUS,
            &json!({ "taskId": task_id }).to_string(),
            None,
            Some(access_token),
        )
        .await?;
        check_business(&json, "任务状态查询失败")?;
        let Some(data) = data_of(&json) else { return Ok(()) };
        let status = data.get("status").and_then(Value::as_i64).unwrap_or(0);
        let detail = data.get("detail");
        let detail_code = detail
            .and_then(|d| d.get("code"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if status == 2 && detail_code == 0 {
            return Ok(());
        }
        if status == 3 || (status == 2 && detail_code != 0) {
            let msg = detail.map(|d| jstr(d, "msg")).unwrap_or_default();
            return Err(if msg.is_empty() { "光鸭操作失败".into() } else { msg });
        }
        tokio::time::sleep(std::time::Duration::from_millis(TASK_DELAY_MS)).await;
    }
    Err("光鸭操作仍在处理中，请稍后刷新列表确认结果".into())
}

// ---------- 个人盘 ----------

/// 个人盘列目录：page 从 0 开始自动翻页。
async fn list_cloud_files(access_token: &str, parent_id: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let mut all = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut page: i64 = 0;
    while page < 1000 {
        let body = json!({
            "parentId": parent_id,
            "pageSize": PAGE_SIZE,
            "orderBy": 0,
            "sortType": 0,
            "page": page,
        });
        let json = business_request(FILE_LIST, &body.to_string(), None, Some(access_token)).await?;
        check_business(&json, "获取文件列表失败")?;
        let Some(data) = data_of(&json) else { break };
        let list: Vec<CloudFile> = list_array(data).map(|arr| arr.iter().map(parse_file).collect()).unwrap_or_default();
        if list.is_empty() {
            break;
        }
        let mut added = 0;
        for f in list {
            if seen.insert(f.fid.clone()) {
                all.push(f);
                added += 1;
            }
        }
        if added == 0 {
            return Err("光鸭文件列表分页重复，请重试".into());
        }
        let total = jstr(data, "total").parse::<i64>().unwrap_or(0);
        if total > 0 && (all.len() as i64) >= total {
            break;
        }
        if total <= 0 && (all.len() as i64) < PAGE_SIZE {
            break;
        }
        page += 1;
    }
    Ok(all)
}

/// 新建目录。
async fn create_dir(access_token: &str, parent_id: &str, name: &str) -> crate::ApiResult<String> {
    let body = json!({
        "parentId": parent_id,
        "dirName": name,
        "failIfNameExist": true,
    });
    let json = business_request(CREATE_DIR, &body.to_string(), None, Some(access_token)).await?;
    check_business(&json, "新建文件夹失败")?;
    let data = data_of(&json).ok_or("光鸭未创建文件夹，请检查是否存在同名文件")?;
    let id = first_non_blank(&[&jstr(data, "fileId"), &jstr(data, "id")]);
    if id.is_empty() || jstr(data, "resType") == "1" {
        return Err("光鸭未创建文件夹，请检查是否存在同名文件".into());
    }
    Ok(id)
}

/// 重命名。
async fn rename_file(access_token: &str, file_id: &str, new_name: &str) -> crate::ApiResult<()> {
    let json = business_request(
        RENAME,
        &json!({ "fileId": file_id, "newName": new_name }).to_string(),
        None,
        Some(access_token),
    )
    .await?;
    check_business(&json, "重命名失败")?;
    if let Some(task_id) = data_of(&json).and_then(|d| jopt(d, "taskId")) {
        wait_task(access_token, &task_id).await?;
    }
    Ok(())
}

/// 移动文件。
async fn move_files(access_token: &str, file_ids: &[String], parent_id: &str) -> crate::ApiResult<()> {
    let json = business_request(
        MOVE_FILE,
        &json!({ "fileIds": file_ids, "parentId": parent_id }).to_string(),
        None,
        Some(access_token),
    )
    .await?;
    check_business(&json, "移动失败")?;
    if let Some(task_id) = data_of(&json).and_then(|d| jopt(d, "taskId")) {
        wait_task(access_token, &task_id).await?;
    }
    Ok(())
}

/// 删除文件。
async fn delete_files(access_token: &str, file_ids: &[String]) -> crate::ApiResult<()> {
    let json = business_request(DELETE_FILE, &json!({ "fileIds": file_ids }).to_string(), None, Some(access_token)).await?;
    check_business(&json, "删除失败")?;
    if let Some(task_id) = data_of(&json).and_then(|d| jopt(d, "taskId")) {
        wait_task(access_token, &task_id).await?;
    }
    Ok(())
}

/// 个人盘取下载地址。
async fn personal_download_link(access_token: &str, file: &CloudFile) -> crate::ApiResult<DownloadLink> {
    let json = business_request(
        RES_DOWNLOAD,
        &json!({ "fileId": file.fid }).to_string(),
        None,
        Some(access_token),
    )
    .await?;
    check_business(&json, "获取下载地址失败")?;
    let data = data_of(&json).ok_or("光鸭未返回有效下载地址，请确认下载权限")?;
    let url = first_non_blank(&[
        &jstr(data, "signedURL"),
        &jstr(data, "signedUrl"),
        &jstr(data, "downloadUrl"),
        &jstr(data, "download_url"),
        &jstr(data, "url"),
        &jstr(data, "cdnUrl"),
    ]);
    if url.is_empty() {
        return Err("光鸭未返回有效下载地址，请确认下载权限".into());
    }
    let size = jstr(data, "size").parse::<i64>().unwrap_or(file.fsize);
    Ok(DownloadLink {
        fid: file.fid.clone(),
        filename: file.fname.clone(),
        download_url: url,
        size,
        ..Default::default()
    })
}

/// 创建分享（返回分享 URL）。
async fn create_share(
    access_token: &str,
    file_ids: &[String],
    title: &str,
    expire_days: Option<i32>,
    passcode: Option<&str>,
) -> crate::ApiResult<String> {
    let code = passcode.unwrap_or("");
    let body = json!({
        "fileIds": file_ids,
        "title": title,
        "validateDuration": expire_days.unwrap_or(0),
        "shareType": if !code.trim().is_empty() { 1 } else { 0 },
        "code": code,
        "autoFillCode": false,
        "trafficLimit": "0",
        "maxRestoreCount": 0,
        "downloadType": 1,
    });
    let json = business_request(SHARE_FILE, &body.to_string(), None, Some(access_token)).await?;
    check_business(&json, "创建分享失败")?;
    let data = data_of(&json).ok_or("创建分享失败")?;
    let share_url = jstr(data, "shareUrl");
    let share_id = first_non_blank(&[&jstr(data, "shareId"), &jstr(data, "id")]);
    let url = if !share_url.is_empty() {
        share_url
    } else if !share_id.is_empty() {
        format!("{WEB_SITE}/s/{share_id}")
    } else {
        return Err("创建分享失败".into());
    };
    Ok(url)
}

// ---------------------------------------------------------------------------
// 账号（GuangYaAccountRepository.kt）
// ---------------------------------------------------------------------------

/// 当前生效 access_token；空串 = 游客。
pub async fn credential() -> String {
    crate::db::global().guangya_primary().map(|a| a.access_token).unwrap_or_default()
}

/// 确保可用 access_token（必要时用 refresh_token 续期落库；失败返回空串）。
pub async fn ensure_access_token() -> String {
    let Some(acc) = crate::db::global().guangya_primary() else {
        return String::new();
    };
    let now = crate::db::now_millis();
    let expires_at = access_expires_at().read().map(|g| *g).unwrap_or(0);
    // 仍在有效期内（留 60s 缓冲）直接用
    if !acc.access_token.trim().is_empty() && expires_at > now + 60_000 {
        return acc.access_token;
    }
    // 无 refresh_token 时只能退回现有 access（冷启动未记录到期时间时它可能仍有效）
    if acc.refresh_token.trim().is_empty() {
        return acc.access_token;
    }
    let device = device_of(&acc);
    let Some(refreshed) = refresh_token(&acc.refresh_token, &device).await else {
        return acc.access_token;
    };
    if let Ok(mut guard) = access_expires_at().write() {
        *guard = if refreshed.expires_in > 0 { now + refreshed.expires_in * 1000 } else { 0 };
    }
    let updated = crate::db::GuangYaAccount {
        access_token: refreshed.access_token.clone(),
        refresh_token: if refreshed.refresh_token.is_empty() { acc.refresh_token.clone() } else { refreshed.refresh_token },
        updated_at: now,
        ..acc.clone()
    };
    let _ = crate::db::global().guangya_upsert(&updated);
    refreshed.access_token
}

fn device_of(acc: &crate::db::GuangYaAccount) -> Device {
    let id = if acc.device_id.trim().is_empty() {
        new_device_id()
    } else {
        acc.device_id.clone()
    };
    let sign = if acc.device_sign.trim().is_empty() {
        new_device_sign(&id)
    } else {
        acc.device_sign.clone()
    };
    Device { device_id: id, device_sign: sign }
}

fn meta_for(account: &str) -> Value {
    if account.starts_with('+') {
        json!({ "phone_number": account })
    } else if account.contains('@') {
        json!({ "email": account })
    } else {
        json!({ "username": account })
    }
}

pub async fn login_password(account: &str, password: &str) -> crate::ApiResult<()> {
    let existing = crate::db::global().guangya_primary();
    let device = existing.as_ref().map(device_of).unwrap_or_else(|| Device {
        device_id: new_device_id(),
        device_sign: String::new(),
    });
    let device = if device.device_sign.is_empty() {
        Device {
            device_sign: new_device_sign(&device.device_id),
            ..device
        }
    } else {
        device
    };
    let tokens = sign_in(account, password, &device).await?;
    if let Ok(mut guard) = access_expires_at().write() {
        *guard = if tokens.expires_in > 0 {
            crate::db::now_millis() + tokens.expires_in * 1000
        } else {
            0
        };
    }
    let info = fetch_account_info(&tokens.access_token, &device).await;
    // resolveAccountSlot：无账号 → 平台常量主键 + 主账号；重登 → 覆盖主账号行并继承标记/备注
    let (slot_id, is_primary, remark) = match &existing {
        None => ("guangya".to_string(), true, String::new()),
        Some(a) => (a.id.clone(), a.is_primary, a.remark.clone()),
    };
    let entity = crate::db::GuangYaAccount {
        id: slot_id,
        access_token: tokens.access_token,
        refresh_token: if tokens.refresh_token.is_empty() {
            existing.map(|a| a.refresh_token).unwrap_or_default()
        } else {
            tokens.refresh_token
        },
        device_id: device.device_id,
        device_sign: device.device_sign,
        account: account.trim().to_string(),
        nickname: info
            .map(|(_, n)| n)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| account.trim().to_string()),
        updated_at: crate::db::now_millis(),
        is_primary,
        remark,
    };
    crate::db::global()
        .guangya_upsert(&entity)
        .map_err(|e| format!("登录态保存失败：{e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 分享解析（GuangYaResolveRepository.kt）
// ---------------------------------------------------------------------------

pub async fn create_session(url: &str, pwd: Option<&str>, cred: &str) -> crate::ApiResult<ShareSession> {
    let _ = cred;
    let parsed = crate::share_link::parse_share(url).ok_or("无法识别分享链接")?;
    let share_pwd = pwd
        .filter(|p| !p.trim().is_empty())
        .or(parsed.pwd.as_deref())
        .unwrap_or("")
        .to_string();
    let access_token = get_share_access_token(&parsed.share_id, &share_pwd).await?;
    let title = get_share_summary(&parsed.share_id).await.filter(|t| !t.is_empty());
    Ok(ShareSession {
        share_id: parsed.share_id.clone(),
        stoken: access_token,
        title: title.unwrap_or_else(|| "光鸭分享".to_string()),
    })
}

pub async fn list_files(session: &ShareSession, dir_fid: &str, cred: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let _ = cred;
    let mut all = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut cursor: Option<String> = None;
    let mut page = 0;
    loop {
        let (files, next) = list_share_files(&session.stoken, dir_fid, cursor.as_deref()).await?;
        for f in files {
            if seen.insert(f.fid.clone()) {
                all.push(f);
            }
        }
        cursor = next;
        page += 1;
        if cursor.is_none() || page >= 1000 {
            break;
        }
    }
    Ok(all)
}

pub async fn get_share_download_link(session: &ShareSession, file: &CloudFile, cred: &str) -> crate::ApiResult<DownloadLink> {
    match get_share_download_url(file, &session.stoken).await {
        Ok(link) => Ok(link),
        // 分享者未开启免登录下载：已登录则转存到临时目录再从个人盘取链
        Err(e) if e == SHARE_RESTRICTED => transfer_and_download(session, file, cred).await,
        Err(e) => Err(e),
    }
}

pub async fn get_share_download_link_without_save(session: &ShareSession, file: &CloudFile, cred: &str) -> crate::ApiResult<DownloadLink> {
    get_share_download_link(session, file, cred).await
}

pub async fn get_guest_share_download_link(session: &ShareSession, file: &CloudFile) -> crate::ApiResult<DownloadLink> {
    match get_share_download_url(file, &session.stoken).await {
        Ok(link) => Ok(link),
        Err(e) if e == SHARE_RESTRICTED => Err("该光鸭分享需登录并转存后下载，请先登录光鸭云盘".into()),
        Err(e) => Err(e),
    }
}

pub async fn transfer_file(
    session: &ShareSession,
    file: &CloudFile,
    to_dir_fid: &str,
    cred: &str,
    skip_space_check: bool,
) -> crate::ApiResult<Option<String>> {
    let _ = skip_space_check;
    let token = if !cred.trim().is_empty() {
        cred.to_string()
    } else {
        ensure_access_token().await
    };
    if token.is_empty() {
        return Err("请先登录光鸭云盘".into());
    }
    // body 用分享访问令牌，Authorization 用账号 token
    restore_share(&token, &session.stoken, &[file.fid.clone()], if to_dir_fid.trim().is_empty() { "" } else { to_dir_fid }).await?;
    Ok(Some(to_dir_fid.to_string()))
}

pub async fn cleanup_temp_dir(dir_fid: &str, cred: &str) -> crate::ApiResult<()> {
    if dir_fid.trim().is_empty() {
        return Ok(());
    }
    let token = if !cred.trim().is_empty() {
        cred.to_string()
    } else {
        ensure_access_token().await
    };
    if token.is_empty() {
        return Ok(());
    }
    let _ = delete_files(&token, &[dir_fid.to_string()]).await;
    Ok(())
}

pub async fn ensure_batch_space(sizes: &[i64], cred: &str) -> crate::ApiResult<()> {
    let token = if !cred.trim().is_empty() { cred.to_string() } else { ensure_access_token().await };
    // 设备来自账号行；无账号行（纯透传凭证）时查不到配额，按 Kotlin getQuota 失败放行
    let quota = match (token.is_empty(), crate::db::global().guangya_primary()) {
        (true, _) => None,
        (false, Some(acc)) => {
            let device = device_of(&acc);
            fetch_quota(&token, &device).await
        }
        (false, None) => None,
    };
    crate::share_link::ensure_enough_space_for_batch(sizes, "guangya", quota)?;
    Ok(())
}

/// 受限分享下载：在个人盘根目录建临时目录 → restore_share 转存 → 轮询目标文件 →
/// 用转存后的文件 ID 取个人盘直链，并把临时目录 id 作为 cleanup_dir_fid 交给下载完成时清理。
async fn transfer_and_download(session: &ShareSession, file: &CloudFile, cred: &str) -> crate::ApiResult<DownloadLink> {
    let token = if !cred.trim().is_empty() {
        cred.to_string()
    } else {
        ensure_access_token().await
    };
    if token.is_empty() {
        return Err("请先登录光鸭云盘".into());
    }
    // 名称规则与上游一致，便于识别与清理
    let folder_name = format!("AsterLink临时转存_{}", hex_rand(32));
    let folder_id = create_dir(&token, "", &folder_name).await?;
    let result: crate::ApiResult<DownloadLink> = async {
        restore_share(&token, &session.stoken, &[file.fid.clone()], &folder_id).await?;
        let target = poll_copied_file(&token, &folder_id, file).await?;
        let link = personal_download_link(&token, &target).await?;
        Ok(DownloadLink {
            fid: target.fid.clone(),
            filename: if file.fname.is_empty() { link.filename.clone() } else { file.fname.clone() },
            cleanup_dir_fid: Some(folder_id.clone()),
            ..link
        })
    }
    .await;
    if result.is_err() {
        // 取链/校验失败：清掉刚建的临时目录，避免残留
        let _ = delete_files(&token, &[folder_id]).await;
    }
    result
}

/// 轮询临时目录直到转存完成（同名文件出现），最多 30 次、间隔 taskDelay。
async fn poll_copied_file(token: &str, folder_id: &str, source: &CloudFile) -> crate::ApiResult<CloudFile> {
    for _ in 0..30 {
        tokio::time::sleep(std::time::Duration::from_millis(TASK_DELAY_MS)).await;
        let files = list_cloud_files(token, folder_id).await.unwrap_or_default();
        let matches: Vec<&CloudFile> = files.iter().filter(|f| !f.isdir && f.fname == source.fname).collect();
        if matches.len() > 1 {
            return Err("光鸭临时目录出现同名文件，无法确定下载目标".into());
        }
        if let Some(target) = matches.first() {
            if source.fsize > 0 && target.fsize > 0 && source.fsize != target.fsize {
                return Err("光鸭转存文件大小不一致".into());
            }
            return Ok((*target).clone());
        }
    }
    Err("光鸭转存已提交，目标文件暂不可见，请稍后重试".into())
}

// ---------------------------------------------------------------------------
// 云盘文件操作（CloudGateway 的光鸭分支）
// ---------------------------------------------------------------------------

/// 未登录抛错取 (access_token, 设备)。
async fn require_login() -> crate::ApiResult<(String, Device)> {
    let acc = crate::db::global()
        .guangya_primary()
        .filter(|a| !a.access_token.trim().is_empty())
        .ok_or_else(|| "未登录光鸭云盘".to_string())?;
    let device = device_of(&acc);
    Ok((acc.access_token, device))
}

pub async fn cloud_list(dir_fid: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let (token, _) = require_login().await?;
    list_cloud_files(&token, dir_fid).await
}

pub async fn cloud_mkdir(dir_fid: &str, name: &str) -> crate::ApiResult<()> {
    let (token, _) = require_login().await?;
    create_dir(&token, dir_fid, name).await?;
    Ok(())
}

pub async fn cloud_rename(file: &CloudFile, new_name: &str) -> crate::ApiResult<()> {
    let (token, _) = require_login().await?;
    rename_file(&token, &file.fid, new_name).await
}

pub async fn cloud_move(files: &[CloudFile], target_fid: &str, target_path: Option<&str>) -> crate::ApiResult<()> {
    let _ = target_path;
    let (token, _) = require_login().await?;
    let fids: Vec<String> = files.iter().map(|f| f.fid.clone()).collect();
    move_files(&token, &fids, target_fid).await
}

pub async fn cloud_delete(files: &[CloudFile]) -> crate::ApiResult<()> {
    let (token, _) = require_login().await?;
    let fids: Vec<String> = files.iter().map(|f| f.fid.clone()).collect();
    delete_files(&token, &fids).await
}

pub async fn cloud_quota() -> crate::ApiResult<Option<QuotaInfo>> {
    let (token, device) = require_login().await?;
    Ok(fetch_quota(&token, &device).await)
}

pub async fn cloud_download_link(file: &CloudFile) -> crate::ApiResult<DownloadLink> {
    let (token, _) = require_login().await?;
    personal_download_link(&token, file).await
}

pub async fn cloud_create_share(fids: &[String], title: &str, passcode: &str, expired_type: i32) -> crate::ApiResult<String> {
    let token = ensure_access_token().await;
    if token.is_empty() {
        return Err("未登录光鸭云盘".into());
    }
    let expire_days = crate::share_link::share_expire::days_or_null(expired_type)?;
    let share_title = if title.trim().is_empty() { "分享文件" } else { title };
    let passcode_opt = (!passcode.trim().is_empty()).then_some(passcode);
    create_share(&token, fids, share_title, expire_days, passcode_opt).await
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_account_forms() {
        assert_eq!(normalize_account("13800138000"), "+86 13800138000");
        assert_eq!(normalize_account("+8613800138000"), "+86 13800138000");
        assert_eq!(normalize_account("+86 13800138000"), "+86 13800138000");
        assert_eq!(normalize_account("user@mail.com"), "user@mail.com");
        assert_eq!(normalize_account("  myname  "), "myname");
    }

    #[test]
    fn device_helpers() {
        let id = "0123456789abcdef0123456789abcdef";
        let sign = format!("wdi10.{id}ffffffffffffffffffffffffffffffff");
        assert_eq!(device_id_from_sign(&sign, "fallback"), id);
        // 无 "." 或 "." 后不足 32 位 → 回退
        assert_eq!(device_id_from_sign("wdi10.short", "fallback"), "fallback");
        assert_eq!(device_id_from_sign("nodot", "fallback"), "fallback");
        // 设备签名形态
        let sign = new_device_sign(id);
        assert!(sign.starts_with(&format!("wdi10.{id}")));
        assert_eq!(sign.len(), "wdi10.".len() + 64);
        let dev = new_device_id();
        assert_eq!(dev.len(), 32);
        assert!(dev.chars().all(|c| c.is_ascii_hexdigit()));
        // traceparent：00-<32hex>-<16hex>-01
        let tp = new_traceparent();
        let parts: Vec<&str> = tp.split('-').collect();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0], "00");
        assert_eq!(parts[1].len(), 32);
        assert_eq!(parts[2].len(), 16);
        assert_eq!(parts[3], "01");
    }

    #[test]
    fn success_judgement_and_code_mapping() {
        assert!(is_success(&serde_json::json!({})));
        assert!(is_success(&serde_json::json!({ "success": true, "code": "0" })));
        assert!(!is_success(&serde_json::json!({ "success": false })));
        assert!(!is_success(&serde_json::json!({ "error": "x" })));
        assert!(!is_success(&serde_json::json!({ "code": "209" })));
        // 业务码文案
        let json = serde_json::json!({ "success": false, "code": "209" });
        assert_eq!(check_business(&json, "兜底").unwrap_err(), "光鸭分享提取码错误或缺失");
        let json = serde_json::json!({ "success": false, "code": "157" });
        assert_eq!(check_business(&json, "兜底").unwrap_err(), "光鸭网盘空间不足");
        let json = serde_json::json!({ "success": false, "code": "999" });
        assert_eq!(check_business(&json, "兜底").unwrap_err(), "兜底（code=999）");
        let json = serde_json::json!({ "success": false, "code": "999", "msg": "服务端说" });
        assert_eq!(check_business(&json, "兜底").unwrap_err(), "服务端说");
    }

    #[test]
    fn signin_error_mapping() {
        let json = serde_json::json!({ "code": "too_many_requests" });
        assert_eq!(map_signin_error(&json, ""), "光鸭登录尝试过于频繁，请稍后重试");
        let json = serde_json::json!({ "code": "invalid_password" });
        assert_eq!(map_signin_error(&json, ""), "光鸭账号或密码不正确，请检查后重试");
        let json = serde_json::json!({ "code": "password_not_set" });
        assert_eq!(map_signin_error(&json, ""), "该光鸭账号尚未设置密码，请切换网页登录");
        let json = serde_json::json!({ "code": "other", "msg": "服务端消息" });
        assert_eq!(map_signin_error(&json, ""), "服务端消息");
        let json = serde_json::json!({});
        assert_eq!(map_signin_error(&json, ""), "光鸭登录失败，请检查账号密码，或切换网页登录");
    }

    #[test]
    fn expires_in_seconds_forms() {
        let now = crate::db::now_millis();
        // expires_in 直传（字符串 / 数字都兼容）
        assert_eq!(expires_in_seconds(&serde_json::json!({ "expires_in": 3600 })), 3600);
        assert_eq!(expires_in_seconds(&serde_json::json!({ "expires_in": "7200" })), 7200);
        // 超过一年封顶
        assert_eq!(expires_in_seconds(&serde_json::json!({ "expires_in": 999_999_999 })), 31_536_000);
        // 秒级绝对时间
        let future = (now + 100_000) / 1000;
        let got = expires_in_seconds(&serde_json::json!({ "expire_time": future }));
        assert!((95..=105).contains(&got), "got={got}");
        // 毫秒级绝对时间
        let future_ms = now + 100_000;
        let got = expires_in_seconds(&serde_json::json!({ "expires_at": future_ms }));
        assert!((95..=105).contains(&got), "got={got}");
        assert_eq!(expires_in_seconds(&serde_json::json!({})), 0);
    }

    #[test]
    fn parse_file_res_type() {
        let dir = parse_file(&serde_json::json!({ "fileId": "f1", "fileName": "dir", "resType": "2" }));
        assert!(dir.isdir);
        let file = parse_file(&serde_json::json!({ "fileId": "f2", "fileName": "a.txt", "resType": "1", "fileSize": "1024" }));
        assert!(!file.isdir);
        assert_eq!(file.fsize, 1024);
        assert_eq!(file.fid, "f2");
        // 兜底启发式：isFolder 布尔
        let dir2 = parse_file(&serde_json::json!({ "id": "f3", "name": "x", "isFolder": true }));
        assert!(dir2.isdir);
    }

    #[test]
    fn share_cursor_fallback_and_numeric_encoding() {
        // 1) 显式 hasMore
        assert_eq!(
            resolve_share_next_cursor(&serde_json::json!({ "hasMore": true, "cursor": "100" }), 100).as_deref(),
            Some("100")
        );
        assert_eq!(
            resolve_share_next_cursor(&serde_json::json!({ "hasMore": false, "cursor": "100" }), 100),
            None
        );
        // 2) 无 hasMore 时回落 total / cursor 偏移
        assert_eq!(
            resolve_share_next_cursor(&serde_json::json!({ "total": 250, "cursor": "100" }), 100).as_deref(),
            Some("100")
        );
        assert_eq!(
            resolve_share_next_cursor(&serde_json::json!({ "total": 100, "cursor": "100" }), 100),
            None
        );
        assert_eq!(
            resolve_share_next_cursor(&serde_json::json!({ "total": 200, "cursor": "tok" }), 0),
            None
        );
        // 3) 均无时回落满页 + 有游标
        assert_eq!(
            resolve_share_next_cursor(&serde_json::json!({ "cursor": "200" }), PAGE_SIZE as usize).as_deref(),
            Some("200")
        );
        assert_eq!(
            resolve_share_next_cursor(&serde_json::json!({ "cursor": "200" }), (PAGE_SIZE - 1) as usize),
            None
        );
        assert_eq!(resolve_share_next_cursor(&serde_json::json!({}), PAGE_SIZE as usize), None);
        // 游标序列化：纯数字保持 number，非数字保持 string
        assert_eq!(encode_share_cursor("100"), serde_json::json!(100));
        assert_eq!(encode_share_cursor("abc_tok"), serde_json::json!("abc_tok"));
    }
}
