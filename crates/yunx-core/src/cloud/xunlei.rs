//! 迅雷云盘（XunleiApi.kt + XunleiConstants.kt + XunleiDeviceFingerprint.kt + XunleiKouling.kt +
//! XunleiWebCredential.kt + XunleiAccountRepository.kt + XunleiResolveRepository.kt 的 Rust 移植；
//! 测试对齐 XunleiApiPagingTest.kt）。
//!
//! ⚠️ 本文件签名已冻结（cloud/mod.rs 依赖）；内部实现可自由组织。
//!
//! - 登录：captcha/init → v3/login（密码，可能触发短信）→ sendsms → smslogin → v1/auth/signin/token
//!   （官方密码登录必然触发短信验证；Rust 核心暂无短信交互通道，login_password 返回明确提示）
//! - Pan：文件列表 / 分享解析 / 转存 / 直链（Bearer 认证，无需 x-signature，抓包确认）
//! - 分享列目录允许游客（匿名调用不写 Authorization）；取直链/转存要求登录。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use base64::Engine as _;
use serde_json::{Value, json};

use crate::db::XunleiAccount;
use crate::share_link::{CloudFile, DownloadLink, QuotaInfo, ShareSession};

/// 迅雷 App User-Agent（对齐 XunleiConstants.APP_UA）。
pub const APP_UA: &str = "ANDROID-com.xunlei.downloadprovider/8.31.0.9726 netWorkType/5G appid/40 deviceName/Xiaomi_M2004j7ac deviceModel/M2004J7AC OSVersion/12 protocolVersion/301 platformVersion/10 sdkVersion/512000 Oauth2Client/0.9 (Linux 4_14_186-perf-gddfs8vbb238b) (JAVA 0)";

/// 浏览器 UA（Web 端 pan 请求）。
pub const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36";

/// 登录 / 验证码 / Token 主机。
pub const AUTH_BASE: &str = "https://xluser-ssl.xunlei.com";

/// 文件 / 分享 / 下载主机。
pub const PAN_BASE: &str = "https://api-pan.xunlei.com";

/// Web 端公开凭据（文档推荐，可正常换 Token）。
pub const CLIENT_ID: &str = "Xp6pAdwyJv9sQuoN";
pub const CLIENT_SECRET: &str = "standard_a@api#";

/// App 端凭据（官方 app 抓包，/v1/auth/signin/token 换 token 用）。
pub const APP_CLIENT_ID: &str = "Xp6vsxz_7IYVw2BB";
pub const APP_CLIENT_SECRET: &str = "Xp6vsy4tN9toTVdMSpomVdXpRmES";

/// Android 端身份（captcha_sign 计算用，alist 验证与 MoePal 抓包一致）。
pub const APP_CLIENT_VERSION: &str = "8.31.0.9726";
pub const APP_PACKAGE_NAME: &str = "com.xunlei.downloadprovider";

/// Android 端 captcha 盐（10 个，alist 源码确认，活体验证通过）。
pub const CAPTCHA_SALTS: [&str; 10] = [
    "9uJNVj/wLmdwKrJaVj/omlQ",
    "Oz64Lp0GigmChHMf/6TNfxx7O9PyopcczMsnf",
    "Eb+L7Ce+Ej48u",
    "jKY0",
    "ASr0zCl6v8W4aidjPK5KHd1Lq3t+vBFf41dqv5+fnOd",
    "wQlozdg6r1qxh0eRmt3QgNXOvSZO6q/GXK",
    "gmirk+ciAvIgA/cxUUCema47jr/YToixTT+Q6O",
    "5IiCoM9B1/788ntB",
    "P07JH0h6qoM6TSUAK2aL9T5s2QBVeY9JWvalf",
    "+oK0AN",
];

// ---------- 设备标识（fallback 官方指纹，正常情况下由设备指纹动态生成） ----------
pub const DEVICE_ID: &str = "78a70629a2b17d0b4302317ffa94807a";
pub const PEER_ID: &str = "92df4c42e0926ff55f1c605ebe4c3754";
pub const DEVICE_SIGN: &str = "div101.78a70629a2b17d0b4302317ffa94807a31491e163e795b39e798ed33ae58858b";

// ---------- 登录端点 ----------
pub const CAPTCHA_INIT_URL: &str = "https://xluser-ssl.xunlei.com/v1/shield/captcha/init";
pub const REFRESH_URL: &str = "https://xluser-ssl.xunlei.com/v1/auth/token";
pub const TOKEN_URL: &str = "https://xluser-ssl.xunlei.com/v1/auth/signin/token";

// ---------- Pan 端点 ----------
pub const FILES_URL: &str = "https://api-pan.xunlei.com/drive/v1/files";
pub const SHARE_URL: &str = "https://api-pan.xunlei.com/drive/v1/share";
pub const SHARE_DETAIL_URL: &str = "https://api-pan.xunlei.com/drive/v1/share/detail";
pub const RESTORE_URL: &str = "https://api-pan.xunlei.com/drive/v1/share/restore";
pub const TASKS_URL: &str = "https://api-pan.xunlei.com/drive/v1/tasks";
pub const TEMP_DIR_NAME: &str = "YunX临时转存";
pub const MOVE_URL: &str = "https://api-pan.xunlei.com/drive/v1/files:batchMove";
pub const TRASH_URL: &str = "https://api-pan.xunlei.com/drive/v1/files:batchTrash";

/// 个人网盘列表翻页上限：100 页 × 100 条 = 1 万项封顶（服务端异常时必须能停下来）。
const MAX_FILE_PAGES: usize = 100;

// ---------------------------------------------------------------------------
// 网页登录凭据常量（XunleiWebCredential.kt）
// ---------------------------------------------------------------------------

/// 网页版 OAuth client_id（抓包自 pan.xunlei.com，与 App 端 Xp6vsxz_7IYVw2BB 不同）。
/// 网页 token 只能用这个 client_id 刷新，且**不需要** client_secret。
pub const WEB_OAUTH_CLIENT_ID: &str = "Xqp0kJBXWhwaTpB6";

/// 落库时写入的认证方式：网页 token 的刷新路径与 App token 不同。
pub const WEB_AUTH_TYPE: &str = "webToken";

/// 网页版桌面 UA（网页 token 的刷新请求必须带，否则被风控拒绝）。
pub const DESKTOP_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 与 DESKTOP_UA 配套的客户端提示头（版本号必须与 UA 里的 Chrome 大版本一致）。
pub const DESKTOP_SEC_CH_UA: &str = "\"Google Chrome\";v=\"131\", \"Chromium\";v=\"131\", \"Not_A Brand\";v=\"24\"";
pub const DESKTOP_SEC_CH_UA_MOBILE: &str = "?0";
pub const DESKTOP_SEC_CH_UA_PLATFORM: &str = "\"Windows\"";

/// 网页版 captcha 签名参数（与 App 通道**不是一套**：版本强制更新、9 条盐随 bundle 轮换）。
const WEB_CLIENT_VERSION: &str = "1.93.10";
const WEB_PACKAGE_NAME: &str = "pan.xunlei.com";
const WEB_SIGN_HOST: &str = "pan.xunlei.com";
const WEB_ALG_VERSION: &str = "1";

/// 9 条盐，顺序敏感（来自网页版 public-key 链）。
const WEB_CAPTCHA_SALTS: [&str; 9] = [
    "DVM8BRQfJWDsIE0JbH5GCUM0z0jU1yGymBTj4Eyloazv1F+w0G7ig",
    "T",
    "a1fUxfjOO1/dW++DpGupRgw9P93L",
    "aktKbp+/lQc3MvlMHIupt65LjAgJOL6ttMFvTKK+7+WKubSf9rT",
    "SB/ne9FQUnQmWz4Wuv9KqKfGOBOCUubpHpECxOHfD4hNoMclYA2Yq",
    "sOZFBQ8IMFy3OFjAIf/eA65iqFvS9TIKzLyrhiT6",
    "ZhJdLgL7MGh2GanboB0yk",
    "Osf",
    "v",
];

/// 网页 captcha_token 的保守有效期：服务端 expires_in=300s，页面本身再提前 30s 视为过期。
const WEB_CAPTCHA_TOKEN_TTL_MS: i64 = 270_000;

// ---------------------------------------------------------------------------
// JSON / URL 小工具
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

/// java.net.URLEncoder.encode(s, "UTF-8") 对应物。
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

fn now_millis() -> i64 {
    crate::db::now_millis()
}

fn now_secs() -> i64 {
    now_millis() / 1000
}

// ---------------------------------------------------------------------------
// 设备指纹（XunleiDeviceFingerprint.kt：动态生成 + KV 持久化）
// ---------------------------------------------------------------------------

/// devicesign 计算常量（与文档 §8 / alist 一致）。
const FP_PACKAGE_NAME: &str = "com.xunlei.downloadprovider";
const FP_APPID: &str = "40";
const FP_APP_KEY: &str = "34a062aaa22f906fca4fefe9fb3a3021";

/// peer_id / device_sign 仅登录请求体（baseLoginBody）使用；密码登录通道未接入前保留持久化语义。
#[derive(Clone)]
#[allow(dead_code)]
struct Fingerprint {
    device_id: String,
    peer_id: String,
    device_sign: String,
}

/// 指纹单例：首次使用时从 KV（"xunlei_fp"）恢复；没有则生成并持久化（进程重启不重新生成）。
fn fingerprint() -> Fingerprint {
    static FP: OnceLock<Mutex<Fingerprint>> = OnceLock::new();
    let cell = FP.get_or_init(|| {
        let store = crate::kv::named("xunlei_fp");
        let (device_id, peer_id, device_sign) = match store.get("device_id").filter(|s| !s.is_empty()) {
            Some(id) => (
                id,
                store.get("peer_id").filter(|s| !s.is_empty()).unwrap_or_else(|| PEER_ID.to_string()),
                store.get("device_sign").filter(|s| !s.is_empty()).unwrap_or_else(|| DEVICE_SIGN.to_string()),
            ),
            None => {
                // 首次：生成唯一设备指纹并持久化（开源分发后每台设备独立指纹，避免连带封禁）
                let new_id = random_hex(32);
                let new_peer = random_hex(32);
                let new_sign = build_device_sign(&new_id);
                store.put("device_id", &new_id);
                store.put("peer_id", &new_peer);
                store.put("device_sign", &new_sign);
                (new_id, new_peer, new_sign)
            }
        };
        Mutex::new(Fingerprint { device_id, peer_id, device_sign })
    });
    cell.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// devicesign：div101.{deviceId}{md5(sha1(deviceId + package_name + appid + app_key))}。
fn build_device_sign(id: &str) -> String {
    let base = format!("{id}{FP_PACKAGE_NAME}{FP_APPID}{FP_APP_KEY}");
    let sha1 = crate::security::sha1_hex(base.as_bytes());
    let md5 = crate::security::md5_hex(sha1.as_bytes());
    format!("div101.{id}{md5}")
}

fn random_hex(len: usize) -> String {
    crate::security::random_bytes(len.div_ceil(2))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
        .chars()
        .take(len)
        .collect()
}

/// 持久设备指纹（进程重启不变，降低登录风控）。
pub fn device_fingerprint() -> String {
    fingerprint().device_id
}

#[allow(dead_code)]
fn peer_id() -> String {
    fingerprint().peer_id
}

#[allow(dead_code)]
fn device_sign() -> String {
    fingerprint().device_sign
}

/// 游客模式自造的设备标识（迅雷请求需要 X-Device-Id；未登录时进程内复用，不落库）。
fn guest_device_id() -> String {
    static GUEST: OnceLock<String> = OnceLock::new();
    GUEST.get_or_init(random_hex_32).clone()
}

fn random_hex_32() -> String {
    random_hex(32)
}

// ---------------------------------------------------------------------------
// JWT / captcha 签名
// ---------------------------------------------------------------------------

/// 解析 JWT 的 payload 段（URL-safe base64，无填充）；非法返回 None。
fn jwt_payload(token: &str) -> Option<Value> {
    let seg = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(seg.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 解析 JWT 的 exp（秒）；解析失败返回 0。
pub fn jwt_exp(token: &str) -> i64 {
    jwt_payload(token).map(|p| j_long(&p, "exp")).unwrap_or(0)
}

/// 从 JWT 中解析 sub（用户 ID）。
fn jwt_sub(token: &str) -> String {
    jwt_payload(token).map(|p| j_str(&p, "sub")).unwrap_or_default()
}

/// 当前用户 ID 缓存（captcha/init 的 meta 需要；空 user_id 会得到降级 token）。
fn current_user_id() -> String {
    current_user_id_cell().lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn cache_user_id(access_token: &str) {
    let mut cell = current_user_id_cell().lock().unwrap_or_else(|e| e.into_inner());
    if cell.is_empty() {
        *cell = jwt_sub(access_token);
    }
}

fn current_user_id_cell() -> &'static Mutex<String> {
    static CELL: OnceLock<Mutex<String>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(String::new()))
}

/// 当前有效 access_token（401 自动刷新后更新；pan 请求优先使用，避免闭包仍用旧值）。
fn current_access_token() -> String {
    current_access_token_cell().lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn set_current_access_token(token: &str) {
    *current_access_token_cell().lock().unwrap_or_else(|e| e.into_inner()) = token.to_string();
}

fn current_access_token_cell() -> &'static Mutex<String> {
    static CELL: OnceLock<Mutex<String>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(String::new()))
}

/// captcha_sign：client_id+client_version+package_name+device_id+timestamp_ms →
/// 10 层 md5(raw+salt)，前缀 "1."（alist 算法已验证）。
fn build_captcha_sign(device_id: &str, ts_ms: &str) -> String {
    let mut h = format!("{APP_CLIENT_ID}{APP_CLIENT_VERSION}{APP_PACKAGE_NAME}{device_id}{ts_ms}");
    for salt in CAPTCHA_SALTS {
        h = crate::security::md5_hex(format!("{h}{salt}").as_bytes());
    }
    format!("1.{h}")
}

/// 网页版 captcha_sign：`raw = client_id + version + host + device_id + timestamp_ms`
/// → 9 层 md5(raw + salt)，前缀 "1."。
/// 与 App 通道的区别：App 是 10 层、raw 里放 package_name；网页是 9 层、raw 里放 host。
pub fn compute_web_captcha_sign(device_id: &str, timestamp_ms: i64) -> String {
    let mut h = format!("{WEB_OAUTH_CLIENT_ID}{WEB_CLIENT_VERSION}{WEB_SIGN_HOST}{device_id}{timestamp_ms}");
    for salt in WEB_CAPTCHA_SALTS {
        h = crate::security::md5_hex(format!("{h}{salt}").as_bytes());
    }
    format!("{WEB_ALG_VERSION}.{h}")
}

/// 一次 captcha/init 的结果：token + 过期时间。
/// ★ 必须带过期时间：网页 token 只有 300s，缓存里拿死 token 去请求会先吃一次 captcha_invalid。
#[derive(Clone, Debug)]
pub struct PanCaptcha {
    pub token: String,
    pub expires_at_ms: i64,
}

impl PanCaptcha {
    fn is_valid(&self) -> bool {
        !self.token.is_empty() && self.expires_at_ms > now_millis()
    }
}

/// 网页签名换 captcha 的结果。
/// ★ 必须区分「签名被拒（盐/版本轮换）」与「client_id 配错」：后者回退网页会话也救不回来。
#[derive(Debug)]
enum WebCaptchaInit {
    Ok(PanCaptcha),
    ClientIdMismatch,
    Failed,
}

// ---------------------------------------------------------------------------
// 进程内状态
// ---------------------------------------------------------------------------

/// 刷新出的 captcha（按设备号缓存：不同账号的 captcha 不能串用，App 通道与网页通道的
/// client_id 也不同，串用会直接得到 client_id not match）。
fn refreshed_captchas() -> &'static Mutex<HashMap<String, PanCaptcha>> {
    static MAP: OnceLock<Mutex<HashMap<String, PanCaptcha>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// shareId → 提取码（转存时仍需携带）。
fn pass_codes() -> &'static Mutex<HashMap<String, String>> {
    static MAP: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

// ---------------------------------------------------------------------------
// 账号与身份（XunleiResolveRepository 的 provider 装配对应物）
// ---------------------------------------------------------------------------

fn primary_account() -> Option<XunleiAccount> {
    crate::db::global().xunlei_primary()
}

/// token 过期自动刷新：refresh_token 换新并持久化（deviceId/captchaToken 保持不变）。
async fn refresh_token_provider(device_id: &str) -> Option<(String, String)> {
    let acc = primary_account()?;
    if acc.refresh_token.is_empty() {
        return None;
    }
    let refreshed = refresh_token(&acc.refresh_token, device_id, &acc.auth_type).await?;
    let (at, rt) = (refreshed.0.clone(), refreshed.1.clone());
    let mut updated = acc;
    updated.access_token = at;
    updated.refresh_token = rt;
    updated.updated_at = now_millis();
    let _ = crate::db::global().xunlei_upsert(&updated);
    Some(refreshed)
}

/// 用 refresh_token 刷新 access_token（OAuth2 refresh_token）。
/// 网页登录（authType=="webToken"）的 token 与 App token **不是同一套 OAuth 客户端**——
/// 网页 token 只能用网页 client_id 刷新（JSON + 桌面 UA + Origin/Referer，且不带 client_secret）。
async fn refresh_token(refresh_token: &str, device_id: &str, auth_type: &str) -> Option<(String, String)> {
    let web = auth_type == WEB_AUTH_TYPE;
    let client = crate::http::api_client().await;
    let resp = if web {
        let body = json!({
            "grant_type": "refresh_token",
            "client_id": WEB_OAUTH_CLIENT_ID,
            "refresh_token": refresh_token,
        });
        client
            .post(REFRESH_URL)
            .header("Content-Type", "application/json")
            .header("X-Device-Id", device_id)
            .header("X-Client-Id", WEB_OAUTH_CLIENT_ID)
            .header("Origin", "https://pan.xunlei.com")
            .header("Referer", "https://pan.xunlei.com/")
            .header("User-Agent", DESKTOP_UA)
            // 桌面 UA 必须同步这套 client hints：只改 UA 不同步 Sec-CH-UA 会被判成移动端而冲突
            .header("Sec-Ch-Ua", DESKTOP_SEC_CH_UA)
            .header("Sec-Ch-Ua-Mobile", DESKTOP_SEC_CH_UA_MOBILE)
            .header("Sec-Ch-Ua-Platform", DESKTOP_SEC_CH_UA_PLATFORM)
            .body(body.to_string())
            .send()
            .await
    } else {
        let body = format!(
            "grant_type=refresh_token&client_id={APP_CLIENT_ID}&client_secret={APP_CLIENT_SECRET}&refresh_token={}",
            url_encode(refresh_token)
        );
        client
            .post(REFRESH_URL)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("X-Device-Id", device_id)
            .body(body)
            .send()
            .await
    }
    .ok()?;
    let json: Value = serde_json::from_str(&resp.text().await.ok()?).ok()?;
    parse_token_pair(&json)
}

/// 换 token 响应解析（access_token/accessToken 双字段兼容；纯函数，可单测）。
fn parse_token_pair(json: &Value) -> Option<(String, String)> {
    let at = {
        let s = j_str(json, "access_token");
        if s.is_empty() { j_str(json, "accessToken") } else { s }
    };
    if at.is_empty() {
        return None;
    }
    let rt = {
        let s = j_str(json, "refresh_token");
        if s.is_empty() { j_str(json, "refreshToken") } else { s }
    };
    Some((at, rt))
}

/// token 即将过期（<60s）或已过期时，用 refresh_token 自动刷新（导入恢复后旧 token 过期也适用）。
async fn ensure_fresh_token() -> crate::ApiResult<()> {
    let Some(acc) = primary_account() else {
        return Ok(());
    };
    let exp = jwt_exp(&acc.access_token);
    if exp > 0 && exp - now_secs() > 60 {
        return Ok(());
    }
    // 刷新失败（refresh_token 被轮换/过期）→ 抛明确错误引导重新登录，而不是继续发无效请求
    if refresh_token_provider(&acc.device_id).await.is_none() {
        return Err("迅雷登录已过期，请重新登录".into());
    }
    Ok(())
}

/// 取 access_token 并缓存 user_id。
async fn access_token_or_err() -> crate::ApiResult<String> {
    ensure_fresh_token().await?;
    let acc = primary_account().ok_or("请先登录迅雷网盘")?;
    cache_user_id(&acc.access_token);
    Ok(acc.access_token)
}

/// 列表用 token：未登录返回空串 ⇒ 走**匿名分享接口**（带 Authorization 反而被判 unauthenticated）。
async fn access_or_empty() -> crate::ApiResult<String> {
    if primary_account().is_none() {
        Ok(String::new())
    } else {
        access_token_or_err().await
    }
}

fn device_id_or_guest() -> String {
    primary_account()
        .map(|a| a.device_id)
        .filter(|d| !d.is_empty())
        .unwrap_or_else(guest_device_id)
}

fn device_id_or_err() -> crate::ApiResult<String> {
    primary_account()
        .map(|a| a.device_id)
        .filter(|d| !d.is_empty())
        .ok_or_else(|| "缺少设备标识".to_string())
}

fn captcha_of_primary() -> String {
    primary_account().map(|a| a.captcha_token).unwrap_or_default()
}

/// 一次请求的身份：access_token + 设备指纹 + captcha_token（三者必须属于同一个账号）。
#[derive(Clone)]
struct Identity {
    token: String,
    device_id: String,
    captcha: String,
}

/// 解析本次请求该用哪个账号的身份：
/// - credential 为空 = 主账号语义（含 token 过期自动刷新）；
/// - 非空 = 多账号下载指定的某个账号 ⇒ 用它自己的 token + 设备指纹 + captcha_token
///   （该账号的 token 过期只能靠用户重新登录它，不做刷新——刷新会改到别的账号那一行）。
async fn identity_for(credential: &str) -> crate::ApiResult<Identity> {
    if credential.trim().is_empty() {
        return Ok(Identity {
            token: access_token_or_err().await?,
            device_id: device_id_or_guest(),
            captcha: captcha_of_primary(),
        });
    }
    let accounts = crate::db::global().xunlei_accounts().unwrap_or_default();
    if let Some(acc) = accounts.iter().find(|a| a.access_token == credential) {
        cache_user_id(&acc.access_token);
        return Ok(Identity {
            token: acc.access_token.clone(),
            device_id: acc.device_id.clone(),
            captcha: acc.captcha_token.clone(),
        });
    }
    Ok(Identity {
        token: access_token_or_err().await?,
        device_id: device_id_or_err()?,
        captcha: captcha_of_primary(),
    })
}

// ---------------------------------------------------------------------------
// 网页账号 captcha（XunleiAccountRepository.refreshWebCaptcha 的落地实现）
// ---------------------------------------------------------------------------

/// 网页账号取 captcha：本地 9 盐签名现换 token（几百毫秒）。
/// 只有主账号且确实是网页登录才处理：网页会话只有一份，拿它去刷别的账号会把 captcha 串用。
/// 返回 Ok(None) = 非网页账号（调用方继续走 App 通道 captcha_sign 重签）。
async fn refresh_web_captcha(device_id: &str, action: &str) -> crate::ApiResult<Option<PanCaptcha>> {
    let Some(main) = primary_account() else {
        return Ok(None);
    };
    if main.auth_type != WEB_AUTH_TYPE {
        return Ok(None);
    }
    let by_device = crate::db::global()
        .xunlei_accounts()
        .unwrap_or_default()
        .into_iter()
        .find(|a| a.device_id == device_id);
    // 指定的是另一个账号的设备号：这份网页会话不属于它，不能拿主账号 captcha 顶替
    if let Some(by_device) = by_device
        && by_device.id != main.id
    {
        return Ok(None);
    }
    match init_web_captcha(device_id, action).await {
        WebCaptchaInit::Ok(captcha) => Ok(Some(captcha)),
        // 签名没问题但 client_id 对不上：网页会话同样只认网页 client_id，回退只会白等十几秒
        WebCaptchaInit::ClientIdMismatch => Err("验证码与当前登录方式不匹配，请重新登录迅雷网页版".into()),
        // 盐/版本轮换导致签名被拒：Kotlin 版此处回退无头网页会话（JCEF）；
        // 纯 Rust 核心没有内嵌浏览器通道，按「会话已失效」报错引导重新粘贴凭据
        WebCaptchaInit::Failed => Err("迅雷网页登录已过期，请在迅雷登录页重新登录".into()),
    }
}

/// 网页通道 captcha/init：本地用网页 9 盐签名换 token（不依赖隐藏浏览器）。
async fn init_web_captcha(device_id: &str, action: &str) -> WebCaptchaInit {
    let ts = now_millis();
    let sign = compute_web_captcha_sign(device_id, ts);
    let body = json!({
        "client_id": WEB_OAUTH_CLIENT_ID,
        "action": action,
        "device_id": device_id,
        "meta": {
            "username": "",
            "phone_number": "",
            "email": "",
            "package_name": WEB_PACKAGE_NAME,
            "client_version": WEB_CLIENT_VERSION,
            "captcha_sign": sign,
            "timestamp": ts.to_string(),
            "user_id": current_user_id(),
        },
    });
    let client = crate::http::api_client().await;
    let Ok(resp) = client
        .post(CAPTCHA_INIT_URL)
        .header("Accept", "*/*")
        .header("Content-Type", "text/plain;charset=UTF-8")
        .header("Origin", "https://pan.xunlei.com")
        .header("Referer", "https://pan.xunlei.com/")
        .header("User-Agent", DESKTOP_UA)
        .body(body.to_string())
        .send()
        .await
    else {
        return WebCaptchaInit::Failed;
    };
    let Ok(json) = serde_json::from_str::<Value>(&resp.text().await.unwrap_or_default()) else {
        return WebCaptchaInit::Failed;
    };
    if json.to_string().contains("client_id not match") {
        return WebCaptchaInit::ClientIdMismatch;
    }
    let token = j_str(&json, "captcha_token");
    if token.is_empty() {
        WebCaptchaInit::Failed
    } else {
        WebCaptchaInit::Ok(PanCaptcha {
            token,
            expires_at_ms: ts + WEB_CAPTCHA_TOKEN_TTL_MS,
        })
    }
}

/// 用请求对应 action + 正确 captcha_sign 初始化 captcha（pan 专用，alist 算法已验证）。
async fn init_pan_captcha(device_id: &str, action: &str, old_token: &str) -> Option<String> {
    let ts = now_millis().to_string();
    let sign = build_captcha_sign(device_id, &ts);
    let body = json!({
        "client_id": APP_CLIENT_ID,
        "action": action,
        "device_id": device_id,
        "redirect_uri": "xlaccsdk01://xunlei.com/callback?state=harbor",
        "meta": {
            "client_version": APP_CLIENT_VERSION,
            "package_name": APP_PACKAGE_NAME,
            "timestamp": ts,
            "captcha_sign": sign,
            "user_id": current_user_id(), // 真实 user_id，空会得到降级 token（POST 类接口拒绝）
        },
        "captcha_token": old_token,
    });
    let client = crate::http::api_client().await;
    let resp = client
        .post(CAPTCHA_INIT_URL)
        .header("User-Agent", APP_UA)
        .header("Accept", "application/json;charset=UTF-8")
        .header("Content-Type", "application/json")
        .header("X-Client-Id", APP_CLIENT_ID)
        .header("X-Device-Id", device_id)
        .header("X-Client-Version", APP_CLIENT_VERSION)
        .body(body.to_string())
        .send()
        .await
        .ok()?;
    let json: Value = serde_json::from_str(&resp.text().await.ok()?).ok()?;
    let token = j_str(&json, "captcha_token");
    (!token.is_empty()).then_some(token)
}

// ---------------------------------------------------------------------------
// Pan 请求（Bearer + 设备 + captcha 头；抓包确认无 x-signature）
// ---------------------------------------------------------------------------

struct PanCallSpec<'a> {
    method: &'a str,
    url: &'a str,
    body: Option<String>,
    /// 登录态 token；空 = 游客模式：**不写 Authorization 头** —— 迅雷分享接口允许匿名访问，
    /// 但带上失效的 `Bearer ` 反而会被服务端判成 unauthenticated。
    access_token: String,
    device_id: String,
    captcha_token: String,
    action: &'a str,
    anonymous: bool,
    prefer_cached: bool,
}

async fn pan_send(spec: &PanCallSpec<'_>, captcha_token: &str) -> crate::ApiResult<reqwest::Response> {
    let client = crate::http::api_client().await;
    let method = reqwest::Method::from_bytes(spec.method.as_bytes()).unwrap_or(reqwest::Method::GET);
    let mut req = client
        .request(method, spec.url)
        .header("User-Agent", WEB_UA)
        .header("X-Device-Id", &spec.device_id)
        .header("X-Client-Version", APP_CLIENT_VERSION)
        .header("Content-Type", "application/json")
        .header("Origin", "https://pan.xunlei.com")
        .header("Referer", "https://pan.xunlei.com/");
    if !spec.access_token.is_empty() {
        // 登录态优先用刷新后的 currentAccessToken；prefer_cached=false 时只认传入的 token
        let bearer = if spec.prefer_cached {
            let cached = current_access_token();
            if cached.is_empty() { spec.access_token.clone() } else { cached }
        } else {
            spec.access_token.clone()
        };
        req = req.header("Authorization", format!("Bearer {bearer}"));
    }
    if !captcha_token.is_empty() {
        req = req.header("X-Captcha-Token", captcha_token);
    }
    match (&spec.body, spec.method) {
        (Some(b), _) => req = req.body(b.clone()),
        (None, "GET") => {}
        (None, _) => req = req.body("{}"),
    }
    req.send().await.map_err(|e| e.to_string())
}

/// pan 请求的错误信息（纯函数，可单测）：error_description → message → error → 「请求失败」。
fn pan_error_message(json: &Value) -> String {
    let msg = {
        let m = j_str(json, "error_description");
        if m.is_empty() { j_str(json, "message") } else { m }
    };
    let msg = {
        let m2 = if msg.is_empty() { j_str(json, "error") } else { msg };
        m2
    };
    if msg.is_empty() { "请求失败".into() } else { msg }
}

/// pan 请求带验证码自动刷新重试：失败 captcha_invalid → 用旧 token 换新 token → 重试一次。
/// 游客模式（anonymous）既不带验证码、也不尝试刷新 token / 重试验证码，把服务端真实错误抛给上层。
async fn pan_call(spec: &PanCallSpec<'_>) -> crate::ApiResult<Value> {
    // 网页账号的 captcha 只有 300s：缓存里过期的绝不再用，直接换新的（本地签名，几百毫秒）
    let mut token = if spec.anonymous {
        spec.captcha_token.clone()
    } else {
        let cached = refreshed_captchas()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&spec.device_id)
            .filter(|c| c.is_valid())
            .cloned();
        match cached {
            Some(c) => c.token,
            None => match refresh_web_captcha(&spec.device_id, spec.action).await? {
                Some(c) => {
                    refreshed_captchas()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(spec.device_id.clone(), c.clone());
                    c.token
                }
                None => spec.captcha_token.clone(),
            },
        }
    };
    for attempt in 0..2 {
        let resp = pan_send(spec, &token).await?;
        let status = resp.status().as_u16();
        let body = resp.text().await.map_err(|e| e.to_string())?;
        if body.is_empty() {
            return Err("请求失败：响应为空".into());
        }
        let json: Value = serde_json::from_str(&body).map_err(|_| format!("响应解析失败（HTTP {status}）"))?;
        if !(200..300).contains(&status) || json.get("error").is_some() {
            let err = j_str(&json, "error");
            // access_token 过期（401/unauthenticated）：refresh_token 换新 → 重新 init captcha → 重试
            if !spec.anonymous && (status == 401 || err == "unauthenticated") && attempt == 0 {
                if let Some(refreshed) = refresh_token_provider(&spec.device_id).await {
                    set_current_access_token(&refreshed.0);
                    let new_captcha = match refresh_web_captcha(&spec.device_id, spec.action).await? {
                        Some(c) => Some(c),
                        None => init_pan_captcha(&spec.device_id, spec.action, &token)
                            .await
                            .map(|t| PanCaptcha { token: t, expires_at_ms: i64::MAX }),
                    };
                    if let Some(c) = new_captcha {
                        refreshed_captchas()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(spec.device_id.clone(), c.clone());
                        token = c.token;
                        continue;
                    }
                }
            }
            if !spec.anonymous && err == "captcha_invalid" && attempt == 0 {
                // client_id 配错：回退网页会话也救不回来（网页会话同样只认网页 client_id）
                if json.to_string().contains("client_id not match") {
                    return Err("验证码与当前登录方式不匹配，请重新登录迅雷网页版".into());
                }
                let new_captcha = match refresh_web_captcha(&spec.device_id, spec.action).await? {
                    Some(c) => Some(c),
                    None => init_pan_captcha(&spec.device_id, spec.action, &token)
                        .await
                        .map(|t| PanCaptcha { token: t, expires_at_ms: i64::MAX }),
                };
                if let Some(c) = new_captcha {
                    refreshed_captchas()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(spec.device_id.clone(), c.clone());
                    token = c.token;
                    continue;
                }
            }
            return Err(pan_error_message(&json));
        }
        // 返回 data；无 data 包裹时（如网页通道 about）返回整个 JSON
        return Ok(json.get("data").filter(|d| d.is_object()).cloned().unwrap_or(json));
    }
    Err("验证码刷新后仍失败".into())
}

/// 校验一个 access_token 是否真的能用（网页登录落库前调用）：
/// 打一次真实的云盘接口（GET /drive/v1/about）再决定要不要落库。
/// 该接口的返回结构随通道不同：App 通道包在 data 里，网页通道是**顶层** kind/quota，两种都接受。
async fn verify_access_token(access_token: &str, device_id: &str, captcha_token: &str) -> bool {
    if access_token.is_empty() {
        return false;
    }
    let spec = PanCallSpec {
        method: "GET",
        url: &format!("{PAN_BASE}/drive/v1/about"),
        body: None,
        access_token: access_token.to_string(),
        device_id: device_id.to_string(),
        captcha_token: captcha_token.to_string(),
        action: "GET:/drive/v1/about",
        anonymous: false,
        // 必须校验传入的这个 token：缓存里的 currentAccessToken 属于上一次登录
        prefer_cached: false,
    };
    let Ok(resp) = pan_send(&spec, captcha_token).await else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    let Ok(json) = serde_json::from_str::<Value>(&resp.text().await.unwrap_or_default()) else {
        return false;
    };
    json.get("data").is_some() || j_str(&json, "kind") == "drive#about"
}

// ---------------------------------------------------------------------------
// Pan 数据接口
// ---------------------------------------------------------------------------

/// 个人网盘单页列表 URL（纯函数，可单测）：
/// parent_id 空=根目录；limit=100；with_audit=true；filters 为回收站过滤（URL 编码 JSON）。
fn files_page_url(parent_id: &str, page_token: &str) -> String {
    let filters = url_encode(r#"{"trashed":{"eq":false}}"#);
    format!("{FILES_URL}?parent_id={parent_id}&page_token={}&limit=100&with_audit=true&filters={filters}", url_encode(page_token))
}

/// 文件数组解析（kind=="drive#folder" 为目录）。
fn parse_file_array(array: Option<&Value>) -> Vec<CloudFile> {
    let arr = array.and_then(Value::as_array).cloned().unwrap_or_default();
    arr.iter()
        .map(|item| CloudFile {
            fid: j_str(item, "id"),
            fname: j_str(item, "name"),
            fsize: j_long(item, "size"),
            isdir: j_str(item, "kind") == "drive#folder",
            pdir_fid: j_str(item, "parent_id"),
            fid_token: String::new(),
            modify_time: j_str(item, "modified_time"),
            source_fid: String::new(),
        })
        .collect()
}

/// 一页文件列表结果。
#[derive(Clone)]
struct FilePage {
    files: Vec<CloudFile>,
    next_page_token: String,
}

/// 分页聚合（纯逻辑，可单测；对应 getFiles 的循环）：
/// 只用 next_page_token 判定是否还有下一页（整页重复不等于末页）；按 fid 去重；
/// 空 fid 的异常数据保留（不能互相覆盖）；100 页封顶；空目录返回 None。
async fn aggregate_file_pages<F, Fut>(mut fetch: F) -> Option<Vec<CloudFile>>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Option<FilePage>>,
{
    let mut all = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut page_token = String::new();
    let mut pages = 0usize;
    while pages < MAX_FILE_PAGES {
        let page = fetch(page_token.clone()).await?;
        for file in page.files {
            if !file.fid.is_empty() && !seen.insert(file.fid.clone()) {
                continue;
            }
            all.push(file);
        }
        pages += 1;
        page_token = page.next_page_token;
        if page_token.is_empty() {
            break;
        }
    }
    // 触顶仍有游标：目录还没翻完，只返回了已拉到的部分（与安卓上游一致按上限截断，不抛错）
    if all.is_empty() {
        None
    } else {
        Some(all)
    }
}

/// 文件列表（个人网盘，parent_id 为空=根目录）。必须翻页：单页最多 limit 条。
async fn get_files(parent_id: &str, id: &Identity) -> crate::ApiResult<Option<Vec<CloudFile>>> {
    Ok(aggregate_file_pages(|page_token| async move {
        let url = files_page_url(parent_id, &page_token);
        let spec = id.spec_dyn("GET", &url, None, "GET:/drive/v1/files", false);
        let data = pan_call(&spec).await.ok()?;
        let next = j_str(&data, "next_page_token");
        Some(FilePage {
            files: parse_file_array(data.get("files")),
            // 空串 = 末页（接口约定）；服务端不返回该字段时也按末页处理
            next_page_token: next,
        })
    })
    .await)
}

/// 创建文件夹（个人网盘），返回新文件夹 id（space 必须字符串，数字会 400）。
async fn create_folder(name: &str, parent_id: &str, id: &Identity) -> crate::ApiResult<String> {
    let body = json!({ "kind": "drive#folder", "name": name, "parent_id": parent_id, "space": "" }).to_string();
    let spec = Identity::spec_dyn(id, "POST", FILES_URL, Some(body), "POST:/drive/v1/files", false);
    let data = pan_call(&spec).await?;
    Ok(j_str(&data, "id"))
}

/// 文件详情（返回下载直链 links.application/octet-stream.url）。
async fn get_file_detail(file_id: &str, id: &Identity) -> crate::ApiResult<DownloadLink> {
    let url = format!(
        "{FILES_URL}/{file_id}?_magic=2021&usage=PLAY&thumbnail_size=SIZE_LARGE&with=hdr10&with=subtitle_files&with=task&with=public_share_tag"
    );
    let action = format!("GET:/drive/v1/files/{file_id}");
    let spec = Identity::spec_dyn(id, "GET", &url, None, &action, false);
    let data = pan_call(&spec).await?;
    let url_str = data
        .pointer("/links/application~1octet-stream/url")
        .map(|v| match v {
            Value::String(s) => s.clone(),
            _ => String::new(),
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| j_str(&data, "web_content_link"));
    Ok(DownloadLink {
        fid: j_str(&data, "id"),
        filename: j_str(&data, "name"),
        download_url: url_str,
        size: j_long(&data, "size"),
        ..Default::default()
    })
}

/// 迅雷分享解析结果。
struct ShareResult {
    title: String,
    pass_code_token: String,
    next_page_token: String,
}

/// 分享解析（share_id + 可选 pass_code）。提取码状态检查：
/// PASS_CODE_EMPTY / PASS_CODE_ERROR / PASS_CODE_NEED 这三种情况 files 为空且 HTTP 200，
/// 若不识别会被误判为「此目录为空」。游客模式（无 token）走匿名调用。
async fn get_share(
    share_id: &str,
    pass_code: &str,
    access: &str,
    device_id: &str,
    captcha: &str,
    page_token: &str,
) -> crate::ApiResult<(Vec<CloudFile>, ShareResult)> {
    let url = format!(
        "{SHARE_URL}?share_id={share_id}&pass_code={}&limit=100&page_token={}&thumbnail_size=SIZE_SMALL",
        url_encode(pass_code),
        url_encode(page_token)
    );
    let anonymous = access.trim().is_empty();
    let spec = PanCallSpec {
        method: "GET",
        url: &url,
        body: None,
        access_token: access.to_string(),
        device_id: device_id.to_string(),
        captcha_token: captcha.to_string(),
        action: "GET:/drive/v1/share",
        anonymous,
        prefer_cached: true,
    };
    let data = pan_call(&spec).await?;
    match j_str(&data, "share_status").as_str() {
        "PASS_CODE_EMPTY" => return Err("请输入提取码".into()),
        "PASS_CODE_ERROR" => return Err("提取码错误".into()),
        "PASS_CODE_NEED" => return Err("该分享需要提取码".into()),
        _ => {}
    }
    let result = ShareResult {
        title: j_str(&data, "title"),
        pass_code_token: j_str(&data, "pass_code_token"),
        next_page_token: j_str(&data, "next_page_token"),
    };
    Ok((parse_file_array(data.get("files")), result))
}

/// 分享子目录文件列表（share/detail，parent_id + pass_code_token）。
async fn get_share_detail(
    share_id: &str,
    parent_id: &str,
    pass_code_token: &str,
    access: &str,
    device_id: &str,
    captcha: &str,
    page_token: &str,
) -> crate::ApiResult<FilePage> {
    let url = format!(
        "{SHARE_DETAIL_URL}?share_id={share_id}&parent_id={parent_id}&pass_code_token={}&limit=100&page_token={}&thumbnail_size=SIZE_SMALL",
        url_encode(pass_code_token),
        url_encode(page_token)
    );
    let anonymous = access.trim().is_empty();
    let spec = PanCallSpec {
        method: "GET",
        url: &url,
        body: None,
        access_token: access.to_string(),
        device_id: device_id.to_string(),
        captcha_token: captcha.to_string(),
        action: "GET:/drive/v1/share/detail",
        anonymous,
        prefer_cached: true,
    };
    let data = pan_call(&spec).await?;
    Ok(FilePage {
        files: parse_file_array(data.get("files")),
        next_page_token: j_str(&data, "next_page_token"),
    })
}

/// 转存到指定目录（官方同步返回 RESTORE_COMPLETE + trace_file_ids 映射），返回转存后的新文件 id。
async fn restore(
    share_id: &str,
    pass_code_token: &str,
    parent_folder_id: &str,
    file_ids: &[String],
    id: &Identity,
) -> crate::ApiResult<String> {
    let body = json!({
        "share_id": share_id,
        "pass_code_token": pass_code_token,
        "parent_id": parent_folder_id,
        "ancestor_ids": [],
        "file_ids": file_ids,
        "specify_parent_id": true,
    })
    .to_string();
    let spec = Identity::spec_dyn(id, "POST", RESTORE_URL, Some(body), "POST:/drive/v1/share/restore", false);
    let data = pan_call(&spec).await?;
    // params.trace_file_ids 是 JSON 字符串：{"分享文件id":"转存后新id"}
    let trace = data
        .pointer("/params/trace_file_ids")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let mapped = serde_json::from_str::<Value>(trace).ok();
    if let Some(map) = mapped {
        for fid in file_ids {
            let new_id = j_str(&map, fid);
            if !new_id.is_empty() {
                return Ok(new_id);
            }
        }
    }
    let fallback = j_str(&data, "file_id");
    if fallback.is_empty() {
        return Err("转存失败".into());
    }
    Ok(fallback)
}

/// 批量删除文件（转存后的临时文件；直链已自带签名，删除不影响下载）。
async fn batch_delete(ids: &[String], id: &Identity) -> crate::ApiResult<()> {
    let body = json!({ "ids": ids, "space": "" }).to_string();
    let url = format!("{FILES_URL}:batchDelete");
    let spec = Identity::spec_dyn(id, "POST", &url, Some(body), "POST:/drive/v1/files:batchDelete", false);
    pan_call(&spec).await?;
    Ok(())
}

/// 确保「YunX临时转存」目录存在，返回其 id。
async fn ensure_temp_dir(id: &Identity) -> crate::ApiResult<String> {
    let root = get_files("", id).await?.unwrap_or_default();
    if let Some(dir) = root.iter().find(|f| f.isdir && f.fname == TEMP_DIR_NAME) {
        return Ok(dir.fid.clone());
    }
    create_folder(TEMP_DIR_NAME, "", id).await
}

/// 网盘空间详情（GET /drive/v1/about：quota.limit / usage）。
async fn get_quota(id: &Identity) -> crate::ApiResult<QuotaInfo> {
    let url = format!("{PAN_BASE}/drive/v1/about");
    let spec = Identity::spec_dyn(id, "GET", &url, None, "GET:/drive/v1/about", false);
    let data = pan_call(&spec).await?;
    let quota = data.get("quota");
    Ok(QuotaInfo {
        used: quota.map(|q| j_long(q, "usage")).unwrap_or(0),
        total: quota.map(|q| j_long(q, "limit")).unwrap_or(0),
        used_in_trash: quota.map(|q| j_long(q, "usage_in_trash")).unwrap_or(0),
    })
}

/// 重命名（PATCH /drive/v1/files/{id}，body {"name"}）。
async fn rename_file(file_id: &str, name: &str, id: &Identity) -> crate::ApiResult<bool> {
    let body = json!({ "name": name }).to_string();
    let action = format!("PATCH:/drive/v1/files/{file_id}");
    let url = format!("{FILES_URL}/{file_id}");
    let spec = Identity::spec_dyn(id, "PATCH", &url, Some(body), &action, false);
    let data = pan_call(&spec).await?;
    Ok(!j_str(&data, "id").is_empty())
}

/// 移动（batchMove：ids + to.parent_id）。
async fn move_file(file_ids: &[String], to_parent_id: &str, id: &Identity) -> crate::ApiResult<()> {
    let body = json!({
        "ids": file_ids,
        "to": { "parent_id": to_parent_id, "space": "" },
        "space": "",
    })
    .to_string();
    let spec = Identity::spec_dyn(id, "POST", MOVE_URL, Some(body), "POST:/drive/v1/files:batchMove", false);
    pan_call(&spec).await?;
    Ok(())
}

/// 创建分享（POST /drive/v1/share）：share_to=copy；expiration_days "-1"=永久 / 天数；
/// passCode 自定义 4 位提取码（留空则服务端自动生成）。返回 (share_url, pass_code)。
async fn create_share_api(
    file_ids: &[String],
    title: &str,
    expiration_days: &str,
    pass_code: &str,
    id: &Identity,
) -> crate::ApiResult<(String, String)> {
    let title = {
        let t = title.trim();
        if t.is_empty() { "分享文件".to_string() } else { t.to_string() }
    };
    let mut params = json!({
        "subscribe_push": "false",
        "WithPassCodeInLink": "true",
        "with_pass_code_in_link": "true",
    });
    if !pass_code.trim().is_empty() {
        params["pass_code"] = json!(pass_code);
    }
    let body = json!({
        "file_ids": file_ids,
        "share_to": "copy",
        "params": params,
        "title": title,
        "restore_limit": "-1",
        "expiration_days": expiration_days,
    })
    .to_string();
    let spec = Identity::spec_dyn(id, "POST", SHARE_URL, Some(body), "POST:/drive/v1/share", false);
    let data = pan_call(&spec).await?;
    Ok((j_str(&data, "share_url"), j_str(&data, "pass_code")))
}

/// 删除（batchTrash：ids + space，回收站）。
async fn delete_files(file_ids: &[String], id: &Identity) -> crate::ApiResult<()> {
    let body = json!({ "ids": file_ids, "space": "" }).to_string();
    let spec = Identity::spec_dyn(id, "POST", TRASH_URL, Some(body), "POST:/drive/v1/files:batchTrash", false);
    pan_call(&spec).await?;
    Ok(())
}

impl Identity {
    /// 构造一次 pan 调用的请求规格（URL/action 由调用方的局部变量借用）。
    fn spec_dyn<'a>(&'a self, method: &'a str, url: &'a str, body: Option<String>, action: &'a str, anonymous: bool) -> PanCallSpec<'a> {
        PanCallSpec {
            method,
            url,
            body,
            access_token: self.token.clone(),
            device_id: self.device_id.clone(),
            captcha_token: self.captcha.clone(),
            action,
            anonymous,
            prefer_cached: true,
        }
    }
}

// ---------------------------------------------------------------------------
// 网页凭据解析（XunleiWebCredential.parse：三种粘贴形态）
// ---------------------------------------------------------------------------

/// 迅雷网页登录凭据（pan.xunlei.com 的 localStorage 对象）。
#[derive(Debug, Clone, Default)]
pub struct XunleiWebTokens {
    /// 云盘接口用的 access_token（网页版 token）
    pub access_token: String,
    /// 刷新令牌；网页 token 只能配**网页** client_id 刷新
    pub refresh_token: String,
    /// 网页侧 device_id（取自 deviceid Cookie；可能为空，调用方自行兜底）
    pub device_id: String,
    /// 网页侧 captcha_token（可能为空）
    pub captcha_token: String,
    /// 用户 ID（JWT sub / user_id），用于后续换号检测
    pub user_id: String,
    /// 昵称（网页对象里通常没有，可能为空）
    pub nickname: String,
}

/// token 合法性：长度 16~16384、仅 JWT/Base64 允许的字符集、且不是 "null"/"undefined" 占位串。
pub fn is_valid_token(value: &str) -> bool {
    (16..=16384).contains(&value.len())
        && !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '+' | '/' | '=' | '-'))
        && value != "null"
        && value != "undefined"
}

/// 去掉 `Bearer ` 前缀与首尾空白（必须先 trim 再匹配）。
fn strip_bearer(value: &str) -> String {
    let trimmed = value.trim();
    let Some(rest) = trimmed.strip_prefix("Bearer ").or_else(|| trimmed.strip_prefix("bearer ")) else {
        return trimmed.to_string();
    };
    rest.trim().to_string()
}

/// 解析网页登录凭据。支持三种输入：
/// 1. 完整 JSON（localStorage 原文 / 抓包复制）；
/// 2. 被引号包起来的 JSON 字符串（某些工具复制出来是这种）；
/// 3. 裸 access_token（手动粘贴兜底，此时没有 refresh_token，过期后只能重新登录）。
/// 解析失败（含字段校验不过）一律返回 None。
pub fn parse_web_credential(raw: &str) -> Option<XunleiWebTokens> {
    let mut text = raw.trim().to_string();
    if text.is_empty() {
        return None;
    }
    // 形态 2：外层是 JSON 字符串 → 还原成里面的内容
    if text.starts_with('"') {
        if let Ok(unquoted) = serde_json::from_str::<String>(&text) {
            text = unquoted.trim().to_string();
        }
    }
    if text.is_empty() {
        return None;
    }
    // 形态 3：不是 JSON 对象 → 按裸 token 处理
    if !text.starts_with('{') {
        return parse_raw_token(&text);
    }
    let root: Value = serde_json::from_str(&text).ok()?;
    let root = root.as_object()?;
    fields_from(&unwrap_nested(root))
}

/// 裸 token：去掉 `Bearer ` 前缀后过一遍 token 校验，通过就只填 access。
fn parse_raw_token(text: &str) -> Option<XunleiWebTokens> {
    let token = strip_bearer(text);
    is_valid_token(&token).then(|| XunleiWebTokens {
        access_token: token,
        ..Default::default()
    })
}

/// 从「键 → 值」映射里挑出凭据字段（纯逻辑）：
/// 兼容 snake_case 与 camelCase 两种键名；任一 token 非法（长度/字符集不对）即整体判失败——
/// 网页登录过程中会把中间态写进 localStorage，不能当成登录成功。
fn fields_from(fields: &serde_json::Map<String, Value>) -> Option<XunleiWebTokens> {
    let access = pick(fields, &["access_token", "accessToken"]);
    let refresh = pick(fields, &["refresh_token", "refreshToken"]);
    if !access.is_empty() && !is_valid_token(&access) {
        return None;
    }
    if !refresh.is_empty() && !is_valid_token(&refresh) {
        return None;
    }
    if access.is_empty() && refresh.is_empty() {
        return None;
    }
    let captcha = pick(fields, &["captcha_token", "captchaToken"]);
    Some(XunleiWebTokens {
        access_token: access,
        refresh_token: refresh,
        device_id: pick(fields, &["device_id", "deviceId"]),
        captcha_token: if is_valid_token(&captcha) { captcha } else { String::new() },
        user_id: pick(fields, &["user_id", "userId", "sub"]),
        nickname: pick(fields, &["nick_name", "nickname", "name", "user_name"]),
    })
}

/// 兼容嵌套包装：有些版本把 token 包在 `credentials` / `token` / `data` 里（最多两层）。
fn unwrap_nested(root: &serde_json::Map<String, Value>) -> serde_json::Map<String, Value> {
    let mut owned = root.clone();
    for _ in 0..2 {
        let has_token_key = ["access_token", "accessToken", "refresh_token", "refreshToken"]
            .iter()
            .any(|k| owned.contains_key(*k));
        if has_token_key {
            return owned;
        }
        let nested = ["credentials", "token", "data"]
            .iter()
            .find_map(|k| owned.get(*k))
            .and_then(Value::as_object)
            .cloned();
        match nested {
            Some(n) => owned = n,
            None => return owned,
        }
    }
    owned
}

/// 取第一个非空字符串字段（数字也接受；含控制字符的丢弃）。
fn pick(fields: &serde_json::Map<String, Value>, keys: &[&str]) -> String {
    for key in keys {
        let Some(value) = fields.get(*key) else { continue };
        let text = match value {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        if text.is_empty() || text.bytes().any(|b| b < 0x20 || b == 0x7f) {
            continue;
        }
        return text;
    }
    String::new()
}

// ---------------------------------------------------------------------------
// 迅雷中文口令（XunleiKouling.kt：纯逻辑 + jump 接口）
// ---------------------------------------------------------------------------

/// 口令 → 分享链接的跳转接口。
pub const JUMP_API: &str = "https://api-shoulei-ssl.xunlei.com/xlppc.searcher.api/jump";

/// 接口来源标识：服务端按渠道校验，缺了拿不到 `share_page`。
/// UA 需带 Thunder/TBC 标识（普通浏览器 UA 会走到搜索页而非分享页）。
pub const KOULING_ORIGIN: &str = "https://sl-m-ssl.xunlei.com";
pub const KOULING_REFERER: &str = "https://sl-m-ssl.xunlei.com/";
pub const KOULING_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; WOW64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/108.0.5359.215 Safari/537.36 TBC/1.3.3.999 Thunder/12.4.4.3740";

/// 渠道参数（前端固定值，抓包所得）。
const TN: &str = "15007414_5_dg";
const SRC: &str = "lm";
const LS: &str = "sm3016480";
const LM_EXTEND: &str = "ctype:31";

/// 口令长度上限：正常口令是短文本，过长说明用户粘的是整段文案。
const KOULING_MAX_LENGTH: usize = 64;

/// 口令两侧常见的装饰符号（引号 / 书名号 / 括号 / 标点）。
const DECORATIONS: &str = "「」『』【】《》〈〉“”‘’\"'`()（）[]{}<>.,，。;；:：!！?？、|";

/// 去掉两侧空白与装饰符号，得到干净的口令文本。
pub fn normalize_kouling(text: &str) -> String {
    let mut t = text.trim();
    loop {
        let trimmed = t.trim_matches(|c| DECORATIONS.contains(c)).trim();
        if trimmed == t {
            return t.to_string();
        }
        t = trimmed;
    }
}

/// 是否值得按口令去解析：非空、不太长、正文只含汉字/字母/数字、且至少有汉字。
/// 带空格或标点的多半是整段分享文案，纯英文/纯数字也不是中文口令——这类都不打接口。
pub fn looks_like_kouling(text: &str) -> bool {
    let t = normalize_kouling(text);
    if t.is_empty() || t.chars().count() > KOULING_MAX_LENGTH {
        return false;
    }
    if !t.chars().all(|c| c.is_alphanumeric()) {
        return false;
    }
    t.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c))
}

/// 拼 jump 请求 URL：`wd`（中文口令）必须 URL 编码。
pub fn build_jump_url(keyword: &str) -> String {
    format!("{JUMP_API}?noredirect=1&t=20&wd={}&tn={TN}&src={SRC}&ls={LS}&lm_extend={LM_EXTEND}", url_encode(keyword))
}

/// 从响应 `location` 里取干净的分享链接：`https://pan.xunlei.com/s/<share_id>?pwd=<pwd>`，
/// 丢掉 `channel`/`content`/`from` 等业务参数。不是迅雷分享页返回 None。
pub fn share_url_from_location(location: &str) -> Option<String> {
    if location.trim().is_empty() {
        return None;
    }
    let share_id = regex::Regex::new(r"(?i)pan\.xunlei\.com/s/([A-Za-z0-9_-]+)")
        .ok()?
        .captures(location)?
        .get(1)?
        .as_str()
        .to_string();
    let pwd = regex::Regex::new(r"[?&]pwd=([A-Za-z0-9]+)")
        .ok()?
        .captures(location)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string());
    match pwd {
        None => Some(format!("https://pan.xunlei.com/s/{share_id}")),
        Some(p) => Some(format!("https://pan.xunlei.com/s/{share_id}?pwd={p}")),
    }
}

fn describe_kouling_http_error(code: u16) -> String {
    if (500..=599).contains(&code) {
        "口令解析服务暂时不可用，请稍后重试".to_string()
    } else {
        format!("口令解析失败（HTTP {code}）")
    }
}

/// 迅雷中文口令（如「张三丰资源」）→ 带提取码的分享链接（免登录）。
/// `ext.kouling_type == "share_page"` 时 `location` 就是带 `pwd` 的分享页地址（明文）；
/// 没有对应资源时只返回 search_url，按「口令无效」抛出。
pub async fn parse_kouling(keyword: &str) -> crate::ApiResult<String> {
    let client = crate::http::api_client().await;
    let resp = client
        .get(build_jump_url(keyword))
        .header("User-Agent", KOULING_USER_AGENT)
        .header("Accept", "*/*")
        .header("Origin", KOULING_ORIGIN)
        .header("Referer", KOULING_REFERER)
        .header("Accept-Language", "zh-CN")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let code = resp.status().as_u16();
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if !(200..300).contains(&code) {
        return Err(describe_kouling_http_error(code));
    }
    let json: Value = serde_json::from_str(&body).map_err(|_| "口令解析失败：响应格式异常".to_string())?;
    let kouling_type = json.pointer("/ext/kouling_type").and_then(Value::as_str).unwrap_or_default();
    if kouling_type != "share_page" {
        return Err(format!("口令「{keyword}」没有对应的网盘分享"));
    }
    let location = j_str(&json, "location");
    share_url_from_location(&location).ok_or_else(|| format!("口令「{keyword}」没有对应的网盘分享"))
}

/// 解析 reviewurl（review_panel 返回的验证面板链接）的查询参数（URL 解码）。
pub fn parse_review_url(review_url: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let q = review_url.split_once('?').map(|(_, q)| q).unwrap_or("");
    for pair in q.split('&') {
        match pair.split_once('=') {
            Some((k, v)) => {
                map.insert(k.to_string(), url_decode(v));
            }
            None => {
                if !pair.trim().is_empty() {
                    map.insert(pair.to_string(), String::new());
                }
            }
        }
    }
    map
}

/// java.net.URLDecoder.decode 对应物（+ → 空格，%XX 解码）。
fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok());
                match hex {
                    Some(b) => {
                        out.push(b);
                        i += 3;
                    }
                    None => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// 冻结签名实现（XunleiResolveRepository）
// ---------------------------------------------------------------------------

/// 当前 access_token；空串 = 游客。
pub async fn credential() -> String {
    crate::db::global().xunlei_primary().map(|a| a.access_token).unwrap_or_default()
}

/// 账号槽位（MultiAccountEntity.resolveAccountSlot 同一套规则，XunleiAccount 形态）：
/// 无账号 ⇒ 平台常量主键并设主账号；「添加账号」⇒ 新主键非主账号；日常重登 ⇒ 覆盖主账号行。
fn resolve_xunlei_slot(existing: Option<&XunleiAccount>, new_account: bool) -> (String, bool, String) {
    match existing {
        None => ("xunlei".to_string(), true, String::new()),
        Some(_) if new_account => (format!("xunlei-{}", ts36()), false, String::new()),
        Some(acc) => (acc.id.clone(), acc.is_primary, acc.remark.clone()),
    }
}

/// 当前毫秒时间戳的 36 进制串（对齐 Kotlin `System.currentTimeMillis().toString(36)`）。
fn ts36() -> String {
    let mut n = now_millis() as u64;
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

pub async fn create_session(url: &str, pwd: Option<&str>, _cred: &str) -> crate::ApiResult<ShareSession> {
    let parsed = crate::share_link::parse_share(url).ok_or("无法识别迅雷分享链接")?;
    let effective_pwd = pwd
        .filter(|p| !p.trim().is_empty())
        .or(parsed.pwd.as_deref())
        .unwrap_or_default()
        .to_string();
    pass_codes()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(parsed.share_id.clone(), effective_pwd.clone());
    // 游客模式：未登录时 token 为空 → 匿名请求（无 Authorization 头）
    let access = access_or_empty().await?;
    let (_, result) = get_share(
        &parsed.share_id,
        &effective_pwd,
        &access,
        &device_id_or_guest(),
        &captcha_of_primary(),
        "",
    )
    .await?;
    Ok(ShareSession {
        share_id: parsed.share_id,
        stoken: result.pass_code_token,
        title: result.title,
    })
}

pub async fn list_files(session: &ShareSession, dir_fid: &str, _cred: &str) -> crate::ApiResult<Vec<CloudFile>> {
    // 游客模式同样放行：无 token 时匿名列目录（下载/转存仍要求登录）
    let access = access_or_empty().await?;
    // 迅雷分享：顶层用 share（带提取码）；子目录用 share/detail（parent_id + pass_code_token）
    let mut files = Vec::new();
    let mut page_token = String::new();
    let mut pages = 0;
    loop {
        let next = if dir_fid.trim().is_empty() || dir_fid == "0" {
            let pass = pass_codes()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&session.share_id)
                .cloned()
                .unwrap_or_default();
            let (page_files, result) =
                get_share(&session.share_id, &pass, &access, &device_id_or_guest(), &captcha_of_primary(), &page_token).await?;
            files.extend(page_files);
            result.next_page_token
        } else {
            let page = get_share_detail(
                &session.share_id,
                dir_fid,
                &session.stoken,
                &access,
                &device_id_or_guest(),
                &captcha_of_primary(),
                &page_token,
            )
            .await?;
            files.extend(page.files);
            page.next_page_token
        };
        page_token = next;
        pages += 1;
        if page_token.is_empty() || pages >= 100 {
            break;
        }
    }
    Ok(files)
}

/// 迅雷取直链：转存 → 取详情直链 → 删除临时转存文件（直链自带签名，删除不影响下载）。
pub async fn get_share_download_link(
    session: &ShareSession,
    file: &CloudFile,
    cred: &str,
) -> crate::ApiResult<DownloadLink> {
    get_share_download_link_inner(session, file, cred, false).await
}

/// 免转存取链：迅雷官方流程必须转存后才能取详情直链，与常规通道一致（接口默认实现语义）。
pub async fn get_share_download_link_without_save(
    session: &ShareSession,
    file: &CloudFile,
    cred: &str,
) -> crate::ApiResult<DownloadLink> {
    get_share_download_link_inner(session, file, cred, false).await
}

/// 迅雷不支持游客取链（取详情直链需要登录态）。
pub async fn get_guest_share_download_link(
    _session: &ShareSession,
    _file: &CloudFile,
) -> crate::ApiResult<DownloadLink> {
    Err("该平台未登录时无法下载，请先登录迅雷网盘".into())
}

async fn get_share_download_link_inner(
    session: &ShareSession,
    file: &CloudFile,
    cred: &str,
    skip_space_check: bool,
) -> crate::ApiResult<DownloadLink> {
    // 整条链路（建临时目录 → 转存 → 取直链 → 删临时文件）都用同一个账号的身份
    let id = identity_for(cred).await?;
    let dir_fid = ensure_temp_dir(&id).await?;
    // 转存内部做空间校验（单文件下载）；批量时由调用方整批校验后跳过
    let saved_fid = transfer_file_inner(session, file, &dir_fid, &id, skip_space_check).await?;
    let link = get_file_detail(&saved_fid, &id).await?;
    // 拿到直链后立即删除临时转存的文件（对齐官方 batchDelete；失败不阻断下载）
    let _ = batch_delete(&[saved_fid], &id).await;
    Ok(link)
}

/// 转存前置空间校验（配额查询失败时放行：Kotlin getQuota 失败返回 null → guard 跳过）。
async fn check_space_lenient(file: &CloudFile, skip: bool) -> crate::ApiResult<()> {
    if skip {
        return Ok(());
    }
    let required = (file.fsize > 0).then_some(file.fsize);
    crate::share_link::ensure_enough_space(required, "迅雷", check_space_quota().await?)
}

async fn check_space_quota() -> crate::ApiResult<Option<QuotaInfo>> {
    if access_token_or_err().await.is_err() {
        return Ok(None);
    }
    let id = Identity {
        token: access_token_or_err().await?,
        device_id: device_id_or_err()?,
        captcha: captcha_of_primary(),
    };
    Ok(get_quota(&id).await.ok())
}

/// 官方同步转存：restore 返回 trace_file_ids 映射，直接得到转存后的新文件 id（无需轮询）。
async fn transfer_file_inner(
    session: &ShareSession,
    file: &CloudFile,
    to_dir_fid: &str,
    id: &Identity,
    skip_space_check: bool,
) -> crate::ApiResult<String> {
    check_space_lenient(file, skip_space_check).await?;
    restore(&session.share_id, &session.stoken, to_dir_fid, &[file.fid.clone()], id).await
}

pub async fn transfer_file(
    session: &ShareSession,
    file: &CloudFile,
    to_dir_fid: &str,
    cred: &str,
    skip_space_check: bool,
) -> crate::ApiResult<Option<String>> {
    let id = identity_for(cred).await?;
    let new_id = transfer_file_inner(session, file, to_dir_fid, &id, skip_space_check).await?;
    Ok(Some(new_id))
}

pub async fn cleanup_temp_dir(_dir_fid: &str, _cred: &str) -> crate::ApiResult<()> {
    // 迅雷取链后立即删除转存文件（batchDelete），无需事后清理
    Ok(())
}

pub async fn ensure_batch_space(sizes: &[i64], _cred: &str) -> crate::ApiResult<()> {
    let quota = check_space_quota().await?;
    crate::share_link::ensure_enough_space_for_batch(sizes, "迅雷", quota).map(|_| ())
}

// ---------------------------------------------------------------------------
// 云盘文件操作
// ---------------------------------------------------------------------------

async fn primary_identity() -> crate::ApiResult<Identity> {
    identity_for("").await
}

pub async fn cloud_list(dir_fid: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let id = primary_identity().await?;
    Ok(get_files(dir_fid, &id).await?.unwrap_or_default())
}

pub async fn cloud_mkdir(dir_fid: &str, name: &str) -> crate::ApiResult<()> {
    let id = primary_identity().await?;
    let parent = if dir_fid.trim().is_empty() { "" } else { dir_fid };
    let fid = create_folder(name, parent, &id).await?;
    if fid.is_empty() {
        return Err("创建目录失败".into());
    }
    Ok(())
}

pub async fn cloud_rename(file: &CloudFile, new_name: &str) -> crate::ApiResult<()> {
    let id = primary_identity().await?;
    if rename_file(&file.fid, new_name, &id).await? {
        Ok(())
    } else {
        Err("重命名失败".into())
    }
}

pub async fn cloud_move(files: &[CloudFile], target_fid: &str, _target_path: Option<&str>) -> crate::ApiResult<()> {
    let id = primary_identity().await?;
    let fids: Vec<String> = files.iter().map(|f| f.fid.clone()).collect();
    move_file(&fids, target_fid, &id).await
}

pub async fn cloud_delete(files: &[CloudFile]) -> crate::ApiResult<()> {
    let id = primary_identity().await?;
    let fids: Vec<String> = files.iter().map(|f| f.fid.clone()).collect();
    delete_files(&fids, &id).await
}

pub async fn cloud_quota() -> crate::ApiResult<Option<QuotaInfo>> {
    if primary_account().is_none() {
        return Ok(None);
    }
    let Ok(id) = primary_identity().await else {
        return Ok(None);
    };
    Ok(get_quota(&id).await.ok())
}

pub async fn cloud_download_link(file: &CloudFile) -> crate::ApiResult<DownloadLink> {
    let id = primary_identity().await?;
    get_file_detail(&file.fid, &id).await
}

pub async fn cloud_create_share(fids: &[String], title: &str, passcode: &str, expired_type: i32) -> crate::ApiResult<String> {
    let id = primary_identity().await?;
    let expiration_days = crate::share_link::share_expire::xunlei_days(expired_type)?;
    let (share_url, _) = create_share_api(fids, title, &expiration_days, passcode, &id).await?;
    if share_url.is_empty() {
        return Err("创建分享失败：未返回分享链接".into());
    }
    Ok(share_url)
}

// ---------------------------------------------------------------------------
// 账号
// ---------------------------------------------------------------------------

/// 粘贴网页凭据原始串登录（XunleiWebCredential 解析 + saveWebCredential 语义）：
/// 解析 → 用 /drive/v1/about 校验可用 → 落库（authType=webToken）。
pub async fn login_cookie(credential: &str, new_account: bool) -> crate::ApiResult<bool> {
    let Some(tokens) = parse_web_credential(credential) else {
        return Ok(false);
    };
    // 网页凭据不带设备指纹，取不到时用本机指纹兜底（云盘接口需要一个 X-Device-Id）
    let device_id = if tokens.device_id.is_empty() {
        device_fingerprint()
    } else {
        tokens.device_id.clone()
    };
    if !verify_access_token(&tokens.access_token, &device_id, &tokens.captcha_token).await {
        return Ok(false);
    }
    let nickname = {
        let n = tokens.nickname.clone();
        if n.is_empty() { "迅雷用户".to_string() } else { n }
    };
    let db = crate::db::global();
    let existing = db.xunlei_primary();
    let (id, is_primary, remark) = resolve_xunlei_slot(existing.as_ref(), new_account);
    let _ = db.xunlei_upsert(&XunleiAccount {
        id,
        access_token: tokens.access_token.clone(),
        refresh_token: tokens.refresh_token,
        device_id,
        captcha_token: tokens.captcha_token,
        nickname,
        auth_type: WEB_AUTH_TYPE.to_string(),
        updated_at: now_millis(),
        is_primary,
        remark,
    });
    cache_user_id(&tokens.access_token);
    set_current_access_token(&tokens.access_token);
    Ok(true)
}

/// 官方密码登录（几乎必然触发短信验证；Rust 核心暂无短信交互通道，返回明确提示）。
pub async fn login_password(_account: &str, _password: &str) -> crate::ApiResult<()> {
    Err("迅雷密码登录需验证流程，暂未接入".into())
}

/// 多源备选（C2）：其它账号各自取链。返回 (备选凭证, 直链)。
/// 迅雷每次请求都必须用**该账号自己**的设备指纹与 captcha_token。
pub async fn alt_source_links(
    session: &ShareSession,
    file: &CloudFile,
    main_cred: &str,
) -> crate::ApiResult<Vec<(String, DownloadLink)>> {
    let accounts = crate::db::global().xunlei_accounts().unwrap_or_default();
    let mut out = Vec::new();
    for account in accounts {
        if account.access_token.is_empty() || account.access_token == main_cred {
            continue;
        }
        let cred = account.access_token.clone();
        if let Ok(link) = get_share_download_link_inner(session, file, &cred, true).await {
            out.push((cred, link));
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 测试（XunleiApiPagingTest.kt 的分页逻辑等价本地测试 + 凭据/签名/口令纯逻辑）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn page(fids: &[&str], next: &str) -> FilePage {
        FilePage {
            files: fids
                .iter()
                .map(|fid| CloudFile {
                    fid: fid.to_string(),
                    fname: format!("{fid}.dat"),
                    fsize: 1024,
                    isdir: false,
                    pdir_fid: "0".to_string(),
                    fid_token: String::new(),
                    modify_time: "2026-01-01T00:00:00Z".to_string(),
                    source_fid: String::new(),
                })
                .collect(),
            next_page_token: next.to_string(),
        }
    }

    #[tokio::test]
    async fn 分页聚合_按序聚合全部页() {
        let served = Arc::new(AtomicUsize::new(0));
        let pages = vec![
            page(&["f1", "f2"], "t2"),
            page(&["f3", "f4"], "t3"),
            page(&["f5"], ""),
        ];
        let served_clone = served.clone();
        let files = aggregate_file_pages(move |token| {
            let pages = pages.clone();
            let served = served_clone.clone();
            async move {
                let n = served.fetch_add(1, Ordering::SeqCst);
                assert_eq!(token, if n == 0 { String::new() } else { format!("t{}", n + 1) }, "page_token 按游标依次传递");
                pages.get(n).cloned()
            }
        })
        .await
        .unwrap();
        assert_eq!(files.iter().map(|f| f.fid.as_str()).collect::<Vec<_>>(), ["f1", "f2", "f3", "f4", "f5"]);
        assert_eq!(served.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    #[allow(non_snake_case)] // 用例名保留 Kotlin 测试原名便于对照
    async fn 分页聚合_空目录返回None() {
        let files = aggregate_file_pages(|_| async { Some(page(&[], "")) }).await;
        assert!(files.is_none());
    }

    #[tokio::test]
    async fn 分页聚合_单页全量返回() {
        let fids: Vec<String> = (1..=150).map(|i| format!("f{i}")).collect();
        let files = aggregate_file_pages(move |_| {
            let fids = fids.clone();
            async move {
                let refs: Vec<&str> = fids.iter().map(String::as_str).collect();
                Some(page(&refs, ""))
            }
        })
        .await
        .unwrap();
        assert_eq!(files.len(), 150);
    }

    #[tokio::test]
    async fn 分页聚合_跨页重复fid去重() {
        let pages = vec![page(&["f1", "f2"], "t2"), page(&["f2", "f3"], "")];
        let files = aggregate_file_pages(move |t| {
            let pages = pages.clone();
            async move { pages.get(if t.is_empty() { 0 } else { 1 }).cloned() }
        })
        .await
        .unwrap();
        assert_eq!(files.iter().map(|f| f.fid.as_str()).collect::<Vec<_>>(), ["f1", "f2", "f3"]);
    }

    #[tokio::test]
    async fn 分页聚合_整页重复但游标前进不提前收尾() {
        let pages = vec![page(&["f1"], "t2"), page(&["f1"], "t3"), page(&["f2"], "")];
        let served = Arc::new(AtomicUsize::new(0));
        let served_clone = served.clone();
        let files = aggregate_file_pages(move |_| {
            let pages = pages.clone();
            let served = served_clone.clone();
            async move {
                let n = served.fetch_add(1, Ordering::SeqCst);
                pages.get(n).cloned()
            }
        })
        .await
        .unwrap();
        assert_eq!(files.iter().map(|f| f.fid.as_str()).collect::<Vec<_>>(), ["f1", "f2"]);
        assert_eq!(served.load(Ordering::SeqCst), 3, "内容重合但游标仍前进，必须继续翻页");
    }

    #[tokio::test]
    async fn 分页聚合_空中页有游标继续() {
        let pages = vec![page(&["f1"], "t2"), page(&[], "t3"), page(&["f2"], "")];
        let served = Arc::new(AtomicUsize::new(0));
        let served_clone = served.clone();
        let files = aggregate_file_pages(move |_| {
            let pages = pages.clone();
            let served = served_clone.clone();
            async move {
                let n = served.fetch_add(1, Ordering::SeqCst);
                pages.get(n).cloned()
            }
        })
        .await
        .unwrap();
        assert_eq!(files.iter().map(|f| f.fid.as_str()).collect::<Vec<_>>(), ["f1", "f2"]);
        assert_eq!(served.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn 分页聚合_缺fid条目保留不去重() {
        let pages = vec![page(&["", "f1"], "t2"), page(&["", "f2"], "")];
        let files = aggregate_file_pages(move |t| {
            let pages = pages.clone();
            async move { pages.get(if t.is_empty() { 0 } else { 1 }).cloned() }
        })
        .await
        .unwrap();
        assert_eq!(files.iter().map(|f| f.fid.as_str()).collect::<Vec<_>>(), ["", "f1", "", "f2"]);
    }

    #[tokio::test]
    async fn 分页聚合_一百页封顶() {
        let served = Arc::new(AtomicUsize::new(0));
        let served_clone = served.clone();
        let files = aggregate_file_pages(move |_| {
            let n = served_clone.fetch_add(1, Ordering::SeqCst) + 1;
            async move { Some(page(&[&format!("f{n}")], &format!("next-{n}"))) }
        })
        .await
        .unwrap();
        assert_eq!(files.len(), 100);
        assert_eq!(served.load(Ordering::SeqCst), 100);
    }

    #[test]
    fn 文件页url契约参数() {
        let url = files_page_url("dir-42", "a+b/c=d&e%f");
        // 生产常量锁定（避免「测试全绿但实际请求打到别的域名」）
        assert_eq!(FILES_URL, "https://api-pan.xunlei.com/drive/v1/files");
        assert!(url.starts_with("https://api-pan.xunlei.com/drive/v1/files?parent_id=dir-42"));
        assert!(url.contains("&limit=100"));
        assert!(url.contains("&with_audit=true"));
        // 回收站过滤条件必须保留（否则已删除文件会混进列表）
        assert!(url.contains(r"&filters=%7B%22trashed%22%3A%7B%22eq%22%3Afalse%7D%7D"));
        // 特殊字符游标 round-trip（+ 编码为 %2B）
        assert!(url.contains("&page_token=a%2Bb%2Fc%3Dd%26e%25f"));
    }

    #[test]
    fn 业务错误信息透传() {
        let json = json!({ "error": "invalid_argument", "error_description": "parent_id 不存在" });
        assert_eq!(pan_error_message(&json), "parent_id 不存在");
        let json = json!({ "error": "unauthenticated", "message": "登录失效" });
        assert_eq!(pan_error_message(&json), "登录失效");
        let json = json!({ "error": "boom" });
        assert_eq!(pan_error_message(&json), "boom");
        assert_eq!(pan_error_message(&json!({})), "请求失败");
    }

    #[test]
    fn captcha签名_app十层_网页九层() {
        // 已知向量（与 Kotlin 盐表 + 分层 md5 公式对拍）
        assert_eq!(build_captcha_sign("dev", "1000"), "1.6f24c3b839918e491b03fea6351710a4");
        assert_eq!(compute_web_captcha_sign("dev", 1000), "1.e0a25be261645c1dfe64bc0e985cc24f");
        // 两套通道签名不同（App 10 层带 package_name；网页 9 层带 host）
        assert_ne!(build_captcha_sign("dev", "1000"), compute_web_captcha_sign("dev", 1000));
        // 随时间戳变化
        assert_ne!(build_captcha_sign("dev", "1001"), build_captcha_sign("dev", "1000"));
    }

    #[test]
    fn 设备指纹公式() {
        // div101.{id}{md5(sha1(id + package + appid + appkey))}（§8 公式对拍）
        let id = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            build_device_sign(id),
            "div101.0123456789abcdef0123456789abcdef65a0eb042c2ee98a299fae0c79607fdd"
        );
    }

    #[test]
    fn jwt解析_exp与sub() {
        let token = "eyJhbGciOiAiUlMyNTYifQ.eyJleHAiOiA0MTAyNDQ0ODAwLCAic3ViIjogInVzZXItMTIzNDUifQ.sig";
        assert_eq!(jwt_exp(token), 4102444800);
        assert_eq!(jwt_sub(token), "user-12345");
        assert_eq!(jwt_exp("not-a-jwt"), 0);
        assert_eq!(jwt_sub(""), "");
    }

    #[test]
    fn 换token响应解析_双字段兼容() {
        assert_eq!(
            parse_token_pair(&json!({ "access_token": "at", "refresh_token": "rt" })),
            Some(("at".into(), "rt".into()))
        );
        assert_eq!(
            parse_token_pair(&json!({ "accessToken": "at2", "refreshToken": "rt2" })),
            Some(("at2".into(), "rt2".into()))
        );
        assert_eq!(parse_token_pair(&json!({ "error": "x" })), None);
    }

    #[test]
    fn 网页凭据解析_三种形态() {
        // 形态 1：完整 JSON
        let raw = json!({
            "access_token": "a-token-1234567890abcd",
            "refresh_token": "r-token-1234567890abcd",
            "device_id": "dev123",
            "captcha_token": "c-token-1234567890abcd",
            "user_id": "u1",
            "nickname": "小明"
        })
        .to_string();
        let tokens = parse_web_credential(&raw).unwrap();
        assert_eq!(tokens.access_token, "a-token-1234567890abcd");
        assert_eq!(tokens.refresh_token, "r-token-1234567890abcd");
        assert_eq!(tokens.device_id, "dev123");
        assert_eq!(tokens.captcha_token, "c-token-1234567890abcd");
        assert_eq!(tokens.user_id, "u1");
        assert_eq!(tokens.nickname, "小明");
        // 形态 2：被引号包起来的 JSON 字符串
        let quoted = serde_json::to_string(&raw).unwrap();
        assert_eq!(parse_web_credential(&quoted).unwrap().access_token, "a-token-1234567890abcd");
        // 形态 3：裸 token（含 Bearer 前缀）
        let bare = parse_web_credential("Bearer a-token-1234567890abcd").unwrap();
        assert_eq!(bare.access_token, "a-token-1234567890abcd");
        assert_eq!(bare.refresh_token, "");
        // 嵌套包装（credentials 层）
        let nested = json!({ "credentials": { "access_token": "n-token-1234567890", "refresh_token": "x-token-1234567890" } }).to_string();
        assert_eq!(parse_web_credential(&nested).unwrap().access_token, "n-token-1234567890");
        // camelCase 键名
        let camel = json!({ "accessToken": "c-token-1234567890", "refreshToken": "d-token-1234567890" }).to_string();
        assert_eq!(parse_web_credential(&camel).unwrap().access_token, "c-token-1234567890");
        // 中间态垃圾值不判为登录成功
        assert!(parse_web_credential(&json!({ "access_token": "null", "refresh_token": "undefined" }).to_string()).is_none());
        assert!(parse_web_credential(&json!({ "access_token": "short" }).to_string()).is_none(), "长度不足 16");
        assert!(parse_web_credential("").is_none());
        assert!(parse_web_credential("   ").is_none());
        // 非法字符集
        assert!(parse_web_credential("invalid token!@#$%^&*()1").is_none());
    }

    #[test]
    fn token合法性判定() {
        assert!(is_valid_token("abcdefghijklmnop"));
        assert!(is_valid_token(&"x".repeat(16384)));
        assert!(!is_valid_token(&"x".repeat(15)));
        assert!(!is_valid_token(&"x".repeat(16385)));
        assert!(!is_valid_token("null"));
        assert!(!is_valid_token("undefined"));
        assert!(!is_valid_token("has space!"));
        assert!(is_valid_token("aBZ019._~+/=-qrs"));
    }

    #[test]
    fn 口令纯逻辑() {
        // 归一化：去空白与两侧装饰符号
        assert_eq!(normalize_kouling("  「张三丰资源」  "), "张三丰资源");
        assert_eq!(normalize_kouling("(ok123)"), "ok123");
        // 判定：只含汉字/字母/数字且至少一个汉字
        assert!(looks_like_kouling("张三丰资源"));
        assert!(looks_like_kouling("资源A1"));
        assert!(!looks_like_kouling("plain-english"), "标点/连字符不是口令");
        assert!(!looks_like_kouling("纯汉字带空格 资源"), "空格说明是整段文案");
        assert!(!looks_like_kouling("abc123"), "纯字母数字不是中文口令");
        assert!(!looks_like_kouling(&"长".repeat(65)), "超长");
        assert!(looks_like_kouling(&"长".repeat(64)));
        // jump URL：wd 必须 URL 编码
        let url = build_jump_url("张三丰");
        assert!(url.starts_with(JUMP_API));
        assert!(url.contains("wd=%E5%BC%A0%E4%B8%89%E4%B8%B0"));
        assert!(url.contains("tn=15007414_5_dg"));
        assert!(url.contains("lm_extend=ctype:31"));
        // location → 分享链接
        assert_eq!(
            share_url_from_location("https://pan.xunlei.com/s/abc_-123?pwd=xy9&channel=c").as_deref(),
            Some("https://pan.xunlei.com/s/abc_-123?pwd=xy9")
        );
        assert_eq!(
            share_url_from_location("https://pan.xunlei.com/s/abc_-123/from/share").as_deref(),
            Some("https://pan.xunlei.com/s/abc_-123")
        );
        assert_eq!(share_url_from_location("https://www.baidu.com/s?wd=x"), None);
        assert_eq!(share_url_from_location(""), None);
    }

    #[test]
    fn reviewurl查询参数解析() {
        let map = parse_review_url("https://i.xunlei.com/verify?creditkey=abc&token=def%2Fghi&empty");
        assert_eq!(map.get("creditkey").map(String::as_str), Some("abc"));
        assert_eq!(map.get("token").map(String::as_str), Some("def/ghi"), "%2F 解码");
        assert_eq!(map.get("empty").map(String::as_str), Some(""));
    }

    #[test]
    fn 文件数组解析() {
        let json = json!({
            "files": [
                { "id": "f1", "name": "a.mp4", "size": 100, "kind": "drive#file", "parent_id": "", "modified_time": "t1" },
                { "id": "d1", "name": "目录", "size": 0, "kind": "drive#folder", "parent_id": "", "modified_time": "t2" }
            ]
        });
        let files = parse_file_array(json.get("files"));
        assert_eq!(files.len(), 2);
        assert!(!files[0].isdir);
        assert!(files[1].isdir);
        assert_eq!(files[0].fsize, 100);
        assert!(parse_file_array(None).is_empty());
    }

    #[test]
    fn kouling_http_5xx_returns_friendly_message() {
        assert_eq!(describe_kouling_http_error(500), "口令解析服务暂时不可用，请稍后重试");
        assert_eq!(describe_kouling_http_error(502), "口令解析服务暂时不可用，请稍后重试");
        assert_eq!(describe_kouling_http_error(404), "口令解析失败（HTTP 404）");
    }
}
