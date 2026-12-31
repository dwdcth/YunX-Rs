//! 123 云盘（Pan123Api.kt + Pan123Constants.kt + Pan123DeviceId.kt + Pan123LoginSupport.kt +
//! Pan123AccountRepository.kt + Pan123ResolveRepository.kt 的 Rust 移植）。
//!
//! ⚠️ 本文件签名已冻结（cloud/mod.rs 依赖）；内部实现可自由组织。
//!
//! 鉴权体系（Kotlin 文档注释 §3.2 / §6）：
//! - 登录 `user.123pan.cn/api/user/sign_in`：无需签名，返回 JWT（data.token）；
//! - 分享列表 `yun.123pan.cn/b/api/share/get`：匿名、无需签名；
//! - 其余 yun.123pan.cn / www.123865.com 鉴权请求：必须带 `auth-key` / `auth-value` 签名头
//!   （CRC32 派生，见 [make_sign_with]）。
//! 分享下载无需转存：直接拿 ShareKey + FileID + S3KeyFlag + Etag + Size 换 DownloadURL。

use serde_json::{Value, json};

use crate::share_link::{CloudFile, DownloadLink, QuotaInfo, ShareSession};

/// 123 网页 User-Agent（对齐 Pan123Constants.WEB_UA）。
pub const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/127.0.0.0 Safari/537.36";
/// 永久分享的过期时间（文档 §5.10：永久=2099-12-12T08:00:00+08:00）。
pub const EXPIRATION_FOREVER: &str = "2099-12-12T08:00:00+08:00";

// ---------- 基址与端点（Pan123Constants） ----------

const LOGIN_BASE: &str = "https://user.123pan.cn";
#[allow(dead_code)] // 对齐 Kotlin 常量表保留，供协议演进复用
const API_BASE: &str = "https://yun.123pan.cn";
#[allow(dead_code)] // 对齐 Kotlin 常量表保留，供协议演进复用
const DOWNLOAD_BASE: &str = "https://www.123865.com";

const LOGIN_URL: &str = "https://user.123pan.cn/api/user/sign_in";
const SHARE_GET_URL: &str = "https://yun.123pan.cn/b/api/share/get";
const SHARE_DOWNLOAD_INFO_URL: &str = "https://www.123865.com/b/api/share/download/info";
const FILE_LIST_URL: &str = "https://yun.123pan.cn/b/api/file/list/new";
const FILE_DOWNLOAD_INFO_URL: &str = "https://yun.123pan.cn/api/file/download_info";
const FILE_TRASH_URL: &str = "https://yun.123pan.cn/b/api/file/trash";
const FILE_RENAME_URL: &str = "https://yun.123pan.cn/b/api/file/rename";
const FILE_MOD_PID_URL: &str = "https://yun.123pan.cn/b/api/file/mod_pid";
const FILE_UPLOAD_REQUEST_URL: &str = "https://yun.123pan.cn/b/api/file/upload_request";
const SHARE_CREATE_URL: &str = "https://yun.123pan.cn/b/api/share/create";
const USER_INFO_URL: &str = "https://yun.123pan.cn/b/api/user/info";

const SIGN_IN_ORIGIN: &str = LOGIN_BASE;
const SIGN_IN_REFERER: &str = "https://user.123pan.cn/";
/// 账号密码登录专用 app-version（网页端是 3，登录接口要 132，两者不能混用）。
const APP_VERSION_SIGN_IN: &str = "132";

/// Dart UA（分享列表匿名请求）。
const DART_UA: &str = "Dart/3.12 (dart:io)";
const PLATFORM_WEB: &str = "web";
const PLATFORM_ANDROID: &str = "android";
const APP_VERSION_WEB: &str = "3";
const APP_VERSION_ANDROID: &str = "39";
const DOWNLOAD_REFERER: &str = "https://yun.123pan.cn/";

/// 数字 0-9 的替换表（签名用，索引 = 数字值）。
const SIGN_TABLE: &[u8] = b"adefghlmyijnopkqrstubcvwsz";
/// timeSign 时间基准偏移：ts + 57600 秒（+16h，UTC 格式化）。
const SIGN_OFFSET_SECONDS: i64 = 57_600;

// ---------------------------------------------------------------------------
// 内部小工具
// ---------------------------------------------------------------------------

/// Kotlin `URLEncoder.encode(v, "UTF-8")` 等价（空格 → '+'，字母数字与 `*-._` 之外全部 %XX）。
fn urlencode(v: &str) -> String {
    url::form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>()
}

/// JSON 字符串字段（缺失 / null → 空串；数字按字符串读，对齐 optString）。
fn jstr(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn jopt_str(v: &Value, key: &str) -> Option<String> {
    let s = jstr(v, key).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// 标准 CRC-32（IEEE 802.3）→ 小写十六进制、不补零（与 `Long.toHexString(crc and 0xFFFFFFFF)` 一致）。
fn crc32_hex(data: &[u8]) -> String {
    let mut h = crc32fast::Hasher::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

/// 生成 123 签名头（文档 §6.2）：
/// - auth-key (timeSign) = crc32_hex(替换表映射后的 UTC "YYYYMMDDHHmm"，基准 ts + 57600s)；
/// - auth-value = `<ts>-<random>-<crc32_hex(ts|random|path|web|3|auth_key)>`；
/// 签名内部固定 OS=web / VER=3（与请求头 platform/app-version 无关）。
fn make_sign_with(path: &str, ts: i64, random: u32) -> (String, String) {
    use chrono::TimeZone;
    let target = chrono::Utc
        .timestamp_opt(ts + SIGN_OFFSET_SECONDS, 0)
        .single()
        .unwrap_or_default();
    let minute = format!(
        "{:04}{:02}{:02}{:02}{:02}",
        chrono::Datelike::year(&target) as i64,
        chrono::Datelike::month(&target),
        chrono::Datelike::day(&target),
        chrono::Timelike::hour(&target),
        chrono::Timelike::minute(&target),
    );
    let substituted: String = minute
        .bytes()
        .map(|b| SIGN_TABLE[(b - b'0') as usize] as char)
        .collect();
    let auth_key = crc32_hex(substituted.as_bytes());

    let data = format!("{ts}|{random}|{path}|web|3|{auth_key}");
    let auth_value = format!("{ts}-{random}-{}", crc32_hex(data.as_bytes()));
    (auth_key, auth_value)
}

fn make_sign(path: &str) -> (String, String) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let random = rand::random::<u32>() % 10_000_000;
    make_sign_with(path, ts, random)
}

/// 设备标识（`loginuuid` 请求头，32 位十六进制；Pan123DeviceId 的跨启动持久化语义）。
fn loginuuid() -> String {
    let store = crate::kv::named("misc");
    if let Some(saved) = store.get("pan123_loginuuid")
        && saved.len() == 32
        && saved.chars().all(|c| c.is_ascii_hexdigit())
    {
        return saved;
    }
    let value = hex::encode(crate::security::random_bytes(16));
    store.put("pan123_loginuuid", &value);
    value
}

/// 登录返回的令牌是否可用：非空、长度合理、不含控制字符。
fn is_valid_token(value: &str) -> bool {
    !value.is_empty() && value.len() <= 16384 && !value.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f)
}

/// 把登录失败的响应翻译成一句能给用户看的中文（Pan123LoginSupport.describeFailure；
/// 绝不透传服务端原文——它可能把账号甚至密码回显出来）。
fn describe_failure(http_status: u16, code: i64, server_message: &str) -> String {
    const MESSAGE_TOO_FREQUENT: &str = "123 登录请求过于频繁，请稍后重试";
    const MESSAGE_FALLBACK: &str = "123 登录失败，请检查账号和密码后重试";
    const MESSAGE_VERIFY_REQUIRED: &str = "123 要求额外安全验证，请改用网页登录完成验证";
    const FREQUENT_KEYWORDS: [&str; 4] = ["频繁", "频率", "次数", "稍后"];
    const VERIFY_KEYWORDS: [&str; 6] = ["验证码", "滑块", "安全验证", "验证失败", "captcha", "verify"];
    const FROZEN_KEYWORDS: [&str; 5] = ["冻结", "封禁", "封停", "注销", "禁用"];

    let message = server_message.to_lowercase();
    if (300..400).contains(&http_status) {
        return "123 登录接口发生变化，请稍后重试".into();
    }
    if http_status == 429 {
        return MESSAGE_TOO_FREQUENT.into();
    }
    if http_status >= 500 {
        return "123 登录服务暂时不可用，请稍后重试".into();
    }
    if code == 429 || FREQUENT_KEYWORDS.iter().any(|k| message.contains(k)) {
        return MESSAGE_TOO_FREQUENT.into();
    }
    if VERIFY_KEYWORDS.iter().any(|k| message.contains(k)) {
        return MESSAGE_VERIFY_REQUIRED.into();
    }
    if FROZEN_KEYWORDS.iter().any(|k| message.contains(k)) {
        return "123 账号暂时不可登录，请先在官方客户端检查账号状态".into();
    }
    MESSAGE_FALLBACK.into()
}

/// 成功判定：code == 0（登录接口除外，为 200）。
fn check_ok(json: &Value, fallback: &str) -> crate::ApiResult<()> {
    let code = json.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code == 0 {
        return Ok(());
    }
    let msg = jstr(json, "message");
    let msg = if msg.is_empty() { fallback.to_string() } else { msg };
    Err(format!("{msg}（code={code}）"))
}

/// 执行请求并解析 JSON（对齐 executeJson：空响应 / 非 2xx 空体 / 非法 JSON 都转中文错误）。
async fn execute_json(builder: reqwest::RequestBuilder) -> crate::ApiResult<Value> {
    let resp = builder.send().await.map_err(|e| format!("网络请求失败：{e}"))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if text.is_empty() {
        return Err(format!("请求失败：响应为空（HTTP {status}）"));
    }
    if !(200..300).contains(&status) && text.trim().is_empty() {
        return Err(format!("请求失败（HTTP {status}）"));
    }
    serde_json::from_str(&text).map_err(|e| format!("请求失败（HTTP {status}）：{e}"))
}

/// 鉴权 GET（带 auth-key/auth-value 签名头）。
async fn get_auth(url: &str, path: &str, token: &str) -> crate::ApiResult<Value> {
    let (ak, av) = make_sign(path);
    let client = crate::http::api_client().await;
    execute_json(
        client
            .get(url)
            .header("platform", PLATFORM_WEB)
            .header("app-version", APP_VERSION_WEB)
            .header("authorization", format!("Bearer {token}"))
            .header("loginuuid", loginuuid())
            .header("auth-key", ak)
            .header("auth-value", av)
            .header("User-Agent", WEB_UA)
            .header("Accept", "application/json, text/plain, */*"),
    )
    .await
}

/// 鉴权 POST（带 auth-key/auth-value 签名头；签名内部固定 web/3）。
async fn post_auth(
    url: &str,
    path: &str,
    body: &str,
    token: &str,
    platform: &str,
    app_version: &str,
) -> crate::ApiResult<Value> {
    let (ak, av) = make_sign(path);
    let client = crate::http::api_client().await;
    execute_json(
        client
            .post(url)
            .header("platform", platform)
            .header("app-version", app_version)
            .header("authorization", format!("Bearer {token}"))
            .header("loginuuid", loginuuid())
            .header("auth-key", ak)
            .header("auth-value", av)
            .header("Content-Type", "application/json;charset=UTF-8")
            .header("User-Agent", WEB_UA)
            .body(body.to_string()),
    )
    .await
}

/// 解析响应 InfoList（分享与个人盘结构一致，文档 §5.2/§5.4）。
fn parse_info_list(data: &Value) -> Vec<CloudFile> {
    let Some(arr) = data.get("InfoList").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .map(|item| {
            let ftype = item.get("Type").and_then(Value::as_i64).unwrap_or(0);
            // 123 下载/转存需要 S3KeyFlag + Etag + StorageNode，编码进 fidToken："S3KeyFlag|Etag|StorageNode"
            CloudFile {
                fid: jstr(item, "FileId"),
                fname: jstr(item, "FileName"),
                fsize: item.get("Size").and_then(Value::as_i64).unwrap_or(0),
                isdir: ftype == 1,
                pdir_fid: jstr(item, "ParentFileId"),
                fid_token: format!(
                    "{}|{}|{}",
                    jstr(item, "S3KeyFlag"),
                    jstr(item, "Etag"),
                    jstr(item, "StorageNode")
                ),
                modify_time: jstr(item, "UpdateAt"),
                source_fid: String::new(),
            }
        })
        .collect()
}

/// 解码 fidToken（"S3KeyFlag|Etag|StorageNode"；旧格式两段时 StorageNode 为空）。
fn decode_token(fid_token: &str) -> (String, String, String) {
    let mut parts = fid_token.splitn(3, '|');
    (
        parts.next().unwrap_or("").to_string(),
        parts.next().unwrap_or("").to_string(),
        parts.next().unwrap_or("").to_string(),
    )
}

/// 解码 123 下载 URL（两种形态，文档 §5.3.1）：
/// - 整段 base64（alist 风格）→ 直接解码（须以 http 开头）；
/// - `download-v2?params=<base64 URL-safe>` → 解码 params。
fn decode_download_url(download_url: &str) -> Option<String> {
    let trimmed = download_url.trim();
    if !trimmed.contains("://") {
        let bytes = crate::security::b64_decode(trimmed).ok()?;
        let s = String::from_utf8(bytes).ok()?;
        return s.to_lowercase().starts_with("http").then_some(s);
    }
    let idx = trimmed.find("params=")?;
    let params = trimmed[idx + "params=".len()..].split('&').next().unwrap_or("");
    // URL-safe base64 → 标准；缺 padding 时补齐
    let mut normalized = params.replace('-', "+").replace('_', "/");
    while normalized.len() % 4 != 0 {
        normalized.push('=');
    }
    let bytes = crate::security::b64_decode(&normalized).ok()?;
    String::from_utf8(bytes).ok()
}

/// 探测单跳：响应为小 JSON（Content-Length ≤ 8KB）且含 data.redirect_url 时返回新地址。
async fn probe_json_redirect(url: &str) -> Option<String> {
    let client = crate::http::api_client().await;
    let resp = client
        .get(url)
        .header("Referer", DOWNLOAD_REFERER)
        .header("User-Agent", DART_UA)
        .send()
        .await
        .ok()?;
    let len: i64 = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()?;
    if !(0..=8192).contains(&len) {
        return None;
    }
    let body = resp.text().await.ok()?;
    if !body.trim_start().starts_with('{') {
        return None;
    }
    let json: Value = serde_json::from_str(&body).ok()?;
    jopt_str(json.get("data")?, "redirect_url")
}

/// 跟随 123 CDN 的 redirect_url（auto_redirect=0 时返回 JSON 跳转页，可能多跳，最多 5 跳）。
async fn follow_redirect_url(initial_url: &str) -> String {
    let mut url = initial_url.to_string();
    for _ in 0..5 {
        match probe_json_redirect(&url).await {
            Some(next) => url = next,
            None => return url,
        }
    }
    url
}

// ---------------------------------------------------------------------------
// API 层（Pan123Api.kt）
// ---------------------------------------------------------------------------

/// 校验登录态 + 取昵称：GET /b/api/user/info → data.Nickname；失败返回 None。
async fn fetch_nickname(token: &str) -> Option<String> {
    let json = get_auth(USER_INFO_URL, "/b/api/user/info", token).await.ok()?;
    check_ok(&json, "获取用户信息失败").ok()?;
    jopt_str(json.get("data")?, "Nickname")
}

/// 网盘空间详情：GET /b/api/user/info → SpaceUsed / SpacePermanent / SpaceTemp。
async fn fetch_quota(token: &str) -> Option<QuotaInfo> {
    let json = get_auth(USER_INFO_URL, "/b/api/user/info", token).await.ok()?;
    check_ok(&json, "获取空间详情失败").ok()?;
    let data = json.get("data")?;
    Some(QuotaInfo {
        used: data.get("SpaceUsed").and_then(Value::as_i64).unwrap_or(0),
        total: data.get("SpacePermanent").and_then(Value::as_i64).unwrap_or(0)
            + data.get("SpaceTemp").and_then(Value::as_i64).unwrap_or(0),
        used_in_trash: 0,
    })
}

/// 读取分享文件/目录列表（匿名，支持提取码 / 翻页 / 进入子目录）。
/// 返回 (文件列表, 下一页游标)；`Next=="-1"` 无下一页，空串表示还有下一页。
async fn get_share_files(
    share_key: &str,
    share_pwd: &str,
    parent_file_id: &str,
    next: &str,
    page: i32,
) -> crate::ApiResult<(Vec<CloudFile>, Option<String>)> {
    // ⚠️ 无提取码时不传 SharePwd（传空值会 400 "请输入Next"）
    let mut url = format!(
        "{SHARE_GET_URL}?limit=100&next={}&orderBy=file_name&orderDirection=asc&shareKey={}&ParentFileId={}&Page={page}",
        urlencode(next),
        urlencode(share_key),
        urlencode(parent_file_id),
    );
    if !share_pwd.trim().is_empty() {
        url.push_str(&format!("&SharePwd={}", urlencode(share_pwd)));
    }
    let client = crate::http::api_client().await;
    let json = execute_json(client.get(&url).header("User-Agent", DART_UA)).await?;
    check_ok(&json, "获取文件列表失败")?;
    let Some(data) = json.get("data") else {
        return Ok((Vec::new(), None));
    };
    if data.get("Expired").and_then(Value::as_bool).unwrap_or(false) {
        return Err("分享已失效".into());
    }
    let files = parse_info_list(data);
    let next_cursor = jopt_str(data, "Next").filter(|n| n != "-1");
    Ok((files, next_cursor))
}

/// 分享文件取下载直链（POST /b/api/share/download/info，需登录 + 签名）。
async fn share_download_info(session: &ShareSession, file: &CloudFile, token: &str) -> crate::ApiResult<DownloadLink> {
    let (s3_key_flag, etag, _) = decode_token(&file.fid_token);
    let body = json!({
        "ShareKey": session.share_id,
        "FileID": file.fid,
        "S3KeyFlag": s3_key_flag,
        "Size": file.fsize,
        "Etag": etag,
    });
    // 分享下载信息走 android 平台头，签名内部仍固定 web/3
    let json = post_auth(
        SHARE_DOWNLOAD_INFO_URL,
        "/b/api/share/download/info",
        &body.to_string(),
        token,
        PLATFORM_ANDROID,
        APP_VERSION_ANDROID,
    )
    .await?;
    check_ok(&json, "获取下载链接失败")?;
    let data = json.get("data").ok_or("获取下载链接失败")?;
    let download_url = jstr(data, "DownloadURL");
    if download_url.trim().is_empty() {
        return Err("获取下载链接失败".into());
    }
    // download-v2 包装 URL → Base64 解码 params 得真实 CDN 文件 URL；再跟随可能的 redirect_url
    let decoded = decode_download_url(&download_url).unwrap_or(download_url);
    let real_url = follow_redirect_url(&decoded).await;
    Ok(DownloadLink {
        fid: file.fid.clone(),
        filename: file.fname.clone(),
        download_url: real_url,
        size: file.fsize,
        ..Default::default()
    })
}

/// 个人盘文件列表单页：GET /b/api/file/list/new。返回 (文件列表, 下一页游标 or null)。
async fn list_cloud_files_page(parent_file_id: &str, token: &str, page: i32) -> crate::ApiResult<(Vec<CloudFile>, Option<String>)> {
    let url = format!(
        "{FILE_LIST_URL}?driveId=0&limit=100&next=0&orderBy=update_time&orderDirection=desc&parentFileId={parent_file_id}&trashed=false&SearchData=&Page={page}&OnlyLookAbnormalFile=0&event=homeListFile&operateType=1&inDirectSpace=false"
    );
    let json = get_auth(&url, "/b/api/file/list/new", token).await?;
    check_ok(&json, "获取文件列表失败")?;
    let Some(data) = json.get("data") else {
        return Ok((Vec::new(), None));
    };
    let files = parse_info_list(data);
    let next = jopt_str(data, "Next").filter(|n| n != "-1");
    Ok((files, next))
}

/// 个人盘下载信息：POST /api/file/download_info（注意无 /b/）。
async fn personal_download_info(file: &CloudFile, token: &str) -> crate::ApiResult<DownloadLink> {
    let (s3key_flag, etag, _) = decode_token(&file.fid_token);
    let body = json!({
        "driveId": 0,
        "etag": etag,
        "fileId": file.fid.parse::<i64>().unwrap_or(0),
        "s3keyFlag": s3key_flag,
        "type": 0,
        "fileName": file.fname,
        "size": file.fsize,
    });
    let json = post_auth(FILE_DOWNLOAD_INFO_URL, "/api/file/download_info", &body.to_string(), token, PLATFORM_WEB, APP_VERSION_WEB).await?;
    check_ok(&json, "获取下载链接失败")?;
    let data = json.get("data").ok_or("获取下载链接失败")?;
    let raw = jstr(data, "DownloadUrl");
    if raw.trim().is_empty() {
        return Err("获取下载链接失败".into());
    }
    // 统一过 decode_download_url（Web 平台头会触发 download-v2 中转页包装）；再跟随 redirect_url
    let decoded = decode_download_url(&raw).unwrap_or(raw);
    let url = follow_redirect_url(&decoded).await;
    Ok(DownloadLink {
        fid: file.fid.clone(),
        filename: file.fname.clone(),
        download_url: url,
        size: file.fsize,
        ..Default::default()
    })
}

/// 从分享列表项提取数值 ShareId（S3KeyFlag 形如 "1816216065-0"，前缀即 mshare 子域数字）。
fn share_id_of(file: &CloudFile) -> String {
    file.fid_token.split('|').next().unwrap_or("").split('-').next().unwrap_or("").to_string()
}

/// 保存他人分享到个人网盘（copy/save）：mshare 子域无需签名，仅 Bearer + LoginUuid；
/// 转存是异步任务：返回 (taskID, ShareId) 用于轮询。
async fn copy_save(session: &ShareSession, file: &CloudFile, to_dir_fid: &str, token: &str) -> crate::ApiResult<(i64, String)> {
    let share_id = share_id_of(file);
    if share_id.is_empty() {
        return Err("无法识别分享 ID（缺少 S3KeyFlag）".into());
    }
    let (s3_key_flag, etag, storage_node) = decode_token(&file.fid_token);
    let file_id = file.fid.parse::<i64>().unwrap_or(0);
    let parent_id = to_dir_fid.parse::<i64>().unwrap_or(0);
    let body = json!({
        "fileList": [ {
            "fileID": file_id,
            "fileId": file_id,
            "size": file.fsize,
            "etag": etag,
            "type": if file.isdir { 1 } else { 0 },
            "parentFileID": parent_id,
            "parentFileId": parent_id,
            "fileName": file.fname,
            "driveID": 0,
            "driveId": 0,
            "s3keyFlag": s3_key_flag,
            "S3KeyFlag": s3_key_flag,
            "StorageNode": storage_node,
        } ],
        "shareKey": session.share_id,
        // 无提取码发空串 ""，不要发 null（文档 §4.3）
        "sharePwd": if session.stoken.trim().is_empty() { "".to_string() } else { session.stoken.clone() },
        "currentLevel": 1,
        "superAdmin": Value::Null,
    });
    let url = format!("https://{share_id}.mshare.123pan.cn/b/api/restful/goapi/v1/file/copy/save");
    let client = crate::http::api_client().await;
    let json = execute_json(
        client
            .post(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("LoginUuid", loginuuid())
            .header("platform", PLATFORM_WEB)
            .header("Content-Type", "application/json;charset=UTF-8")
            .header("User-Agent", DART_UA)
            .body(body.to_string()),
    )
    .await?;
    check_ok(&json, "转存失败")?;
    let task_id = json
        .get("data")
        .map(|d| d.get("taskID").and_then(Value::as_i64).unwrap_or(0))
        .ok_or("创建转存任务失败")?;
    Ok((task_id, share_id))
}

/// 轮询转存任务结果（GET copy/save/get?taskID=）；返回转存成功后的新 fileId。
async fn poll_copy_save(task_id: i64, share_id: &str, token: &str) -> Option<String> {
    for _ in 0..15 {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let url = format!("https://{share_id}.mshare.123pan.cn/b/api/restful/goapi/v1/file/copy/save/get?taskID={task_id}");
        let client = crate::http::api_client().await;
        let json = match execute_json(
            client
                .get(&url)
                .header("Authorization", format!("Bearer {token}"))
                .header("LoginUuid", loginuuid())
                .header("platform", PLATFORM_WEB)
                .header("User-Agent", DART_UA),
        )
        .await
        {
            Ok(v) => v,
            // 网络抖动：当本轮没发生，继续轮询
            Err(_) => continue,
        };
        if json.get("code").and_then(Value::as_i64).unwrap_or(-1) != 0 {
            // 任务失败/异常：有 message 则终止（上层抛错）；只是进行中则继续轮询
            let msg = jstr(&json, "message");
            if !msg.trim().is_empty() {
                return Some(format!("\u{1}转存失败：{msg}"));
            }
            continue;
        }
        let Some(data) = json.get("data") else { continue };
        // 完成标志（响应格式未在抓包完整呈现，容错多种形态）
        let status = data.get("status").and_then(Value::as_i64).unwrap_or(-1);
        let state = jstr(data, "state").to_lowercase();
        let done = data.get("finished").and_then(Value::as_bool).unwrap_or(false)
            || status == 2
            || status == 3
            || state == "success"
            || state == "done"
            || state == "2"
            || data.get("fileId").is_some()
            || data.get("FileId").is_some()
            || data.get("newFileId").is_some();
        if done {
            let id = jopt_str(data, "newFileId")
                .or_else(|| jopt_str(data, "FileId"))
                .or_else(|| jopt_str(data, "fileId"))
                .unwrap_or_else(|| task_id.to_string());
            return Some(id);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// 分享解析（Pan123ResolveRepository.kt）
// ---------------------------------------------------------------------------

pub async fn create_session(url: &str, pwd: Option<&str>, cred: &str) -> crate::ApiResult<ShareSession> {
    let _ = cred;
    let parsed = crate::share_link::parse_share(url).ok_or("无法识别分享链接")?;
    // 提取码优先级：用户手输 > 链接/文案自带
    let share_pwd = pwd
        .filter(|p| !p.trim().is_empty())
        .or(parsed.pwd.as_deref())
        .unwrap_or("")
        .to_string();
    // 用分享根目录列表校验提取码 + 取标题（标题用首个目录名/ShareKey 占位）
    let (files, _) = get_share_files(&parsed.share_id, &share_pwd, "0", "0", 1).await?;
    let title = files
        .first()
        .map(|f| f.fname.clone())
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| parsed.share_id.clone());
    Ok(ShareSession {
        share_id: parsed.share_id,
        stoken: share_pwd,
        title,
    })
}

/// 过滤自引用目录项，防止 123 整目录分享进入无限循环（#115）。
fn drop_self_referencing_dirs(files: &mut Vec<CloudFile>, dir_fid: &str) {
    files.retain(|f| !(f.isdir && f.fid == dir_fid));
}

pub async fn list_files(session: &ShareSession, dir_fid: &str, cred: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let _ = cred;
    // alist 实证：next 参数始终固定 "0"，翻页靠 Page 递增；
    // 结束条件：Next=="-1" 或列表为空（Next=="" 表示还有，继续翻页）
    let mut all = Vec::new();
    let mut page = 1;
    loop {
        let (files, next_cursor) = get_share_files(&session.share_id, &session.stoken, dir_fid, "0", page).await?;
        let has_more = !files.is_empty() && next_cursor.is_some();
        all.extend(files);
        page += 1;
        if !has_more || page >= 50 {
            break;
        }
    }
    drop_self_referencing_dirs(&mut all, dir_fid);
    Ok(all)
}

pub async fn get_share_download_link(session: &ShareSession, file: &CloudFile, cred: &str) -> crate::ApiResult<DownloadLink> {
    let token = effective_token(cred).await?;
    let link = share_download_info(session, file, &token).await?;
    Ok(fill_filename(link, file))
}

pub async fn get_share_download_link_without_save(session: &ShareSession, file: &CloudFile, cred: &str) -> crate::ApiResult<DownloadLink> {
    // 123 分享下载无需转存（文档 §4.2）：免转存即全量逻辑
    get_share_download_link(session, file, cred).await
}

pub async fn get_guest_share_download_link(_session: &ShareSession, _file: &CloudFile) -> crate::ApiResult<DownloadLink> {
    // 123 分享取链接口要求登录 + 签名（supports_guest_download 不含 123）
    Err("123 云盘分享下载需要登录，请先在网盘页登录".into())
}

pub async fn transfer_file(
    session: &ShareSession,
    file: &CloudFile,
    to_dir_fid: &str,
    cred: &str,
    skip_space_check: bool,
) -> crate::ApiResult<Option<String>> {
    let token = effective_token(cred).await?;
    // 转存前置空间校验：空间不足直接抛出（批量入口已做过整批预算校验时跳过）
    if !skip_space_check {
        let quota = fetch_quota(&token).await;
        crate::share_link::ensure_enough_space(
            if file.fsize > 0 { Some(file.fsize) } else { None },
            "123",
            quota,
        )?;
    }
    let (task_id, share_id) = copy_save(session, file, if to_dir_fid.is_empty() { "0" } else { to_dir_fid }, &token).await?;
    match poll_copy_save(task_id, &share_id, &token).await {
        // poll 内部用 \u{1} 前缀把「任务失败」与「新 fileId」区分开
        Some(id) if id.starts_with('\u{1}') => Err(id.trim_start_matches('\u{1}').to_string()),
        Some(id) => Ok(Some(id)),
        None => Err("转存超时或失败".into()),
    }
}

pub async fn cleanup_temp_dir(dir_fid: &str, cred: &str) -> crate::ApiResult<()> {
    // 123 分享下载不转存，无临时目录可清理
    let _ = (dir_fid, cred);
    Ok(())
}

pub async fn ensure_batch_space(sizes: &[i64], cred: &str) -> crate::ApiResult<()> {
    let token = if cred.trim().is_empty() { credential().await } else { cred.to_string() };
    let quota = fetch_quota(&token).await;
    crate::share_link::ensure_enough_space_for_batch(sizes, "123", quota)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 云盘文件操作（CloudGateway 的 123 分支）
// ---------------------------------------------------------------------------

/// 未登录抛错取 token（对齐 CloudGateway.requirePan123Token）。
fn require_token() -> crate::ApiResult<String> {
    crate::db::global()
        .pan123_primary()
        .map(|a| a.access_token)
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| "未登录 123 云盘".to_string())
}

/// 转存 / 取链共用：cookie 参数为空时回退主账号 token。
async fn effective_token(cred: &str) -> crate::ApiResult<String> {
    if !cred.trim().is_empty() {
        return Ok(cred.to_string());
    }
    let fallback = credential().await;
    if fallback.is_empty() {
        Err("请先登录123云盘".into())
    } else {
        Ok(fallback)
    }
}

pub async fn cloud_list(dir_fid: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let token = require_token()?;
    let mut out = Vec::new();
    let mut page = 1;
    loop {
        let (files, next) = list_cloud_files_page(dir_fid, &token, page).await?;
        let empty = files.is_empty();
        out.extend(files);
        // 翻页保护：Next 为空/-1、空页、或 50 页上限（50×100 = 5000 项）即止，
        // 防止服务端游标异常时无限重拉第 1 页
        if empty || next.is_none() || page >= 50 {
            break;
        }
        page += 1;
    }
    Ok(out)
}

pub async fn cloud_mkdir(dir_fid: &str, name: &str) -> crate::ApiResult<()> {
    let token = require_token()?;
    // 复用上传预创建接口（type=1），123 没有独立的建目录端点
    let body = json!({
        "driveId": 0,
        "parentFileId": dir_fid.parse::<i64>().unwrap_or(0),
        "fileName": name,
        "size": 0,
        "type": 1,
        "etag": "",
        "duplicate": 1,
        "NotReuse": true,
        "RequestSource": Value::Null,
    });
    let json = post_auth(
        FILE_UPLOAD_REQUEST_URL,
        "/b/api/file/upload_request",
        &body.to_string(),
        &token,
        PLATFORM_WEB,
        APP_VERSION_WEB,
    )
    .await?;
    check_ok(&json, "新建文件夹失败")?;
    let data = json.get("data").ok_or("123 未返回文件夹编号")?;
    // 取法：data.Info.FileId → data.FileId → data.fileId（大小写三种都出现过）
    let id = jopt_str(data.get("Info").unwrap_or(&Value::Null), "FileId")
        .or_else(|| jopt_str(data, "FileId"))
        .or_else(|| jopt_str(data, "fileId"))
        .filter(|id| !id.is_empty() && id != "0")
        .ok_or("123 未返回文件夹编号")?;
    let _ = id;
    Ok(())
}

pub async fn cloud_rename(file: &CloudFile, new_name: &str) -> crate::ApiResult<()> {
    let token = require_token()?;
    let body = json!({
        "driveId": 0,
        "fileId": file.fid.parse::<i64>().unwrap_or(0),
        "fileName": new_name,
        "duplicate": 1,
        "event": "fileRename",
        "operatePlace": "right",
        "RequestSource": Value::Null,
    });
    let json = post_auth(FILE_RENAME_URL, "/b/api/file/rename", &body.to_string(), &token, PLATFORM_WEB, APP_VERSION_WEB).await?;
    check_ok(&json, "重命名失败")?;
    Ok(())
}

pub async fn cloud_move(files: &[CloudFile], target_fid: &str, target_path: Option<&str>) -> crate::ApiResult<()> {
    let _ = target_path;
    let token = require_token()?;
    let list: Vec<Value> = files
        .iter()
        .map(|f| json!({ "FileId": f.fid.parse::<i64>().unwrap_or(0) }))
        .collect();
    let body = json!({
        "fileIdList": list,
        "parentFileId": target_fid.parse::<i64>().unwrap_or(0),
        "event": "fileMove",
        "operatePlace": 1,
        "RequestSource": Value::Null,
    });
    let json = post_auth(FILE_MOD_PID_URL, "/b/api/file/mod_pid", &body.to_string(), &token, PLATFORM_WEB, APP_VERSION_WEB).await?;
    check_ok(&json, "移动失败")?;
    Ok(())
}

pub async fn cloud_delete(files: &[CloudFile]) -> crate::ApiResult<()> {
    let token = require_token()?;
    let list: Vec<Value> = files
        .iter()
        .map(|f| {
            let (s3, etag, _) = decode_token(&f.fid_token);
            json!({
                "FileId": f.fid.parse::<i64>().unwrap_or(0),
                "FileName": f.fname,
                "Type": if f.isdir { 1 } else { 0 },
                "Size": f.fsize,
                "S3KeyFlag": s3,
                "Etag": etag,
            })
        })
        .collect();
    let body = json!({
        "driveId": 0,
        "fileTrashInfoList": list,
        "operation": true,
        "event": "intoRecycle",
        "operatePlace": 1,
        "safeBox": false,
    });
    let json = post_auth(FILE_TRASH_URL, "/b/api/file/trash", &body.to_string(), &token, PLATFORM_WEB, APP_VERSION_WEB).await?;
    check_ok(&json, "删除失败")?;
    Ok(())
}

pub async fn cloud_quota() -> crate::ApiResult<Option<QuotaInfo>> {
    let token = require_token()?;
    Ok(fetch_quota(&token).await)
}

pub async fn cloud_download_link(file: &CloudFile) -> crate::ApiResult<DownloadLink> {
    let token = require_token()?;
    let link = personal_download_info(file, &token).await?;
    Ok(fill_filename(link, file))
}

pub async fn cloud_create_share(fids: &[String], title: &str, passcode: &str, expired_type: i32) -> crate::ApiResult<String> {
    let token = require_token()?;
    // UI 中性码 → 天数（永久 = None → 2099 哨兵），禁止把中性码直传
    let days = crate::share_link::share_expire::days_or_null(expired_type)?;
    let expiration = pan123_expiration(days);
    let share_name = if title.trim().is_empty() { "分享文件" } else { title };
    // 单文件 fileIdList 为标量 int，多文件用数组
    let file_id_list: Value = if fids.len() == 1 {
        json!(fids[0].parse::<i64>().unwrap_or(0))
    } else {
        json!(fids.iter().map(|f| f.parse::<i64>().unwrap_or(0)).collect::<Vec<_>>())
    };
    let mut body = json!({
        "driveId": 0,
        "expiration": expiration,
        "fileIdList": file_id_list,
        "shareName": share_name,
        "event": "shareCreate",
        "fileNum": fids.len(),
        "shareModality": 4,
        "trafficLimitSwitch": 1,
        "trafficLimit": 0,
        "trafficSwitch": 1,
        "fillPwdSwitch": 0,
    });
    if !passcode.trim().is_empty() {
        body["sharePwd"] = json!(passcode);
    }
    let json = post_auth(SHARE_CREATE_URL, "/b/api/share/create", &body.to_string(), &token, PLATFORM_WEB, APP_VERSION_WEB).await?;
    check_ok(&json, "创建分享失败")?;
    let data = json.get("data").ok_or("创建分享失败：未返回数据")?;
    let share_key = jstr(data, "ShareKey");
    if share_key.trim().is_empty() {
        return Err("创建分享失败：未返回 ShareKey".into());
    }
    let link_list = data.get("shareLinkList");
    let share_url = link_list
        .and_then(|l| l.get("list").and_then(Value::as_array))
        .and_then(|arr| arr.first())
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| jopt_str(link_list.unwrap_or(&Value::Null), "standBy"))
        .unwrap_or_else(|| format!("https://www.123pan.com/s/{share_key}"));
    Ok(share_url)
}

// ---------------------------------------------------------------------------
// 账号
// ---------------------------------------------------------------------------

/// 当前 access_token；空串 = 游客。
pub async fn credential() -> String {
    crate::db::global().pan123_primary().map(|a| a.access_token).unwrap_or_default()
}

/// 密码登录（返回 null = 成功的 Kotlin 语义映射为 Ok(())；失败带可展示原因）。
pub async fn login_password(account: &str, password: &str) -> crate::ApiResult<()> {
    // 密码按原值提交（不 trim——trim 会挡掉密码里有空格的用户），账号才 trim
    let passport = account.trim();
    if passport.is_empty() || password.is_empty() {
        return Err("请输入账号和密码".into());
    }
    if passport.chars().count() > 254 || password.chars().count() > 256 {
        return Err("账号或密码过长".into());
    }
    let body = json!({ "passport": passport, "password": password, "remember": false }).to_string();
    let client = crate::http::api_client().await;
    // 网络层失败：统一「网络异常」文案，不带底层原因
    let (status, json) = match client
        .post(LOGIN_URL)
        .header("platform", PLATFORM_WEB)
        .header("app-version", APP_VERSION_SIGN_IN)
        .header("loginuuid", loginuuid())
        .header("Origin", SIGN_IN_ORIGIN)
        .header("Referer", SIGN_IN_REFERER)
        .header("User-Agent", WEB_UA)
        .header("Content-Type", "application/json;charset=UTF-8")
        .body(body)
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            (status, serde_json::from_str::<Value>(&text).unwrap_or(Value::Null))
        }
        Err(_) => return Err("网络异常，无法连接 123 登录服务，请稍后重试".into()),
    };
    let code = json.get("code").and_then(Value::as_i64).unwrap_or(-1);
    let token = json
        .get("data")
        .and_then(|d| d.get("token"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if (200..300).contains(&status) && code == 200 && is_valid_token(token) {
        // sign_in 只回 token，昵称要另取一次；取不到不算登录失败，昵称退化成账号名
        let nickname = fetch_nickname(token).await.filter(|n| !n.trim().is_empty());
        let existing = crate::db::global().pan123_primary();
        // resolveAccountSlot：无账号 → 平台常量主键 + 主账号；重登 → 覆盖主账号行并继承标记/备注
        let (slot_id, is_primary, remark) = match &existing {
            None => ("pan123".to_string(), true, String::new()),
            Some(a) => (a.id.clone(), a.is_primary, a.remark.clone()),
        };
        let account_row = crate::db::Pan123Account {
            id: slot_id,
            access_token: token.to_string(),
            account: passport.to_string(),
            nickname: nickname.unwrap_or_else(|| passport.to_string()),
            updated_at: crate::db::now_millis(),
            is_primary,
            remark,
        };
        crate::db::global()
            .pan123_upsert(&account_row)
            .map_err(|e| format!("登录态保存失败：{e}"))?;
        return Ok(());
    }
    // 响应不是 JSON（比如被重定向到 HTML 页）时 message 为空，走兜底文案
    Err(describe_failure(status, code, &jstr(&json, "message")))
}

/// 取链响应的文件名兜底（downurl 的名称偶发为空时回落列表真实名）。
fn fill_filename(mut link: DownloadLink, file: &CloudFile) -> DownloadLink {
    if link.filename.trim().is_empty() {
        link.filename = file.fname.clone();
    }
    link
}

/// 分享 expiration 绝对时间串（永久用 2099 哨兵，其余 = now + 天数，含本地时区偏移）。
pub fn pan123_expiration(days: Option<i32>) -> String {
    match days {
        None => EXPIRATION_FOREVER.to_string(),
        Some(days) => {
            let now = chrono::Local::now();
            let target = now + chrono::Duration::days(days as i64);
            let offset = target.offset().local_minus_utc() / 60;
            let sign = if offset >= 0 { "+" } else { "-" };
            let abs = offset.abs();
            format!("{}{}{:02}:{:02}", target.format("%Y-%m-%dT%H:%M:%S"), sign, abs / 60, abs % 60)
        }
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_known_vector() {
        // CRC-32/ISO-HDLC 标准校验串："123456789" → 0xCBF43926
        assert_eq!(crc32_hex(b"123456789"), "cbf43926");
        // Kotlin Long.toHexString 不补前导零：小值时结果可以不足 8 位
        let small = crc32_hex(b"");
        assert!(small == "0" || small.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn make_sign_fixed_vector() {
        // 固定 ts/random 的确定性：auth_key = crc32(替换表映射后的 UTC YYYYMMDDHHmm)
        let ts: i64 = 1_729_500_000;
        let (key, value) = make_sign_with("/b/api/share/download/info", ts, 42);
        use chrono::TimeZone;
        let t = chrono::Utc.timestamp_opt(ts + SIGN_OFFSET_SECONDS, 0).single().unwrap();
        let minute = format!("{:04}{:02}{:02}{:02}{:02}", chrono::Datelike::year(&t), chrono::Datelike::month(&t), chrono::Datelike::day(&t), chrono::Timelike::hour(&t), chrono::Timelike::minute(&t));
        let substituted: String = minute.bytes().map(|b| SIGN_TABLE[(b - b'0') as usize] as char).collect();
        assert_eq!(key, crc32_hex(substituted.as_bytes()));
        // auth-value 形如 "<ts>-<random>-<crc32>"
        assert!(value.starts_with(&format!("{ts}-42-")), "auth_value={value}");
        let tail = &value[format!("{ts}-42-").len()..];
        assert!(tail.chars().all(|c| c.is_ascii_hexdigit()));
        // 两次计算结果一致（无隐藏随机量）
        let (key2, value2) = make_sign_with("/b/api/share/download/info", ts, 42);
        assert_eq!((key, value), (key2, value2));
    }

    #[test]
    fn sign_table_digits() {
        // 替换表索引 = 数字值（0→'a'、9→'z'）
        let substituted: String = "0123456789".bytes().map(|b| SIGN_TABLE[(b - b'0') as usize] as char).collect();
        assert_eq!(substituted, "adefghlmyi");
    }

    #[test]
    fn expiration_format() {
        assert_eq!(pan123_expiration(None), "2099-12-12T08:00:00+08:00");
        let s = pan123_expiration(Some(7));
        // 形如 2026-12-29T12:34:56+08:00（本地时区偏移手工拼接）
        assert!(regex::Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}[+-]\d{2}:\d{2}$")
            .unwrap()
            .is_match(&s), "expiration={s}");
        // ≈ now + 7 天
        let parsed = chrono::DateTime::parse_from_rfc3339(&s).unwrap();
        let diff = parsed.timestamp() - chrono::Local::now().timestamp();
        assert!((6 * 86400..=8 * 86400).contains(&diff), "diff={diff}");
    }

    #[test]
    fn decode_download_url_forms() {
        // 形态 2：download-v2?params=<base64 URL-safe>
        let real = "https://cjjd19.example.com/file.bin?sig=abc";
        let params = crate::security::b64_encode(real.as_bytes())
            .replace('+', "-")
            .replace('/', "_")
            .trim_end_matches('=')
            .to_string();
        let wrapped = format!("https://www.123pan.cn/b/download/download-v2?params={params}&x=1");
        assert_eq!(decode_download_url(&wrapped).as_deref(), Some(real));
        // 形态 1：整段 base64
        let whole = crate::security::b64_encode(real.as_bytes());
        assert_eq!(decode_download_url(&whole).as_deref(), Some(real));
        // 整段 base64 但解码后不是 http 开头 → None
        let not_url = crate::security::b64_encode(b"just text");
        assert_eq!(decode_download_url(&not_url), None);
        // 普通直链 → None（回退原串）
        assert_eq!(decode_download_url("https://cdn.example.com/a"), None);
    }

    #[test]
    fn login_support_failure_mapping() {
        // 429 / 频繁关键词
        assert_eq!(describe_failure(429, 0, ""), "123 登录请求过于频繁，请稍后重试");
        assert_eq!(describe_failure(200, 429, ""), "123 登录请求过于频繁，请稍后重试");
        assert_eq!(describe_failure(200, 0, "操作过于频繁"), "123 登录请求过于频繁，请稍后重试");
        // 风控验证
        assert_eq!(describe_failure(200, 0, "请完成滑块验证"), "123 要求额外安全验证，请改用网页登录完成验证");
        assert_eq!(describe_failure(200, 0, "captcha failed"), "123 要求额外安全验证，请改用网页登录完成验证");
        // 账号状态
        assert_eq!(describe_failure(200, 0, "账号已冻结"), "123 账号暂时不可登录，请先在官方客户端检查账号状态");
        // HTTP 层
        assert_eq!(describe_failure(302, 0, ""), "123 登录接口发生变化，请稍后重试");
        assert_eq!(describe_failure(502, 0, ""), "123 登录服务暂时不可用，请稍后重试");
        // 兜底（服务端原文绝不回显）
        assert_eq!(describe_failure(200, 500, "密码错误，账号 13800138000"), "123 登录失败，请检查账号和密码后重试");
        assert!(is_valid_token("eyJhbGciOi.abc"));
        assert!(!is_valid_token(""));
        assert!(!is_valid_token("bad\ntoken"));
    }

    #[test]
    fn self_referencing_dir_is_filtered() {
        let mut files = vec![
            CloudFile::new("100", "self", 0, true, ""),
            CloudFile::new("100", "same-id-file.txt", 12, false, ""),
            CloudFile::new("200", "child", 0, true, ""),
        ];
        drop_self_referencing_dirs(&mut files, "100");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].fname, "same-id-file.txt");
        assert_eq!(files[1].fid, "200");
    }
}
