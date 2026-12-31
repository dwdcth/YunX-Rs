//! 蓝奏云（LanzouApi.kt + LanzouConstants.kt + LanzouCrypto.kt（acw_sc__v2）+
//! LanzouAccountRepository.kt + LanzouResolveRepository.kt 的 Rust 移植）。
//!
//! ⚠️ 本文件签名已冻结（cloud/mod.rs 依赖）；内部实现可自由组织。
//!
//! - 匿名分享：分享页 HTML → 同源 iframe → ajaxm/ajaxfile 取参数 → HEAD 探测直链 → 验证并下载；
//! - 个人盘：Cookie（ylogin + phpdisk_info）→ mydisk.php 取 uid/vei → doupload.php 系列 task；
//! - 蓝奏可能返回 acw_sc__v2 的 JS 校验页（并下发 down_ip 等 Cookie）：按 host 记录 Cookie，
//!   遇到校验页时本地计算 Cookie 并重放一次（纯 Rust，见 [lanzou_crypto]）。
//!
//! 与 Kotlin 的实现差异（reqwest 限制，语义等价）：
//! - Kotlin 的 `noRedirect` 专用客户端在此由 [no_redirect_client] 等价构造
//!   （复用 `http::config_snapshot_json` 的代理 / TLS 配置，仅禁用自动重定向）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::Value;

use crate::share_link::{CloudFile, DownloadLink, QuotaInfo, ShareSession};

/// 蓝奏云网页 User-Agent（个人盘接口与下载节点都要求与网页一致）。
pub const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
/// 个人盘根目录 folder_id（-1 表根）。
pub const ROOT_FOLDER_ID: &str = "-1";
/// 目录 fid 前缀（对齐 LanzouConstants.FOLDER_PREFIX）。
pub const FOLDER_PREFIX: &str = "d:";
/// 文件 fid 前缀（对齐 LanzouConstants.FILE_PREFIX）。
pub const FILE_PREFIX: &str = "f:";

// ---------- 常量（LanzouConstants） ----------

const MYDISK_URL: &str = "https://pc.woozooo.com/mydisk.php";
const MYDISK_FILES_URL: &str = "https://pc.woozooo.com/mydisk.php?item=files&action=index";
const DOUPLOAD_URL: &str = "https://pc.woozooo.com/doupload.php";
const ORIGIN: &str = "https://pc.woozooo.com";
#[allow(dead_code)] // 对齐 Kotlin 常量表保留，供协议演进复用
const ACCOUNTS_URL: &str = "https://accounts.woozooo.com/accounts.php";
#[allow(dead_code)] // 对齐 Kotlin 常量表保留，供协议演进复用
const ACCOUNTS_ORIGIN: &str = "https://accounts.woozooo.com";
#[allow(dead_code)] // 对齐 Kotlin 常量表保留，供协议演进复用
const LOGIN_REF: &str = "pc.woozooo.com";

/// 分页上限（防止接口异常时死循环）。
const MAX_FILE_PAGES: i32 = 1000;
const MAX_FOLDER_PAGES: i32 = 500;

/// 下载节点注入的 Cookie（缺它下载节点拒绝直链）。
const DOWN_IP_COOKIE: &str = "down_ip=1";

// ---------------------------------------------------------------------------
// LanzouCrypto（acw_sc__v2 人机校验 Cookie 的纯计算）
// ---------------------------------------------------------------------------

mod lanzou_crypto {
    /// 重排位置表：把 arg1 的第 POS[z] 个字符放到第 z 位（1-based）。
    const POS: [usize; 40] = [
        15, 35, 29, 24, 33, 16, 1, 38, 10, 9, 19, 31, 40, 27, 22, 23, 25, 13, 6, 11,
        39, 18, 20, 8, 14, 21, 32, 26, 2, 30, 7, 4, 17, 5, 3, 28, 34, 37, 12, 36,
    ];

    /// 异或掩码（40 位十六进制，即 20 字节）。
    const MASK: &str = "3000176000856006061501533003690027800375";

    /// 计算 `acw_sc__v2`：arg1 按 [POS] 重排 → 与 [MASK] 逐字节异或 → 20 位小写十六进制串。
    pub fn acw_sc_v2(arg1: &str) -> String {
        let chars: Vec<char> = arg1.chars().collect();
        let mut q = vec!['\0'; POS.len()];
        for (x, c) in chars.iter().enumerate() {
            for (z, pos) in POS.iter().enumerate() {
                if *pos == x + 1 {
                    q[z] = *c;
                }
            }
        }
        let u: String = q.into_iter().collect();
        let mask: Vec<char> = MASK.chars().collect();
        let mut out = String::new();
        let mut i = 0;
        while i + 2 <= u.chars().count() && i + 2 <= mask.len() {
            let a = u32::from_str_radix(&u[i..i + 2], 16).unwrap_or(0);
            let b = u32::from_str_radix(&MASK[i..i + 2], 16).unwrap_or(0);
            out.push_str(&format!("{:02x}", a ^ b));
            i += 2;
        }
        out
    }

    /// 页面若为 acw_sc__v2 校验页则返回应设置的 Cookie 值（无 `arg1` 时返回 None）。
    pub fn challenge_cookie(source: &str) -> Option<String> {
        let re = regex::Regex::new(r"\barg1\s*=\s*'([0-9A-Fa-f]{40})'").unwrap();
        re.captures(source)
            .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
            .map(|arg1| acw_sc_v2(&arg1))
    }
}

// ---------------------------------------------------------------------------
// 域名与 URL 工具
// ---------------------------------------------------------------------------

fn re_cache() -> &'static ReCache {
    static CACHE: OnceLock<ReCache> = OnceLock::new();
    CACHE.get_or_init(|| ReCache {
        host: regex::Regex::new(r"(?i)^(?:[a-z0-9-]+\.)*(?:lanzou[a-z]?|lan[zs]o[ux]|lanzn)\.(?:com|net|org|cn)$").unwrap(),
        arg1: regex::Regex::new(r"arg1\s*=\s*'([0-9A-Fa-f]{40})'").unwrap(),
        uid: regex::Regex::new(r#"uid['"]?\s*[=:]\s*['"]?(\d{1,20})"#).unwrap(),
        vei: regex::Regex::new(r#"vei['"]?\s*[=:]\s*['"]?([A-Za-z0-9_\-+/=]{1,256})"#).unwrap(),
        title: regex::Regex::new(r"<title>([^<]*)</title>").unwrap(),
        title_name: regex::Regex::new(r#"class=["']n["']>([^<]+)<"#).unwrap(),
        filename_var: regex::Regex::new(r#"var\s+filename\s*=\s*['"]([^'"]+)['"]"#).unwrap(),
        iframe: regex::Regex::new(r#"<iframe[^>]+src=["']([^"']+)["']"#).unwrap(),
        ajax_file_id: regex::Regex::new(r"(?:ajaxm|ajaxfile)\.php\?file=(\d+)").unwrap(),
        file_input: regex::Regex::new(r#"name=["']file["']\s+value=["'](\d+)["']"#).unwrap(),
        file_loose: regex::Regex::new(r"file=(\d+)").unwrap(),
        display_size: regex::Regex::new(r"(?i)(?:文件大小|大小)\s*[:：]\s*([\d.]+)\s*([KMGT]?)(?:i?B)?").unwrap(),
        size_num: regex::Regex::new(r"(?i)([\d.]+)\s*([KMGT]?)").unwrap(),
        ajax_abs: regex::Regex::new(r#"https?://[^'"\s]+/(?:ajaxm|ajaxfile)\.php\?file=\d+"#).unwrap(),
        data_obj: regex::Regex::new(r"(?s)data\s*:\s*\{([^{}]*(?:\{[^{}]*\}[^{}]*)*)\}").unwrap(),
        file_in_data: regex::Regex::new(r#"['"]?file['"]?\s*:\s*['"]([^'"]+)['"]"#).unwrap(),
        file_in_input: regex::Regex::new(r#"name=["']file["'][^>]*value=["']([^"']+)["']"#).unwrap(),
        sign_in_data: regex::Regex::new(r#"['"]?sign['"]?\s*:\s*['"]([^'"]+)['"]"#).unwrap(),
    })
}

struct ReCache {
    host: regex::Regex,
#[allow(dead_code)] // 挑战结构体原始字段，调试时可见
    arg1: regex::Regex,
    uid: regex::Regex,
    vei: regex::Regex,
    title: regex::Regex,
    title_name: regex::Regex,
    filename_var: regex::Regex,
    iframe: regex::Regex,
    ajax_file_id: regex::Regex,
    file_input: regex::Regex,
    file_loose: regex::Regex,
    display_size: regex::Regex,
    size_num: regex::Regex,
    ajax_abs: regex::Regex,
    data_obj: regex::Regex,
    file_in_data: regex::Regex,
    file_in_input: regex::Regex,
    sign_in_data: regex::Regex,
}

/// 是否为蓝奏云域名。
fn is_lanzou_host(host: &str) -> bool {
    re_cache().host.is_match(host)
}

/// 将分享链接规范为 https、去掉 fragment、去掉结尾多余斜杠。
fn normalize_share_url(url: &str) -> String {
    let mut u = url.trim().to_string();
    if let Some(rest) = u.strip_prefix("http://") {
        u = format!("https://{rest}");
    } else if u.to_lowercase().starts_with("http://") {
        let rest = u[7..].to_string();
        u = format!("https://{rest}");
    }
    if let Some(idx) = u.find('#') {
        u.truncate(idx);
    }
    u.trim_end_matches('/').to_string()
}

fn host_of(url: &str) -> String {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default()
}

/// 相对路径绝对化（跨用）。
fn absolutize(base: &str, target: &str) -> String {
    if target.starts_with("http://") || target.starts_with("https://") {
        return target.to_string();
    }
    let Ok(uri) = url::Url::parse(base) else { return target.to_string() };
    let root = format!("{}://{}", uri.scheme(), uri.host_str().unwrap_or(""));
    if target.starts_with('/') {
        format!("{root}{target}")
    } else {
        format!("{root}/{target}")
    }
}

/// 展示尺寸（"1.5 M" / "300 K"）→ 字节。
fn parse_display_size(text: &str) -> i64 {
    let t = text.trim();
    if t.is_empty() {
        return 0;
    }
    let Some(m) = re_cache().size_num.captures(t) else { return 0 };
    let value: f64 = m.get(1).and_then(|g| g.as_str().parse().ok()).unwrap_or(0.0);
    let unit = m.get(2).map(|g| g.as_str().to_uppercase()).unwrap_or_default();
    let factor = match unit.as_str() {
        "K" => 1024.0,
        "M" => 1024.0 * 1024.0,
        "G" => 1024.0 * 1024.0 * 1024.0,
        "T" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => 1.0,
    };
    (value * factor) as i64
}

fn first_non_blank(values: &[&str]) -> String {
    values
        .iter()
        .find(|v| !v.trim().is_empty())
        .map(|v| v.trim().to_string())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// HTTP 底座：禁用重定向的客户端 + 按 host Cookie 罐
// ---------------------------------------------------------------------------

/// 禁用自动重定向的客户端（对齐 Kotlin `noRedirect`）：直接复用全局受管缓存版，
/// 代理 / TLS / HTTP-2 配置与其余客户端同源，且不重复加载 TLS 根证书、保留连接池。
async fn no_redirect_client() -> reqwest::Client {
    crate::http::no_redirect_client().await
}

/// 按 host 记录 Cookie 罐（acw_sc__v2 / down_ip 等本地计算的 Cookie）。
fn cookie_jar() -> &'static Mutex<HashMap<String, HashMap<String, String>>> {
    static JAR: OnceLock<Mutex<HashMap<String, HashMap<String, String>>>> = OnceLock::new();
    JAR.get_or_init(|| Mutex::new(HashMap::new()))
}

fn set_cookie(host: &str, name: &str, value: &str) {
    if host.is_empty() {
        return;
    }
    let mut jar = cookie_jar().lock().unwrap_or_else(|e| e.into_inner());
    jar.entry(host.to_string()).or_default().insert(name.to_string(), value.to_string());
}

fn cookie_header(host: &str) -> String {
    let jar = cookie_jar().lock().unwrap_or_else(|e| e.into_inner());
    jar.get(host)
        .map(|m| m.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; "))
        .unwrap_or_default()
}

/// 合并按域 Cookie 罐与调用方追加的 Cookie 串（如 down_ip=1）。
fn merged_cookie(host: &str, extra: Option<&str>) -> String {
    let mut parts: Vec<String> = Vec::new();
    let c = cookie_header(host);
    if !c.is_empty() {
        parts.push(c);
    }
    if let Some(extra) = extra.filter(|e| !e.trim().is_empty()) {
        parts.push(extra.to_string());
    }
    parts.join("; ")
}

// ---------------------------------------------------------------------------
// API 层（LanzouApi.kt）
// ---------------------------------------------------------------------------

/// 个人盘登录态参数（从 mydisk.php 提取）。
#[derive(Debug, Clone)]
struct LoginParams {
    uid: String,
    vei: String,
}

/// 文件夹分页参数（分享页里的 lx/fid/t/k）。
#[derive(Debug, Clone)]
struct FolderParams {
    lx: String,
    fid: String,
    t: String,
    k: String,
}

/// 分享页解析结果（内存缓存，供列目录 / 取直链复用）。
#[derive(Debug, Clone)]
struct SharePage {
    share_url: String,
    base_url: String,
    title: String,
    is_folder: bool,
    needs_pwd: bool,
    iframe_url: Option<String>,
    file_id: Option<String>,
    folder_params: Option<FolderParams>,
    html: String,
    single_file: Option<CloudFile>,
}

/// 分享页内存缓存（按规范化分享 URL 作 key）。
fn page_cache() -> &'static Mutex<HashMap<String, Arc<SharePage>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Arc<SharePage>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 从 mydisk.php 提取 uid / vei。
async fn fetch_login_params(cookie: &str) -> crate::ApiResult<LoginParams> {
    let client = no_redirect_client().await;
    let resp = client
        .get(MYDISK_FILES_URL)
        .header("Cookie", cookie)
        .header("User-Agent", WEB_UA)
        .header("Referer", MYDISK_URL)
        .header("Origin", ORIGIN)
        .send()
        .await
        .map_err(|e| format!("蓝奏请求失败：{e}"))?;
    if !resp.status().is_success() {
        return Err("蓝奏登录态无效，请重新登录".into());
    }
    let html = resp.text().await.unwrap_or_default();
    extract_login_params(&html)
}

fn extract_login_params(html: &str) -> crate::ApiResult<LoginParams> {
    // 文件页里形如：url:'/doupload.php?uid=4133097', data:{ 'vei':'B1UHVFBWVQgFB1JWAFo=' }
    let re = re_cache();
    let uid = re.uid.captures(html).and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
    let vei = re.vei.captures(html).and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
    match (uid, vei) {
        (Some(uid), Some(vei)) if !uid.is_empty() && !vei.is_empty() => Ok(LoginParams { uid, vei }),
        _ => Err("蓝奏登录态无效，请重新登录".into()),
    }
}

/// 原生账号密码登录（官网 accounts.woozooo.com，含 acw_sc__v2 人机校验）：
/// POST /accounts.php → `{zt:'1', msgs:<中转鉴权 URL>}` → GET msgs（跟随跳转）下发登录 Cookie →
/// 返回 `ylogin=..; phpdisk_info=..; ...`（pc.woozooo.com 域整串 Cookie）。
#[allow(dead_code)] // 完整移植保留（当前路由未触达）
async fn login(account: &str, password: &str) -> crate::ApiResult<String> {
    let name = account.trim();
    if name.is_empty() || password.is_empty() {
        return Err("请输入蓝奏云账号和密码".into());
    }
    let client = no_redirect_client().await;
    // 本地登录 Cookie 罐（host → cookie）
    let jar: Mutex<HashMap<String, HashMap<String, String>>> = Mutex::new(HashMap::new());
    let jar_cookie = |host: &str| -> String {
        jar.lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(host)
            .map(|m| m.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; "))
            .unwrap_or_default()
    };
    let collect_cookies = |host: &str, resp: &reqwest::Response| {
        for raw in resp.headers().get_all(reqwest::header::SET_COOKIE) {
            let Ok(raw) = raw.to_str() else { continue };
            let pair = raw.split(';').next().unwrap_or("").trim();
            if let Some((k, v)) = pair.split_once('=') {
                if k.is_empty() {
                    continue;
                }
                jar.lock().unwrap_or_else(|e| e.into_inner())
                    .entry(host.to_string())
                    .or_default()
                    .insert(k.to_string(), v.to_string());
            }
        }
    };
    let post_login = || async {
        let cookie = jar_cookie("accounts.woozooo.com");
        let mut req = client
            .post(ACCOUNTS_URL)
            .header("User-Agent", WEB_UA)
            .header("Origin", ACCOUNTS_ORIGIN)
            .header(
                "Referer",
                format!("{ACCOUNTS_ORIGIN}/accounts.php?action=login&ref={LOGIN_REF}"),
            )
            .header("X-Requested-With", "XMLHttpRequest")
            .header("Accept", "application/json, text/javascript, */*; q=0.01");
        if !cookie.is_empty() {
            req = req.header("Cookie", cookie);
        }
        req = req.form(&[
            ("task", "uselogin"),
            ("username", name),
            ("password", password),
            ("ref", LOGIN_REF),
        ]);
        let resp = req.send().await.map_err(|e| format!("蓝奏云登录失败：{e}"))?;
        collect_cookies("accounts.woozooo.com", &resp);
        let text = resp.text().await.unwrap_or_default();
        Ok::<String, String>(text)
    };

    let mut body = post_login().await?;
    let mut attempt = 0;
    while attempt < 4 && body.contains("arg1=") && !body.contains("\"zt\"") {
        let arg1 = re_cache()
            .arg1
            .captures(&body)
            .and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
        let Some(arg1) = arg1 else { break };
        jar.lock().unwrap_or_else(|e| e.into_inner())
            .entry("accounts.woozooo.com".to_string())
            .or_default()
            .insert("acw_sc__v2".to_string(), lanzou_crypto::acw_sc_v2(&arg1));
        body = post_login().await?;
        attempt += 1;
    }

    let json: Value = serde_json::from_str(&body).map_err(|_| "蓝奏云登录失败，请稍后重试".to_string())?;
    let zt = json.get("zt").and_then(Value::as_str).unwrap_or("");
    if zt != "1" {
        let msgs = json.get("msgs").and_then(Value::as_str).unwrap_or("");
        return Err(if msgs.is_empty() {
            "蓝奏云登录失败，请检查账号密码".to_string()
        } else {
            msgs.to_string()
        });
    }
    let msgs = json.get("msgs").and_then(Value::as_str).unwrap_or("").to_string();
    if !msgs.trim().is_empty() {
        // GET 中转鉴权 URL（跟随跳转，每跳收集 Cookie）
        let mut current = msgs.clone();
        for _ in 0..10 {
            let host = host_of(&current);
            let cookie = jar_cookie(&host);
            let mut req = client
                .get(&current)
                .header("User-Agent", WEB_UA)
                .header("Referer", format!("{ACCOUNTS_ORIGIN}/"));
            if !cookie.is_empty() {
                req = req.header("Cookie", cookie);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(_) => break,
            };
            let host = if host.is_empty() { host_of(&current) } else { host };
            collect_cookies(&host, &resp);
            let code = resp.status().as_u16();
            if (300..400).contains(&code) {
                if let Some(loc) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                {
                    current = absolutize(&current, loc);
                    continue;
                }
                break;
            }
            let _ = resp.text().await;
            break;
        }
        // 再访问一次文件页：获取/固定 PHPSESSID（vei 与该会话绑定，后续 doupload 需同一会话）
        let pc_cookie = jar_cookie("pc.woozooo.com");
        let mut req = client
            .get(MYDISK_FILES_URL)
            .header("User-Agent", WEB_UA)
            .header("Referer", MYDISK_URL);
        if !pc_cookie.is_empty() {
            req = req.header("Cookie", pc_cookie);
        }
        if let Ok(resp) = req.send().await {
            collect_cookies("pc.woozooo.com", &resp);
            let _ = resp.text().await;
        }
    }
    // 汇总 pc.woozooo.com 域下全部 Cookie（含 PHPSESSID），与网页登录得到的 Cookie 串等价
    let cookie = jar_cookie("pc.woozooo.com");
    if !cookie.contains("ylogin") || !cookie.contains("phpdisk_info") {
        return Err("蓝奏云登录未获取到有效凭据，请重试".into());
    }
    Ok(cookie)
}

/// doupload.php 系列统一请求；allow_end 时 zt==2 视为成功（列表结束）。
async fn doupload(cookie: &str, uid: &str, vei: &str, fields: &[(&str, &str)], allow_end: bool) -> crate::ApiResult<Value> {
    let client = crate::http::api_client().await;
    let resp = client
        .post(format!("{DOUPLOAD_URL}?uid={uid}&vei={vei}"))
        .header("Cookie", cookie)
        .header("User-Agent", WEB_UA)
        .header("Referer", MYDISK_URL)
        .header("Origin", ORIGIN)
        .header("X-Requested-With", "XMLHttpRequest")
        .form(fields)
        .send()
        .await
        .map_err(|e| format!("蓝奏文件操作失败：{e}"))?;
    let code = resp.status().as_u16();
    if code == 401 || code == 403 {
        return Err("蓝奏登录已过期，请重新登录".into());
    }
    let body = resp.text().await.unwrap_or_default();
    let json: Value = serde_json::from_str(&body)
        .map_err(|_| "蓝奏文件操作失败，请在官网检查权限和文件类型".to_string())?;
    let zt = json.get("zt").and_then(Value::as_i64).unwrap_or(-1);
    if zt == 1 || (zt == 2 && allow_end) {
        return Ok(json);
    }
    Err(match zt {
        4 => "蓝奏请求频繁，请稍后重试".to_string(),
        9 => "蓝奏登录已过期，请重新登录".to_string(),
        _ => format!("蓝奏文件操作失败（{zt}），请在官网检查权限和文件类型"),
    })
}

fn jstr(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// 个人盘列目录：文件夹（task=47）+ 文件（task=5）合并。
async fn list_cloud_files(cookie: &str, uid: &str, vei: &str, folder_id: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let mut result = Vec::new();
    // 文件夹
    let folder_json = doupload(cookie, uid, vei, &[("task", "47"), ("folder_id", folder_id)], true).await?;
    if let Some(arr) = folder_json.get("text").and_then(Value::as_array) {
        for item in arr {
            let id = first_non_blank(&[&jstr(item, "fol_id"), &jstr(item, "id")]);
            if id.is_empty() {
                continue;
            }
            result.push(CloudFile {
                fid: format!("{FOLDER_PREFIX}{id}"),
                fname: first_non_blank(&[&jstr(item, "name"), &jstr(item, "name_all")]),
                fsize: 0,
                isdir: true,
                pdir_fid: folder_id.to_string(),
                fid_token: String::new(),
                modify_time: jstr(item, "time"),
                source_fid: String::new(),
            });
        }
    }
    // 文件
    let mut seen = std::collections::HashSet::new();
    let mut pg = 1;
    while pg <= MAX_FILE_PAGES {
        let pg_str = pg.to_string();
        let json = doupload(
            cookie,
            uid,
            vei,
            &[("task", "5"), ("folder_id", folder_id), ("pg", pg_str.as_str())],
            true,
        )
        .await?;
        let Some(arr) = json.get("text").and_then(Value::as_array) else { break };
        if arr.is_empty() {
            break;
        }
        let mut added = 0;
        for item in arr {
            let id = jstr(item, "id");
            if id.is_empty() || !seen.insert(id.clone()) {
                continue;
            }
            result.push(CloudFile {
                fid: format!("{FILE_PREFIX}{id}"),
                fname: first_non_blank(&[&jstr(item, "name_all"), &jstr(item, "name")]),
                fsize: parse_display_size(&jstr(item, "size")),
                isdir: false,
                pdir_fid: folder_id.to_string(),
                fid_token: String::new(),
                modify_time: jstr(item, "time"),
                source_fid: String::new(),
            });
            added += 1;
        }
        if added == 0 {
            return Err("蓝奏文件分页重复，请刷新后重试".into());
        }
        pg += 1;
    }
    Ok(result)
}

/// 新建文件夹，返回新目录 id。
async fn create_folder(cookie: &str, uid: &str, vei: &str, parent_id: &str, name: &str) -> crate::ApiResult<String> {
    let json = doupload(
        cookie,
        uid,
        vei,
        &[("task", "2"), ("parent_id", parent_id), ("folder_name", name), ("folder_description", "")],
        false,
    )
    .await?;
    let text = jstr(&json, "text");
    if !text.chars().all(|c| c.is_ascii_digit()) || text.is_empty() {
        return Err("蓝奏未返回新文件夹信息".into());
    }
    Ok(text)
}

/// 重命名文件夹。
async fn rename_folder(cookie: &str, uid: &str, vei: &str, folder_id: &str, new_name: &str) -> crate::ApiResult<()> {
    doupload(
        cookie,
        uid,
        vei,
        &[("task", "4"), ("folder_id", folder_id), ("folder_name", new_name), ("folder_description", "")],
        false,
    )
    .await?;
    Ok(())
}

/// 重命名文件。
async fn rename_file(cookie: &str, uid: &str, vei: &str, file_id: &str, new_name: &str) -> crate::ApiResult<()> {
    doupload(cookie, uid, vei, &[("task", "46"), ("file_id", file_id), ("file_name", new_name), ("type", "2")], false).await?;
    Ok(())
}

/// 移动文件（逐个）。
async fn move_file(cookie: &str, uid: &str, vei: &str, folder_id: &str, file_id: &str) -> crate::ApiResult<()> {
    doupload(cookie, uid, vei, &[("task", "20"), ("folder_id", folder_id), ("file_id", file_id)], false).await?;
    Ok(())
}

/// 删除文件夹。
async fn delete_folder(cookie: &str, uid: &str, vei: &str, folder_id: &str) -> crate::ApiResult<()> {
    doupload(cookie, uid, vei, &[("task", "3"), ("folder_id", folder_id)], false).await?;
    Ok(())
}

/// 删除文件。
async fn delete_file(cookie: &str, uid: &str, vei: &str, file_id: &str) -> crate::ApiResult<()> {
    doupload(cookie, uid, vei, &[("task", "6"), ("file_id", file_id)], false).await?;
    Ok(())
}

/// 分享信息（doupload 的 info → URL / 提取码）。
struct CreatedShare {
    share_url: String,
    passcode: String,
}

fn build_share_info(raw: &str, domain: &str, pwd: &str) -> CreatedShare {
    let base = if domain.is_empty() {
        "https://pan.lanzoui.com".to_string()
    } else if domain.contains("://") {
        domain.to_string()
    } else {
        format!("https://{domain}")
    };
    let url = if raw.contains("://") {
        raw.to_string()
    } else {
        let origin = url::Url::parse(&base)
            .map(|u| format!("{}://{}", u.scheme(), u.host_str().unwrap_or("")))
            .unwrap_or(base);
        format!("{}/{}", origin, raw.trim_start_matches('/'))
    };
    CreatedShare {
        share_url: url,
        passcode: pwd.to_string(),
    }
}

/// 获取文件分享链接（task=22）。
async fn create_file_share(cookie: &str, uid: &str, vei: &str, file_id: &str) -> crate::ApiResult<CreatedShare> {
    let json = doupload(cookie, uid, vei, &[("task", "22"), ("file_id", file_id)], false).await?;
    let info = json.get("info").ok_or("蓝奏未返回分享链接")?;
    Ok(build_share_info(&jstr(info, "f_id"), &jstr(info, "is_newd"), &jstr(info, "pwd")))
}

/// 获取文件夹分享链接（task=18）。
#[allow(dead_code)] // 完整移植保留（当前路由未触达）
async fn create_folder_share(cookie: &str, uid: &str, vei: &str, folder_id: &str) -> crate::ApiResult<CreatedShare> {
    let json = doupload(cookie, uid, vei, &[("task", "18"), ("file_id", folder_id)], false).await?;
    let info = json.get("info").ok_or("蓝奏未返回分享链接")?;
    Ok(build_share_info(&jstr(info, "new_url"), &jstr(info, "is_newd"), &jstr(info, "pwd")))
}

// ---------- 匿名分享 ----------

/// 读取 JS 字符串变量的**最后一个非空赋值**（#353 / #343）。
/// 变量名左侧加边界（Rust `regex` 不支持 lookbehind，改用 `(?:^|[^A-Za-z0-9_$])`），
/// 避免把 `postsign = 'c'` 误匹配为 `sign`，并跳过先声明的空占位 `var x = '';`。
fn js_var(html: &str, name: &str) -> Option<String> {
    let escaped = regex::escape(name);
    let re = regex::Regex::new(&format!(
        r#"(?:^|[^A-Za-z0-9_$])(?:(?:var|let|const)\s+)?{escaped}\s*=\s*['"]([^'"]*)['"]"#
    ))
    .ok()?;
    re.captures_iter(html)
        .filter_map(|c| c.get(1).map(|m| m.as_str()))
        .filter(|s| !s.is_empty())
        .last()
        .map(str::to_string)
}

/// 读取未加引号的 JS 变量值（如 `var kdns = 0`）。
fn js_var_raw(html: &str, name: &str) -> Option<String> {
    let re = regex::Regex::new(&format!(r"(?:var|let|const)\s+{name}\s*=\s*([^;,\n\r]+)")).ok()?;
    re.captures(html)
        .and_then(|c| c.get(1).map(|m| m.as_str().trim().trim_matches(['\'', '"']).to_string()))
}

fn input_value(html: &str, name: &str) -> Option<String> {
    let re1 = regex::Regex::new(&format!(r#"<input[^>]*name=["']{name}["'][^>]*value=["']([^"']*)["']"#)).ok()?;
    let re2 = regex::Regex::new(&format!(r#"<input[^>]*value=["']([^"']*)["'][^>]*name=["']{name}["']"#)).ok()?;
    re1.captures(html)
        .or_else(|| re2.captures(html))
        .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
}

fn extract_title(html: &str) -> String {
    let re = re_cache();
    if let Some(m) = re.title.captures(html) {
        let t = m.get(1).map(|g| g.as_str()).unwrap_or("");
        let clean = t.replace(" - 蓝奏云", "").replace("蓝奏云", "").trim().to_string();
        if !clean.is_empty() && !clean.contains("密码") {
            return clean;
        }
    }
    if let Some(m) = re.title_name.captures(html) {
        if let Some(g) = m.get(1) {
            return g.as_str().trim().to_string();
        }
    }
    if let Some(m) = re.filename_var.captures(html) {
        if let Some(g) = m.get(1) {
            return g.as_str().to_string();
        }
    }
    String::new()
}

/// 获取分享页并解析（文件夹分享 / 文件分享）。
async fn resolve_share(share_url: &str, _pwd: Option<&str>) -> crate::ApiResult<SharePage> {
    let normalized = normalize_share_url(share_url);
    let html = fetch_page_following_lanzou(&normalized).await?;
    let uri = url::Url::parse(&normalized).map_err(|_| "蓝奏分享链接无效".to_string())?;
    let origin = format!("{}://{}", uri.scheme(), uri.host_str().unwrap_or(""));
    let re = re_cache();
    let title = extract_title(&html);
    let needs_pwd = html.contains("请输入密码")
        || html.contains("id=\"pwbox\"")
        || html.contains("input_password")
        || html.contains("密码不正确");
    let is_folder = html.contains("filemoreajax") || html.contains("class=\"filemore\"") || html.contains("file_more");
    let iframe_url = re
        .iframe
        .captures(&html)
        .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
        .map(|src| absolutize(&origin, &src));
    let file_id = re
        .ajax_file_id
        .captures(&html)
        .or_else(|| re.file_input.captures(&html))
        .or_else(|| re.file_loose.captures(&html))
        .and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
    let path = uri.path().trim_matches('/');
    let folder_params = if is_folder {
        let lx = js_var(&html, "lx");
        let fid = js_var(&html, "fid").or_else(|| {
            path.rsplit('/').next().filter(|s| !s.is_empty()).map(str::to_string)
        });
        let t = js_var(&html, "t");
        let k = js_var(&html, "k");
        match (lx, fid, t, k) {
            (Some(lx), Some(fid), Some(t), Some(k)) => Some(FolderParams { lx, fid, t, k }),
            _ => None,
        }
    } else {
        None
    };
    let share_id = path.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or(path).to_string();
    // 单文件分享的展示大小：页面文本「文件大小：1.5 M」
    let display_size = re
        .display_size
        .captures(&html)
        .map(|m| parse_display_size(&format!("{} {}", m.get(1).map(|g| g.as_str()).unwrap_or(""), m.get(2).map(|g| g.as_str()).unwrap_or(""))))
        .unwrap_or(0);
    let single_file = if !is_folder {
        Some(CloudFile {
            fid: share_id,
            fname: title.clone(),
            fsize: display_size,
            isdir: false,
            pdir_fid: String::new(),
            fid_token: String::new(),
            modify_time: String::new(),
            source_fid: String::new(),
        })
    } else {
        None
    };
    Ok(SharePage {
        share_url: normalized,
        base_url: origin,
        title: if title.is_empty() { "蓝奏分享".to_string() } else { title },
        is_folder,
        needs_pwd,
        iframe_url,
        file_id,
        folder_params,
        html,
        single_file,
    })
}

/// 抓取分享页（3xx 手动跟随且校验仍属蓝奏域；acw_sc__v2 校验页本地计算 Cookie 后重放）。
async fn fetch_page_following_lanzou(url: &str) -> crate::ApiResult<String> {
    let client = no_redirect_client().await;
    let mut current = url.to_string();
    let mut challenged = std::collections::HashSet::new();
    for _ in 0..8 {
        let host = host_of(&current);
        let mut req = client.get(&current).header("User-Agent", WEB_UA).header("Referer", &current);
        let c = cookie_header(&host);
        if !c.is_empty() {
            req = req.header("Cookie", c);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("蓝奏请求失败：{e}"))?;
        let code = resp.status().as_u16();
        if (300..400).contains(&code) {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or("蓝奏页面跳转次数过多，请重新解析")?;
            let next = absolutize(&current, loc);
            let next_host = host_of(&next);
            if next_host.is_empty() || !is_lanzou_host(&next_host) {
                return Err("蓝奏分享链接无效".into());
            }
            current = next;
            continue;
        }
        let body = resp.text().await.unwrap_or_default();
        if body.len() > 2_000_000 {
            return Err("蓝奏分享页面过大或异常".into());
        }
        // 分享页可能先返回 acw_sc__v2 人机校验页：计算 Cookie 后重放
        if let Some(challenge) = lanzou_crypto::challenge_cookie(&body) {
            if !challenged.insert(host.clone()) {
                return Err("蓝奏需要进一步验证，请在分享页完成验证后重试".into());
            }
            set_cookie(&host, "acw_sc__v2", &challenge);
            continue;
        }
        if body.contains("文件已取消") || body.contains("不存在") {
            return Err("蓝奏文件已取消分享或不存在".into());
        }
        if body.contains("请求过于频繁") || body.contains("稍后再试") {
            return Err("蓝奏请求过于频繁，请稍后再试".into());
        }
        return Ok(body);
    }
    Err("蓝奏页面跳转次数过多，请重新解析".into())
}

async fn fetch_page(url: &str, referer: Option<&str>, cookie: Option<&str>) -> crate::ApiResult<String> {
    let client = crate::http::api_client().await;
    let mut req = client
        .get(url)
        .header("User-Agent", WEB_UA)
        .header("Referer", referer.unwrap_or(url));
    let c = merged_cookie(&host_of(url), cookie);
    if !c.is_empty() {
        req = req.header("Cookie", c);
    }
    let resp = req.send().await.map_err(|e| format!("蓝奏请求失败：{e}"))?;
    if !resp.status().is_success() {
        return Err("蓝奏文件已取消分享或不存在".into());
    }
    Ok(resp.text().await.unwrap_or_default())
}

/// 表单 POST（X-Requested-With；返回 JSON；429 / 验证页转中文错误）。
async fn form_post(
    url: &str,
    fields: &[(&str, &str)],
    referer: &str,
    origin: &str,
    cookie: Option<&str>,
) -> crate::ApiResult<Value> {
    let body = form_post_raw(url, fields, referer, origin, cookie).await?;
    serde_json::from_str(&body).map_err(|_| {
        if body.trim_start().starts_with('<') {
            "蓝奏返回了验证页面，请稍后重试或在分享页完成验证".to_string()
        } else {
            "蓝奏解析服务响应异常，请稍后重试".to_string()
        }
    })
}

async fn form_post_raw(
    url: &str,
    fields: &[(&str, &str)],
    referer: &str,
    origin: &str,
    cookie: Option<&str>,
) -> crate::ApiResult<String> {
    let client = no_redirect_client().await;
    let mut req = client
        .post(url)
        .header("User-Agent", WEB_UA)
        .header("Referer", referer)
        .header("Origin", origin)
        .header("X-Requested-With", "XMLHttpRequest");
    let c = merged_cookie(&host_of(url), cookie);
    if !c.is_empty() {
        req = req.header("Cookie", c);
    }
    let resp = req.form(fields).send().await.map_err(|e| format!("蓝奏解析服务响应异常：{e}"))?;
    let status = resp.status().as_u16();
    if status == 429 {
        return Err("蓝奏请求过于频繁，请稍后再试".into());
    }
    let body = resp.text().await.unwrap_or_default();
    if body.len() > 4_000_000 {
        return Err("蓝奏解析服务返回内容过大，请稍后重试".into());
    }
    if !(200..300).contains(&status) && body.trim().is_empty() {
        return Err(format!("蓝奏解析服务响应异常（HTTP {status}），请稍后重试"));
    }
    Ok(body)
}

fn validate_ajax(json: &Value) -> crate::ApiResult<()> {
    if json.get("zt").and_then(Value::as_i64).unwrap_or(0) == 1 {
        return Ok(());
    }
    let inf = jstr(json, "inf");
    Err(if inf.contains("密码") || inf.contains("提取码") {
        "蓝奏提取码错误，请检查后重新解析".to_string()
    } else if inf.contains("不存在") || inf.contains("取消") || inf.contains("过期") || inf.contains("删除") {
        "蓝奏文件已取消分享或不存在".to_string()
    } else if inf.contains("频繁") || inf.contains("次数") || inf.contains("稍后") {
        "蓝奏请求过于频繁，请稍后再试".to_string()
    } else {
        "蓝奏解析失败，请确认分享链接和提取码后重试".to_string()
    })
}

/// 文件夹分页列表（filemoreajax；zt：1 继续 / 2 结束 / 3 提取码错 / 4 限流重试）。
async fn list_share_folder(page: &SharePage, pwd: Option<&str>, _dir_fid: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let params = page
        .folder_params
        .as_ref()
        .ok_or("蓝奏分享分页异常，请重试")?;
    let mut all = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut pg: i32 = 1;
    while pg <= MAX_FOLDER_PAGES {
        let mut attempt = 0;
        let mut body: Option<Value> = None;
        while attempt <= 2 {
            let pg_str = pg.to_string();
            match form_post(
                &format!("{}/filemoreajax.php", page.base_url),
                &[
                    ("lx", params.lx.as_str()),
                    ("fid", params.fid.as_str()),
                    ("t", params.t.as_str()),
                    ("k", params.k.as_str()),
                    ("pwd", pwd.unwrap_or("")),
                    ("pg", pg_str.as_str()),
                ],
                &page.share_url,
                &page.base_url,
                None,
            )
            .await
            {
                Ok(json) => {
                    body = Some(json);
                    break;
                }
                Err(_) => {
                    attempt += 1;
                    if attempt > 2 {
                        return Err("蓝奏请求过于频繁，请稍后再试".into());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                }
            }
        }
        let Some(json) = body else { break };
        let zt = json.get("zt").and_then(Value::as_i64).unwrap_or(0);
        match zt {
            1 => {}
            2 => return Ok(all),
            3 => return Err("蓝奏提取码错误，请检查后重新解析".into()),
            4 => {
                pg -= 1;
                if attempt >= 2 {
                    return Err("蓝奏请求过于频繁，请稍后再试".into());
                }
            }
            _ => return Err("蓝奏解析失败，请确认分享链接和提取码后重试".into()),
        }
        let Some(arr) = json.get("text").and_then(Value::as_array) else { break };
        if arr.is_empty() {
            break;
        }
        let mut added = 0;
        for item in arr {
            let id = jstr(item, "id");
            if id.is_empty() || !seen.insert(id.clone()) {
                continue;
            }
            all.push(CloudFile {
                fid: id,
                fname: first_non_blank(&[&jstr(item, "name_all"), &jstr(item, "name")]),
                fsize: parse_display_size(&jstr(item, "size")),
                isdir: false,
                pdir_fid: String::new(),
                fid_token: String::new(),
                modify_time: jstr(item, "time"),
                source_fid: String::new(),
            });
            added += 1;
        }
        if added == 0 {
            return Err("蓝奏分页重复，请重新打开目录".into());
        }
        pg += 1;
    }
    Ok(all)
}

/// 下载接口 URL：优先页面里的 `domain1`/`domain2`（新版在 apifile.woozooo.com，跨域），
/// 其次页面中出现的绝对 ajaxm/ajaxfile 地址，最后回退同源。
fn resolve_ajax_url(html: &str, origin: &str, file_id: &str, with_pwd: bool) -> String {
    let candidate = js_var(html, "domain1")
        .filter(|d| d.contains("/ajax"))
        .or_else(|| js_var(html, "domain2").filter(|d| d.contains("/ajax")))
        .or_else(|| re_cache().ajax_abs.find(html).map(|m| m.as_str().to_string()));
    if let Some(c) = candidate.filter(|c| !c.trim().is_empty()) {
        return c;
    }
    if with_pwd {
        format!("{origin}/ajaxfile.php?file={file_id}")
    } else {
        format!("{origin}/ajaxm.php?file={file_id}")
    }
}

/// 获取分享文件下载直链（匿名）。
async fn share_download_from_page(page: &SharePage, file: &CloudFile, pwd: Option<&str>) -> crate::ApiResult<DownloadLink> {
    let origin = page.base_url.clone();
    // 同源 iframe 下载页
    let mut html = page.html.clone();
    if let Some(iframe) = page.iframe_url.as_deref() {
        if let Ok(iframe_uri) = url::Url::parse(iframe) {
            let share_host = url::Url::parse(&page.share_url).ok().and_then(|u| u.host_str().map(str::to_string));
            let same = iframe_uri.host_str().is_some_and(|h| {
                share_host.as_deref().is_some_and(|s| h.eq_ignore_ascii_case(s))
            });
            if same {
                html = fetch_page(iframe, Some(&page.share_url), None).await?;
            } else if iframe_uri.host_str().is_some() {
                return Err("蓝奏下载页面地址异常，请检查分享链接".into());
            }
        }
    }
    let re = re_cache();
    let file_id = page
        .file_id
        .clone()
        .or_else(|| re.ajax_file_id.captures(&html).and_then(|c| c.get(1).map(|m| m.as_str().to_string())))
        .or_else(|| re.file_loose.captures(&html).and_then(|c| c.get(1).map(|m| m.as_str().to_string())))
        .ok_or("蓝奏解析失败，请确认分享链接和提取码后重试")?;
    let with_pwd = pwd.is_some_and(|p| !p.trim().is_empty());
    let ajax_url = resolve_ajax_url(&html, &origin, &file_id, with_pwd);
    // 新版页面签名变量为 wp_sign（旧版为 sign）
    let sign = js_var(&html, "wp_sign")
        .or_else(|| js_var(&html, "sign"))
        .or_else(|| input_value(&html, "sign"))
        .ok_or("蓝奏分享页缺少下载参数，请重新解析")?;
    let ajax_data = js_var(&html, "ajaxdata");
    let kd = js_var_raw(&html, "kdns").unwrap_or_else(|| "1".to_string());
    let mut fields: Vec<(&str, String)> = vec![("action", "downprocess".to_string()), ("sign", sign)];
    if with_pwd {
        fields.push(("p", pwd.unwrap_or("").to_string()));
        fields.push(("kd", "1".to_string()));
    } else {
        // 新版无密码协议：websignkey/signs 用 ajaxdata，websign 空，kd 用 kdns
        let key = ajax_data
            .clone()
            .or_else(|| js_var(&html, "websignkey"))
            .or_else(|| input_value(&html, "websignkey"))
            .unwrap_or_default();
        fields.push(("signs", js_var(&html, "signs").unwrap_or_else(|| key.clone())));
        fields.push(("websignkey", key));
        fields.push(("websign", js_var(&html, "websign").unwrap_or_default()));
        fields.push(("kd", kd));
        fields.push(("ves", "1".to_string()));
    }
    let fields_ref: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let ajax_json = form_post(&ajax_url, &fields_ref, &page.share_url, &origin, None).await?;
    validate_ajax(&ajax_json)?;
    let dom = jstr(&ajax_json, "dom");
    let rel = jstr(&ajax_json, "url");
    if dom.trim().is_empty() || rel.trim().is_empty() || rel.starts_with('/') || rel.contains("://") {
        return Err("蓝奏解析失败，请确认分享链接和提取码后重试".into());
    }
    let dom_uri = url::Url::parse(&dom).map_err(|_| "蓝奏解析失败，请确认分享链接和提取码后重试".to_string())?;
    let jump = format!("{}://{}/file/{}", dom_uri.scheme(), dom_uri.host_str().unwrap_or(""), rel);
    let (final_url, size) = probe_and_verify(&jump, &origin).await?;
    Ok(DownloadLink {
        fid: file.fid.clone(),
        filename: if file.fname.is_empty() { jstr(&ajax_json, "inf") } else { file.fname.clone() },
        download_url: final_url,
        size,
        ..Default::default()
    })
}

/// 个人盘文件下载：蓝奏云未提供个人盘直链接口——先用 task=22 生成该文件的分享链接，
/// 再走匿名分享的下载链路取直链。
async fn get_personal_download_link(
    cookie: &str,
    uid: &str,
    vei: &str,
    file_id: &str,
    file_name: &str,
) -> crate::ApiResult<DownloadLink> {
    let info = create_file_share(cookie, uid, vei, file_id).await?;
    let page = resolve_share(&info.share_url, Some(&info.passcode)).await?;
    let file = page.single_file.clone().unwrap_or_else(|| CloudFile {
        fid: page.share_url.clone(),
        fname: file_name.to_string(),
        fsize: 0,
        isdir: false,
        pdir_fid: String::new(),
        fid_token: String::new(),
        modify_time: String::new(),
        source_fid: String::new(),
    });
    share_download_from_page(&page, &file, Some(&info.passcode)).await
}

// ---------- 下载节点探测（HEAD 循环 + 验证页处理） ----------

struct HeadResult {
    code: u16,
    location: Option<String>,
    size: i64,
    content_type: Option<String>,
}

async fn head_request(url: &str, share_origin: &str) -> crate::ApiResult<HeadResult> {
    let client = no_redirect_client().await;
    let mut req = client
        .head(url)
        .header("User-Agent", WEB_UA)
        .header("Referer", format!("{share_origin}/"));
    let c = merged_cookie(&host_of(url), Some(DOWN_IP_COOKIE));
    if !c.is_empty() {
        req = req.header("Cookie", c);
    }
    let resp = req.send().await.map_err(|e| format!("蓝奏下载地址暂时不可用：{e}"))?;
    let headers = resp.headers().clone();
    let cr = headers
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.rsplit('/').next().and_then(|n| n.parse::<i64>().ok()).unwrap_or(0));
    let size = match cr {
        Some(n) => n,
        None if resp.status().as_u16() == 200 => headers
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0),
        None => 0,
    };
    Ok(HeadResult {
        code: resp.status().as_u16(),
        location: headers
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        size,
        content_type: headers
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
    })
}

/// HEAD 未给大小时的 GET Range 兜底（bytes=0-8191，读 Content-Range）。
async fn range_probe(url: &str, share_origin: &str) -> (String, i64) {
    let client = no_redirect_client().await;
    let mut req = client
        .get(url)
        .header("User-Agent", WEB_UA)
        .header("Referer", format!("{share_origin}/"))
        .header("Range", "bytes=0-8191");
    let c = merged_cookie(&host_of(url), Some(DOWN_IP_COOKIE));
    if !c.is_empty() {
        req = req.header("Cookie", c);
    }
    let Ok(resp) = req.send().await else {
        return (url.to_string(), 0);
    };
    let size = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.rsplit('/').next().and_then(|n| n.parse::<i64>().ok()))
        .unwrap_or(0);
    (url.to_string(), size)
}

async fn http_get_text(url: &str, referer: Option<&str>) -> String {
    let client = crate::http::api_client().await;
    let mut req = client.get(url).header("User-Agent", WEB_UA);
    if let Some(referer) = referer {
        req = req.header("Referer", referer);
    }
    let c = merged_cookie(&host_of(url), Some(DOWN_IP_COOKIE));
    if !c.is_empty() {
        req = req.header("Cookie", c);
    }
    resp_text(req).await
}

async fn resp_text(req: reqwest::RequestBuilder) -> String {
    match req.send().await {
        Ok(resp) => resp.text().await.unwrap_or_default(),
        Err(_) => String::new(),
    }
}

/// 下载节点循环探测：3xx 跟随 / HTML 验证页处理（acw 挑战 + 「验证并下载」提交）/ 大小探测。
async fn probe_and_verify(jump: &str, share_origin: &str) -> crate::ApiResult<(String, i64)> {
    let mut url = jump.to_string();
    // 下载节点要求注入 down_ip=1 Cookie
    set_cookie(&host_of(&url), "down_ip", "1");
    let mut confirmed_hosts = std::collections::HashSet::new();
    let mut challenges = std::collections::HashSet::new();
    let mut visited = std::collections::HashSet::new();
    for _ in 0..8 {
        let uri = url::Url::parse(&url).map_err(|_| "蓝奏下载地址暂时不可用，请稍后重试".to_string())?;
        let host = uri.host_str().unwrap_or("").to_string();
        if host.is_empty() {
            return Err("蓝奏下载地址暂时不可用，请稍后重试".into());
        }
        if !visited.insert(url.clone()) {
            return Err("蓝奏下载地址循环跳转，请重新解析".into());
        }
        let origin_of_url = format!("{}://{}", uri.scheme(), uri.host_str().unwrap_or(""));
        let response = head_request(&url, share_origin).await?;
        if (300..400).contains(&response.code) {
            let loc = response
                .location
                .ok_or("蓝奏下载地址暂时不可用，请稍后重试")?;
            url = absolutize(&origin_of_url, &loc);
            continue;
        }
        if response.code == 200 || response.code == 206 {
            let size = response.size;
            let content_type = response.content_type.unwrap_or_default();
            let is_html = content_type.contains("text/html");
            if is_html {
                let body = http_get_text(&url, Some(&format!("{share_origin}/"))).await;
                // 下载节点可能先返回 acw_sc__v2 人机校验页：计算 Cookie 后重放
                if let Some(challenge) = lanzou_crypto::challenge_cookie(&body) {
                    if !challenges.insert(host.clone()) {
                        return Err("蓝奏需要进一步验证，请在分享页完成验证后重试".into());
                    }
                    set_cookie(&host, "acw_sc__v2", &challenge);
                    continue;
                }
                if body.contains("验证并下载") {
                    if confirmed_hosts.insert(host.clone()) {
                        if let Some(verified) = submit_verify(&url, &body, share_origin).await? {
                            url = verified;
                            continue;
                        }
                    }
                    return Err("蓝奏需要进一步验证，请在分享页完成验证后重试".into());
                }
                return Err("蓝奏返回的是验证页面，未创建下载任务，请在分享页完成验证后重试".into());
            }
            // HEAD 未给大小：回退 GET Range
            if size <= 0 {
                let (_, probed) = range_probe(&url, share_origin).await;
                if probed > 0 {
                    return Ok((url, probed));
                }
            }
            return Ok((url, size));
        }
        if response.code == 403 || response.code == 404 || response.code == 410 {
            return Err("蓝奏下载地址已失效，请稍后重新解析".into());
        }
        if response.code == 429 {
            return Err("蓝奏下载请求过于频繁，请稍后再试".into());
        }
        let (_, probed) = range_probe(&url, share_origin).await;
        if probed > 0 {
            return Ok((url, probed));
        }
        return Err("蓝奏下载地址暂时不可用，请稍后重试".into());
    }
    Err("蓝奏下载地址暂时不可用，请稍后重试".into())
}

/// 提交「验证并下载」，返回新的直链 URL 或 None。
async fn submit_verify(node_url: &str, html: &str, _share_origin: &str) -> crate::ApiResult<Option<String>> {
    let Ok(uri) = url::Url::parse(node_url) else { return Ok(None) };
    let re = re_cache();
    // 新版确认页：data : { 'file':'<base64>','el':el,'sign':'<base64>' }
    let data_match: Option<String> = re
        .data_obj
        .captures_iter(html)
        .map(|c| c.get(1).map(|m| m.as_str().to_string()).unwrap_or_default())
        .find(|body| body.contains("'file'") || body.contains("\"file\""));
    let file = data_match
        .as_deref()
        .and_then(|body| re.file_in_data.captures(body).and_then(|c| c.get(1).map(|m| m.as_str().to_string())))
        .or_else(|| re.file_in_input.captures(html).and_then(|c| c.get(1).map(|m| m.as_str().to_string())));
    let Some(file) = file else { return Ok(None) };
    let sign = data_match
        .as_deref()
        .and_then(|body| re.sign_in_data.captures(body).and_then(|c| c.get(1).map(|m| m.as_str().to_string())))
        .or_else(|| js_var(html, "sign"))
        .or_else(|| input_value(html, "sign"));
    let Some(sign) = sign else { return Ok(None) };
    // 节点页面 2 秒后才显示按钮，需等同样时长再提交
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let ajax_url = match uri.join("ajax.php") {
        Ok(joined) => joined.to_string(),
        Err(_) => format!("{}://{}/ajax.php", uri.scheme(), uri.host_str().unwrap_or("")),
    };
    let node_origin = format!("{}://{}", uri.scheme(), uri.host_str().unwrap_or(""));
    let json = form_post(&ajax_url, &[("file", file.as_str()), ("el", "2"), ("sign", sign.as_str())], node_url, &node_origin, None)
        .await
        .map_err(|_| "蓝奏下载验证服务暂时不可用，请稍后重试".to_string())?;
    let zt = json.get("zt").and_then(Value::as_i64).unwrap_or(0);
    let url = jstr(&json, "url");
    if zt != 1 || url.is_empty() {
        // zt!=1 时 url 字段承载错误文案（如「验证码错误」）
        return Err(if url.is_empty() {
            "蓝奏需要进一步验证，请在分享页完成验证后重试".to_string()
        } else {
            url
        });
    }
    if url == "?SignError" {
        return Err("蓝奏下载验证已过期，请重新解析".into());
    }
    Ok(Some(url))
}

// ---------------------------------------------------------------------------
// 分享解析（LanzouResolveRepository.kt，匿名）
// ---------------------------------------------------------------------------

pub async fn create_session(url: &str, pwd: Option<&str>, _cred: &str) -> crate::ApiResult<ShareSession> {
    let page = resolve_share(url, pwd).await?;
    if page.needs_pwd && pwd.is_none_or(|p| p.trim().is_empty()) {
        return Err("此蓝奏分享需要提取码，请填写后重新解析".into());
    }
    let session = ShareSession {
        share_id: page.share_url.clone(),
        stoken: pwd.unwrap_or("").to_string(),
        title: page.title.clone(),
    };
    page_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(page.share_url.clone(), Arc::new(page));
    Ok(session)
}

fn cached_page(session: &ShareSession) -> crate::ApiResult<Arc<SharePage>> {
    page_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&session.share_id)
        .cloned()
        .ok_or_else(|| "蓝奏分享会话已失效，请重新解析".to_string())
}

pub async fn list_files(session: &ShareSession, dir_fid: &str, _cred: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let page = cached_page(session)?;
    let pwd = session.stoken.trim().check_non_empty();
    if page.is_folder {
        list_share_folder(&page, pwd.as_deref(), dir_fid).await
    } else {
        Ok(page.single_file.clone().into_iter().collect())
    }
}

pub async fn get_share_download_link(session: &ShareSession, file: &CloudFile, _cred: &str) -> crate::ApiResult<DownloadLink> {
    let page = cached_page(session)?;
    let pwd = session.stoken.trim().check_non_empty();
    share_download_from_page(&page, file, pwd.as_deref()).await
}

pub async fn get_share_download_link_without_save(session: &ShareSession, file: &CloudFile, cred: &str) -> crate::ApiResult<DownloadLink> {
    get_share_download_link(session, file, cred).await
}

pub async fn get_guest_share_download_link(session: &ShareSession, file: &CloudFile) -> crate::ApiResult<DownloadLink> {
    let page = cached_page(session)?;
    let pwd = session.stoken.trim().check_non_empty();
    share_download_from_page(&page, file, pwd.as_deref()).await
}

pub async fn transfer_file(
    _session: &ShareSession,
    _file: &CloudFile,
    _to_dir_fid: &str,
    _cred: &str,
    _skip_space_check: bool,
) -> crate::ApiResult<Option<String>> {
    Err("蓝奏分享暂不支持直接转存，请下载后上传".into())
}

pub async fn cleanup_temp_dir(_dir_fid: &str, _cred: &str) -> crate::ApiResult<()> {
    Ok(())
}

pub async fn ensure_batch_space(_sizes: &[i64], _cred: &str) -> crate::ApiResult<()> {
    Ok(())
}

/// 空串归 None 的小帮手（stoken 的提取码语义）。
trait CheckNonEmpty {
    fn check_non_empty(&self) -> Option<String>;
}

impl CheckNonEmpty for str {
    fn check_non_empty(&self) -> Option<String> {
        (!self.is_empty()).then(|| self.to_string())
    }
}

// ---------------------------------------------------------------------------
// 云盘文件操作（CloudGateway 的蓝奏经典分支）
// ---------------------------------------------------------------------------

/// 未登录抛错取 (cookie, uid, vei)；uid/vei 由 Cookie 实时解析（无本地缓存）。
async fn require_login() -> crate::ApiResult<(String, String, String)> {
    let acc = crate::db::global()
        .lanzou_primary()
        .filter(|a| !a.cookie.trim().is_empty())
        .ok_or_else(|| "未登录蓝奏云".to_string())?;
    let params = fetch_login_params(&acc.cookie)
        .await
        .map_err(|_| "蓝奏登录态已失效，请重新登录".to_string())?;
    Ok((acc.cookie, params.uid, params.vei))
}

/// 蓝奏 fid 前缀（d:/f:）转数字 id（对齐桌面 folderNumeric/fileNumeric）。
fn lz_num(fid: &str) -> &str {
    fid.strip_prefix(FOLDER_PREFIX)
        .or_else(|| fid.strip_prefix(FILE_PREFIX))
        .unwrap_or(fid)
}

pub async fn cloud_list(dir_fid: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let (cookie, uid, vei) = require_login().await?;
    list_cloud_files(&cookie, &uid, &vei, dir_fid).await
}

pub async fn cloud_mkdir(dir_fid: &str, name: &str) -> crate::ApiResult<()> {
    let (cookie, uid, vei) = require_login().await?;
    create_folder(&cookie, &uid, &vei, dir_fid, name).await?;
    Ok(())
}

pub async fn cloud_rename(file: &CloudFile, new_name: &str) -> crate::ApiResult<()> {
    let (cookie, uid, vei) = require_login().await?;
    if file.isdir {
        rename_folder(&cookie, &uid, &vei, lz_num(&file.fid), new_name).await
    } else {
        rename_file(&cookie, &uid, &vei, lz_num(&file.fid), new_name).await
    }
}

pub async fn cloud_move(files: &[CloudFile], target_fid: &str, _target_path: Option<&str>) -> crate::ApiResult<()> {
    let (cookie, uid, vei) = require_login().await?;
    for file in files.iter().filter(|f| !f.isdir) {
        move_file(&cookie, &uid, &vei, lz_num(target_fid), lz_num(&file.fid)).await?;
    }
    Ok(())
}

pub async fn cloud_delete(files: &[CloudFile]) -> crate::ApiResult<()> {
    let (cookie, uid, vei) = require_login().await?;
    for file in files {
        if file.isdir {
            delete_folder(&cookie, &uid, &vei, lz_num(&file.fid)).await?;
        } else {
            delete_file(&cookie, &uid, &vei, lz_num(&file.fid)).await?;
        }
    }
    Ok(())
}

pub async fn cloud_quota() -> crate::ApiResult<Option<QuotaInfo>> {
    // 蓝奏云官方无容量接口
    Ok(None)
}

pub async fn cloud_download_link(file: &CloudFile) -> crate::ApiResult<DownloadLink> {
    let (cookie, uid, vei) = require_login().await?;
    get_personal_download_link(&cookie, &uid, &vei, lz_num(&file.fid), &file.fname).await
}

pub async fn cloud_create_share(_fids: &[String], _title: &str, _passcode: &str, _expired_type: i32) -> crate::ApiResult<String> {
    Err("该平台暂不支持创建分享".into())
}

// ---------------------------------------------------------------------------
// 账号
// ---------------------------------------------------------------------------

/// 当前登录 Cookie；空串 = 游客。
pub async fn credential() -> String {
    crate::db::global().lanzou_primary().map(|a| a.cookie).unwrap_or_default()
}

/// 校验 Cookie 是否包含 ylogin 与 phpdisk_info 且能取得 uid/vei，成功则落库。
pub async fn login_cookie(credential: &str, new_account: bool) -> crate::ApiResult<bool> {
    let c = credential.trim();
    if c.is_empty() {
        return Ok(false);
    }
    if !c.contains("ylogin") || !c.contains("phpdisk_info") {
        return Ok(false);
    }
    let params = match fetch_login_params(c).await {
        Ok(p) => p,
        Err(_) => return Ok(false),
    };
    if params.uid.is_empty() || params.vei.is_empty() {
        return Ok(false);
    }
    let existing = crate::db::global().lanzou_primary();
    // resolveAccountSlot：无账号 → 平台常量主键 + 主账号；「添加账号」→ 新主键非主账号；重登 → 覆盖主账号行
    let (slot_id, is_primary, remark) = if new_account && existing.is_some() {
        (format!("lanzou-{}", base36_now()), false, String::new())
    } else {
        match &existing {
            None => ("lanzou".to_string(), true, String::new()),
            Some(a) => (a.id.clone(), a.is_primary, a.remark.clone()),
        }
    };
    let account = crate::db::QuarkAccount {
        id: slot_id,
        cookie: c.to_string(),
        nickname: "蓝奏云用户".to_string(),
        updated_at: crate::db::now_millis(),
        is_primary,
        remark,
    };
    crate::db::global()
        .lanzou_upsert(&account)
        .map_err(|e| format!("登录态保存失败：{e}"))?;
    Ok(true)
}

/// 新账号主键：`<平台>-<时间戳36进制>`。
fn base36_now() -> String {
    let mut n = crate::db::now_millis() as u64;
    if n == 0 {
        return "0".to_string();
    }
    let digits = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    while n > 0 {
        out.push(digits[(n % 36) as usize] as char);
        n /= 36;
    }
    out.into_iter().rev().collect()
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// 固定向量：arg1 = "0123456789abcdef" 重复 2.5 次（40 位）。
    /// 手工按 POS 重排 + MASK 异或得 acw_sc__v2（见 LanzouCrypto.kt 的算法语义）。
    #[test]
    fn acw_sc_v2_fixed_vector() {
        let arg1 = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(arg1.len(), 40);
        assert_eq!(lanzou_crypto::acw_sc_v2(arg1), "d2c7186598ab1a508a4f6064e4fa746323ab17c6");
    }

    #[test]
    fn challenge_cookie_detection() {
        // 校验页含 arg1='...'（40 位 hex）
        let html = r#"<script>var arg1='0123456789abcdef0123456789abcdef01234567';</script>"#;
        assert_eq!(
            lanzou_crypto::challenge_cookie(html).as_deref(),
            Some("d2c7186598ab1a508a4f6064e4fa746323ab17c6")
        );
        // 大写 hex 也识别
        let html = r#"arg1 = '0123456789ABCDEF0123456789ABCDEF01234567'"#;
        assert!(lanzou_crypto::challenge_cookie(html).is_some());
        // 长度不符 / 无 arg1 → None
        assert!(lanzou_crypto::challenge_cookie("arg1='1234'").is_none());
        assert!(lanzou_crypto::challenge_cookie("<html>普通页面</html>").is_none());
    }

    #[test]
    fn host_and_url_helpers() {
        assert!(is_lanzou_host("wwap.lanzouj.com"));
        assert!(is_lanzou_host("pan.lanzoui.com"));
        assert!(is_lanzou_host("WWAP.LANZOUX.COM"));
        assert!(is_lanzou_host("www.lanzous.com"));
        assert!(!is_lanzou_host("www.ilanzou.com"));
        assert!(!is_lanzou_host("example.com"));
        // 规范化：http→https、去 fragment、去尾斜杠
        assert_eq!(normalize_share_url("http://wwap.lanzouj.com/iAB12c"), "https://wwap.lanzouj.com/iAB12c");
        assert_eq!(normalize_share_url("https://wwap.lanzouj.com/iAB12c#frag"), "https://wwap.lanzouj.com/iAB12c");
        assert_eq!(normalize_share_url(" https://wwap.lanzouj.com/iAB12c/ "), "https://wwap.lanzouj.com/iAB12c");
        // 绝对化
        assert_eq!(absolutize("https://a.b/c/d", "/x"), "https://a.b/x");
        assert_eq!(absolutize("https://a.b/c/d", "x"), "https://a.b/x");
        assert_eq!(absolutize("https://a.b/c", "https://other/z"), "https://other/z");
        // 展示尺寸
        assert_eq!(parse_display_size("1.5 M"), (1.5 * 1024.0 * 1024.0) as i64);
        assert_eq!(parse_display_size("300 K"), 300 * 1024);
        assert_eq!(parse_display_size("2 G"), 2 * 1024 * 1024 * 1024);
        assert_eq!(parse_display_size("1024"), 1024);
        assert_eq!(parse_display_size(""), 0);
    }

    #[test]
    fn display_size_from_page_text() {
        // 「文件大小：1.5 M」页面正则 → parseDisplaySize("1.5 M")
        let html = "文件大小：1.5 M";
        let m = re_cache().display_size.captures(html).unwrap();
        let size = parse_display_size(&format!("{} {}", m.get(1).unwrap().as_str(), m.get(2).unwrap().as_str()));
        assert_eq!(size, (1.5 * 1024.0 * 1024.0) as i64);
    }

    #[test]
    fn js_var_extraction() {
        let html = r#"<script>var sign = 'abc123'; let kdns = 0; var ajaxdata="XY";</script>"#;
        assert_eq!(js_var(html, "sign").as_deref(), Some("abc123"));
        assert_eq!(js_var_raw(html, "kdns").as_deref(), Some("0"));
        assert_eq!(js_var(html, "ajaxdata").as_deref(), Some("XY"));
        assert_eq!(js_var(html, "missing"), None);
        // input value
        let html = r#"<input type="hidden" name="sign" value="s9">"#;
        assert_eq!(input_value(html, "sign").as_deref(), Some("s9"));
        // ajax URL 解析
        let html = r#"var domain1 = "https://apifile.woozooo.com/ajaxm.php?file=123";"#;
        assert_eq!(resolve_ajax_url(html, "https://wwap.lanzouj.com", "123", false), "https://apifile.woozooo.com/ajaxm.php?file=123");
        assert_eq!(resolve_ajax_url("", "https://wwap.lanzouj.com", "123", false), "https://wwap.lanzouj.com/ajaxm.php?file=123");
        assert_eq!(resolve_ajax_url("", "https://wwap.lanzouj.com", "123", true), "https://wwap.lanzouj.com/ajaxfile.php?file=123");
    }

    #[test]
    fn title_extraction() {
        assert_eq!(extract_title("<title>我的文件 - 蓝奏云</title>"), "我的文件");
        assert_eq!(extract_title("<title>需要密码</title>"), "");
        assert_eq!(extract_title(r#"<div class="n">名称A</div>"#), "名称A");
        assert_eq!(extract_title(r#"var filename = 'name.js'"#), "name.js");
    }

    #[test]
    fn login_params_extraction() {
        let html = r#"url:'/doupload.php?uid=4133097', data:{ 'vei':'B1UHVFBWVQgFB1JWAFo=' }"#;
        let p = extract_login_params(html).unwrap();
        assert_eq!(p.uid, "4133097");
        assert_eq!(p.vei, "B1UHVFBWVQgFB1JWAFo=");
        assert!(extract_login_params("<html>no params</html>").is_err());
    }

    #[test]
    fn validate_ajax_messages() {
        let json: Value = serde_json::from_str(r#"{"zt":1}"#).unwrap();
        assert!(validate_ajax(&json).is_ok());
        let json: Value = serde_json::from_str(r#"{"zt":0,"inf":"密码不正确"}"#).unwrap();
        assert_eq!(validate_ajax(&json).unwrap_err(), "蓝奏提取码错误，请检查后重新解析");
        let json: Value = serde_json::from_str(r#"{"zt":0,"inf":"文件不存在"}"#).unwrap();
        assert_eq!(validate_ajax(&json).unwrap_err(), "蓝奏文件已取消分享或不存在");
        let json: Value = serde_json::from_str(r#"{"zt":0,"inf":"操作频繁"}"#).unwrap();
        assert_eq!(validate_ajax(&json).unwrap_err(), "蓝奏请求过于频繁，请稍后再试");
        let json: Value = serde_json::from_str(r#"{"zt":0,"inf":"其它"}"#).unwrap();
        assert_eq!(validate_ajax(&json).unwrap_err(), "蓝奏解析失败，请确认分享链接和提取码后重试");
    }

    #[test]
    fn share_info_building() {
        let info = build_share_info("iAB12c", "pan.lanzoui.com", "ab12");
        assert_eq!(info.share_url, "https://pan.lanzoui.com/iAB12c");
        assert_eq!(info.passcode, "ab12");
        // raw 已是完整 URL
        let info = build_share_info("https://x.y/z", "", "");
        assert_eq!(info.share_url, "https://x.y/z");
        // domain 带 https 前缀
        let info = build_share_info("/file/1", "https://d.example.com", "");
        assert_eq!(info.share_url, "https://d.example.com/file/1");
    }

    #[test]
    fn js_var_handles_empty_placeholder_and_word_boundary() {
        // 1) 重复声明：先空后真值 → 取最后一个非空值
        let html = "function down_p(){\n  var isngis = '';\n  var isngis = 'A2UFOwEwADFVXAY5BTVW';\n}";
        assert_eq!(js_var(html, "isngis").as_deref(), Some("A2UFOwEwADFVXAY5BTVW"));
        // 2) 随机变量名同样可取值
        assert_eq!(
            js_var("var vidksek = 'AGZbZQ08VWQGDwM8';", "vidksek").as_deref(),
            Some("AGZbZQ08VWQGDwM8")
        );
        // 3) postsign / posign 不会被当作 sign
        let html = "var postsign = 'c';\nvar posign = '?';";
        assert_eq!(js_var(html, "sign"), None);
        assert_eq!(js_var(html, "postsign").as_deref(), Some("c"));
        // 4) 只有空占位 → None
        assert_eq!(js_var("var isngis = '';", "isngis"), None);
        // 5) 旧 wp_sign 写法保持可用
        assert_eq!(js_var("var wp_sign = 'abc123';", "wp_sign").as_deref(), Some("abc123"));
        // 域名族补 lanzn
        assert!(is_lanzou_host("wwp.lanzn.com"));
        assert!(is_lanzou_host("lanzn.cn"));
    }

    #[test]
    fn lz_prefix_strip() {
        assert_eq!(lz_num("d:123"), "123");
        assert_eq!(lz_num("f:456"), "456");
        assert_eq!(lz_num("789"), "789");
    }
}
