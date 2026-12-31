//! UC 网盘（UCApi.kt + UCConstants.kt + UCAccountRepository.kt + UCResolveRepository.kt 的 Rust 移植）。
//!
//! ⚠️ 本文件签名已冻结（cloud/mod.rs 依赖）；内部实现可自由组织。
//!
//! 与夸克共用 API 结构，仅域名/UA/pr 参数不同。UC 官方下载流程无需转存：
//! 直接用分享 fid + fid_token + stoken + pwd_id 调 download 接口取直链。

use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};

use crate::db::QuarkAccount;
use crate::share_link::{CloudFile, DownloadLink, QuotaInfo, ShareSession};

/// UC 登录态 User-Agent（对齐 UCConstants.USER_AGENT）。
pub const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
/// UC 游客 User-Agent（uc-cloud-drive Electron 客户端；游客链路风控更严，取链与下字节都用它）。
pub const GUEST_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) uc-cloud-drive/2.5.20 Chrome/100.0.4896.160 Electron/18.3.5.4-b478491100 Safari/537.36 Channel/pckk_other_ch";
/// UC 游客 Sec-Ch-Ua（与 GUEST_UA 配套的客户端提示头）。
pub const GUEST_SEC_CH_UA: &str = "\"Not=A?Brand\";v=\"99\", \"Chromium\";v=\"100\", \"Google Chrome\";v=\"100\"";

/// UC 云盘客户端 UA（uc-cloud-drive Electron；云盘列表/配额/个人盘直链用）。
pub const CLOUD_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) uc-cloud-drive/1.6.1 Chrome/100.0.4896.160 Electron/18.3.5.16-b62cf9c50d Safari/537.36 Channel/ucpan_other_ch";

/// 官方 Web 客户端页面（Referer/Origin 基准域名；UC OSS 直链按 Referer 档位限速）。
pub const WEB_ORIGIN: &str = "https://drive.uc.cn";

/// 下载 OSS 直链必须携带的 Referer（缺它被 Callback 限速 ~100KB/s）。
pub const DOWNLOAD_REFERER: &str = "https://drive.uc.cn/";

/// 验证登录状态的接口。
pub const ACCOUNT_INFO_URL: &str = "https://drive.uc.cn/account/info";

/// 业务 API 基础域名。
pub const API_BASE: &str = "https://pc-api.uc.cn";

/// 获取分享 Token（与夸克路径相同，仅域名/pr 不同）。
pub const SHARE_TOKEN_URL: &str = "https://pc-api.uc.cn/1/clouddrive/share/sharepage/token?pr=UCBrowser&fr=pc";

/// 获取分享文件列表（UC 用 v2/detail）。
pub const SHARE_DETAIL_URL: &str = "https://pc-api.uc.cn/1/clouddrive/share/sharepage/v2/detail?pr=UCBrowser&fr=pc";

/// 转存分享详情（官方下载流程实际使用的文件列表接口，GET + query 带 stoken）。
/// 该接口返回的 share_fid_token 与 stoken 绑定，download 才能通过 token 校验。
pub const TRANSFER_SHARE_DETAIL_URL: &str =
    "https://pc-api.uc.cn/1/clouddrive/transfer_share/detail?entry=ft&fr=pc&pr=UCBrowser";

/// 获取下载直链（官方抓包：entry=ft）。
pub const DOWNLOAD_URL: &str = "https://pc-api.uc.cn/1/clouddrive/file/download?entry=ft&fr=pc&pr=UCBrowser";

/// 分享视频预览（GET，返回 data.play_info.url 原画 OSS 直链；绕过非会员视频被换成宣传片）。
pub const VIDEO_PREVIEW_URL: &str = "https://pc-api.uc.cn/1/clouddrive/share/sharepage/video_preview";

/// 根目录 fid。
pub const DEFAULT_PDIR_FID: &str = "0";

/// 个人网盘文件列表 / 创建目录。
pub const FILE_URL: &str = "https://pc-api.uc.cn/1/clouddrive/file?pr=UCBrowser&fr=pc";

/// 转存分享文件。
pub const SAVE_URL: &str = "https://pc-api.uc.cn/1/clouddrive/share/sharepage/save?pr=UCBrowser&fr=pc";

/// 异步任务查询。
pub const TASK_URL: &str = "https://pc-api.uc.cn/1/clouddrive/task?pr=UCBrowser&fr=pc";

/// 云盘文件列表（排序）。
pub const CLOUD_FILE_SORT_URL: &str = "https://pc-api.uc.cn/1/clouddrive/file/sort?pr=UCBrowser&fr=pc";

/// 重命名文件。
pub const RENAME_URL: &str = "https://pc-api.uc.cn/1/clouddrive/file/rename?pr=UCBrowser&fr=pc";

/// 移动文件。
pub const MOVE_URL: &str = "https://pc-api.uc.cn/1/clouddrive/file/move?pr=UCBrowser&fr=pc";

/// 创建分享。
pub const SHARE_CREATE_URL: &str = "https://pc-api.uc.cn/1/clouddrive/share?pr=UCBrowser&fr=pc";

/// 查询分享信息。
pub const SHARE_INFO_URL: &str = "https://pc-api.uc.cn/1/clouddrive/share/password?pr=UCBrowser&fr=pc";

/// 云盘下载直链（个人云盘文件用，非 entry=ft 分享通道）。
pub const CLOUD_DOWNLOAD_URL: &str = "https://pc-api.uc.cn/1/clouddrive/file/download";

/// 删除文件。
pub const DELETE_URL: &str = "https://pc-api.uc.cn/1/clouddrive/file/delete?pr=UCBrowser&fr=pc";

/// 临时转存目录名。
pub const TEMP_DIR_NAME: &str = "YunX临时转存";

/// 会话刷新探测接口（用于重新下发 __puus；UC/夸克通用）。
pub const CONFIG_URL: &str = "https://pc-api.uc.cn/1/clouddrive/config?pr=UCBrowser&fr=pc";

/// __puus 有效期约 3 小时，提前到 90 分钟刷新（对齐 AList 100±5 分钟）。
pub const PUUS_REFRESH_INTERVAL_MS: i64 = 90 * 60 * 1000;

/// 分享列表单页条数。
const PAGE_SIZE: usize = 50;

/// 翻页安全上限（50 × 200 = 1 万项）。
const MAX_PAGES: usize = 200;

// ---------------------------------------------------------------------------
// 状态
// ---------------------------------------------------------------------------

/// 游客态令牌 `__pugs`（未登录取链响应 Set-Cookie 下发，3 小时有效）。
/// UC 下载层只认这一个 cookie：缺它 OSS 直链直接 403（RequestDeniedByCallback）。
fn guest_pugs() -> &'static Mutex<String> {
    static PUGS: OnceLock<Mutex<String>> = OnceLock::new();
    PUGS.get_or_init(|| Mutex::new(String::new()))
}

/// 上次主动刷新 __puus 的时间戳（进程内）。
fn last_refresh_ts() -> &'static Mutex<i64> {
    static TS: OnceLock<Mutex<i64>> = OnceLock::new();
    TS.get_or_init(|| Mutex::new(0))
}

fn now_millis() -> i64 {
    crate::db::now_millis()
}

// ---------------------------------------------------------------------------
// Cookie 工具（UCCookieUtil：与夸克共用同一套 __puus/__pus 合并/剥离逻辑）
// ---------------------------------------------------------------------------

const TRACKED: [&str; 2] = ["__puus", "__pus"];

/// 把响应 Set-Cookie 列表里的最新 __puus/__pus 合并回原 Cookie 串。
pub fn merge_from_set_cookies(original: &str, set_cookies: &[String]) -> String {
    let mut cookie = original.to_string();
    for sc in set_cookies {
        let kv = sc.split(';').next().unwrap_or("").trim();
        let Some(eq) = kv.find('=').filter(|i| *i > 0) else { continue };
        let (name, value) = kv.split_at(eq);
        if TRACKED.contains(&name) {
            cookie = set_or_replace(&cookie, name, &value[1..]);
        }
    }
    cookie
}

/// 去掉 __puus，用于触发服务端重新下发。
pub fn without_puus(cookie: &str) -> String {
    cookie
        .split(';')
        .map(str::trim)
        .filter(|part| !part.starts_with("__puus="))
        .collect::<Vec<_>>()
        .join("; ")
}

fn set_or_replace(cookie: &str, name: &str, value: &str) -> String {
    let mut parts: Vec<String> = cookie.split(';').map(|p| p.trim().to_string()).collect();
    let kv = format!("{name}={value}");
    match parts.iter().position(|p| p.starts_with(&format!("{name}="))) {
        Some(idx) => parts[idx] = kv,
        None => parts.push(kv),
    }
    parts.join("; ")
}

/// 从响应 Set-Cookie 里取出游客态令牌，返回可直接当 Cookie 头用的 `__pugs=值`；没有则 None。
fn pugs_from_set_cookies(set_cookies: &[String]) -> Option<String> {
    set_cookies
        .iter()
        .map(|sc| sc.split(';').next().unwrap_or("").trim().to_string())
        .find(|kv| kv.starts_with("__pugs=") && kv.len() > "__pugs=".len())
}

fn set_cookies_of(resp: &reqwest::Response) -> Vec<String> {
    resp.headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect()
}

/// Cookie 回写落库（UCAccountRepository.cookieSink 的语义：只回写本次请求所用 Cookie 所属的那一行）。
fn persist_merged_cookie(original: &str, merged: &str) {
    if original.trim().is_empty() || original == merged {
        return;
    }
    let db = crate::db::global();
    let Some(target) = db
        .uc_accounts()
        .unwrap_or_default()
        .into_iter()
        .find(|a| a.cookie == original)
    else {
        return;
    };
    let mut updated = target;
    updated.cookie = merged.to_string();
    updated.updated_at = now_millis();
    let _ = db.uc_upsert(&updated);
}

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

fn j_bool(v: &Value, key: &str, def: bool) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) if s == "true" => true,
        Some(Value::String(s)) if s == "false" => false,
        _ => def,
    }
}

fn j_str_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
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

/// 常见视频扩展名（分享视频优先走 play/video_preview 原画直链绕过会员墙）。
const VIDEO_EXTS: [&str; 10] = ["mp4", "mkv", "mov", "avi", "webm", "flv", "ts", "m3u8", "wmv", "rmvb"];

fn is_video(name: &str) -> bool {
    let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
    VIDEO_EXTS.contains(&ext.as_str())
}

// ---------------------------------------------------------------------------
// 账号
// ---------------------------------------------------------------------------

/// 关键 Cookie 字段，缺失则视为未登录（UC 与夸克共用）。
pub fn is_valid_cookie(cookie: &str) -> bool {
    cookie.contains("__pus=") && cookie.contains("__puus=")
}

/// 获取昵称（account/info）。
async fn fetch_nickname(cookie: &str) -> Option<String> {
    let client = crate::http::api_client().await;
    let resp = client
        .get(ACCOUNT_INFO_URL)
        .header("Cookie", cookie)
        .header("User-Agent", USER_AGENT)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let json: Value = serde_json::from_str(&resp.text().await.ok()?).ok()?;
    if !j_bool(&json, "success", false) {
        return None;
    }
    let nickname = j_str(json.get("data")?, "nickname");
    (!nickname.trim().is_empty()).then_some(nickname)
}

/// 刷新会话 Cookie（对应 AList refreshPuus；剥离 __puus 后请求 /config 触发重新下发）。
async fn refresh_session(cookie: &str) -> Option<String> {
    let client = crate::http::api_client().await;
    let resp = client
        .get(CONFIG_URL)
        .header("Cookie", without_puus(cookie))
        .header("User-Agent", USER_AGENT)
        .header("Referer", DOWNLOAD_REFERER)
        .send()
        .await
        .ok()?;
    let merged = merge_from_set_cookies(cookie, &set_cookies_of(&resp));
    persist_merged_cookie(cookie, &merged);
    Some(merged)
}

// ---------------------------------------------------------------------------
// 请求构造与响应解析
// ---------------------------------------------------------------------------

fn get_req(client: &reqwest::Client, url: &str, cookie: &str) -> reqwest::RequestBuilder {
    client.get(url).header("Cookie", cookie).header("User-Agent", USER_AGENT)
}

fn post_json_req(client: &reqwest::Client, url: &str, cookie: &str, body: &str) -> reqwest::RequestBuilder {
    client
        .post(url)
        .header("Cookie", cookie)
        .header("User-Agent", USER_AGENT)
        .header("Content-Type", "application/json")
        .body(body.to_string())
}

/// parseData 对应物：执行请求 → 合并 Set-Cookie → 校验 status → 取 data（对象）。
async fn execute_parse(build: impl FnOnce(reqwest::Client) -> reqwest::RequestBuilder, cookie: &str) -> crate::ApiResult<Value> {
    let client = crate::http::api_client().await;
    let resp = build(client).send().await.map_err(|e| e.to_string())?;
    let code = resp.status().as_u16();
    persist_merged_cookie(cookie, &merge_from_set_cookies(cookie, &set_cookies_of(&resp)));
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if body.is_empty() {
        return Err("请求失败：响应为空".into());
    }
    let json: Value = serde_json::from_str(&body).map_err(|_| format!("响应解析失败（HTTP {code}）"))?;
    if j_long(&json, "status") != 200 {
        let msg = j_str(&json, "message");
        return Err(if msg.is_empty() { "请求失败".into() } else { msg });
    }
    json.get("data")
        .filter(|d| d.is_object())
        .cloned()
        .ok_or_else(|| "响应缺少 data".into())
}

// ---------------------------------------------------------------------------
// 分享解析 API
// ---------------------------------------------------------------------------

/// 获取分享 Token（body 为 pwd_id/passcode/share_for_transfer，用于转存/下载场景）。
async fn get_share_token(share_id: &str, pwd: &str, cookie: &str) -> crate::ApiResult<(String, String)> {
    let body = json!({
        "pwd_id": share_id,
        "passcode": pwd,
        "share_for_transfer": true,
    })
    .to_string();
    let data = execute_parse(|c| post_json_req(&c, SHARE_TOKEN_URL, cookie, &body), cookie).await?;
    Ok((j_str(&data, "stoken"), j_str(&data, "title")))
}

/// 获取转存分享文件列表（transfer_share/detail，官方下载流程）。
/// GET + query 携带 stoken → 返回的 share_fid_token 与 stoken 绑定，download 才能通过校验。
async fn get_transfer_share_files(
    share_id: &str,
    stoken: &str,
    pdir_fid: &str,
    cookie: &str,
    page: usize,
    size: usize,
) -> crate::ApiResult<Vec<CloudFile>> {
    let url = format!(
        "{TRANSFER_SHARE_DETAIL_URL}&pwd_id={share_id}&pdir_fid={pdir_fid}&fetch_file_list=1&passcode=&_page={page}&_size={size}&_fetch_total=1&_fetch_task=1&_fetch_share=1&_sort=&stoken={}",
        url_encode(stoken)
    );
    let data = execute_parse(
        |c| {
            c.get(&url)
                .header("Cookie", cookie)
                .header("User-Agent", USER_AGENT)
                .header("Origin", "https://fast.uc.cn")
                .header("Referer", "https://fast.uc.cn/")
        },
        cookie,
    )
    .await?;
    Ok(parse_transfer_share_files(&data))
}

/// transfer_share/detail 响应解析（纯函数，可单测）：兼容 data.list 或 data.detail_info.list。
fn parse_transfer_share_files(data: &Value) -> Vec<CloudFile> {
    let arr = data
        .get("list")
        .and_then(Value::as_array)
        .or_else(|| data.pointer("/detail_info/list").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();
    arr.iter()
        .map(|item| CloudFile {
            fid: j_str(item, "fid"),
            fname: j_str(item, "file_name"),
            fsize: j_long(item, "size"),
            isdir: j_bool(item, "dir", false),
            pdir_fid: j_str(item, "pdir_fid"),
            fid_token: j_str(item, "share_fid_token"),
            modify_time: j_str(item, "updated_at"),
            source_fid: String::new(),
        })
        .collect()
}

/// 个人网盘文件列表（兼容 file_name/fname、size/fsize、dir/isdir 双字段形态）。
/// 对齐 Kotlin UCApi.getFileList / ensureTempDir 语义保留（分享下载官方流程不转存，故常规模型下未接线）。
#[allow(dead_code)]
async fn get_file_list(pdir_fid: &str, cookie: &str, page: usize, size: usize) -> crate::ApiResult<Vec<CloudFile>> {
    let url = format!("{FILE_URL}&pdir_fid={pdir_fid}&page={page}&size={size}");
    let data = execute_parse(|c| get_req(&c, &url, cookie), cookie).await?;
    Ok(parse_personal_files(&data))
}

#[allow(dead_code)]
fn parse_personal_files(data: &Value) -> Vec<CloudFile> {
    let arr = data.get("list").and_then(Value::as_array).cloned().unwrap_or_default();
    arr.iter()
        .map(|item| {
            let fname = {
                let n = j_str(item, "file_name");
                if n.is_empty() { j_str(item, "fname") } else { n }
            };
            CloudFile {
                fid: j_str(item, "fid"),
                fname,
                fsize: if item.get("size").is_some() { j_long(item, "size") } else { j_long(item, "fsize") },
                isdir: j_bool(item, "dir", false) || j_long(item, "isdir") == 1,
                pdir_fid: j_str(item, "pdir_fid"),
                fid_token: j_str(item, "fid_token"),
                modify_time: j_str(item, "modify_time"),
                source_fid: String::new(),
            }
        })
        .collect()
}

/// 创建目录（个人网盘），返回新目录 fid。
async fn create_folder(name: &str, parent_fid: &str, cookie: &str) -> crate::ApiResult<String> {
    let body = json!({ "pdir_fid": parent_fid, "file_name": name, "dir_path": "", "dir_init_lock": false }).to_string();
    let data = execute_parse(|c| post_json_req(&c, FILE_URL, cookie, &body), cookie).await?;
    Ok(j_str(&data, "fid"))
}

/// 转存分享文件到个人网盘目录，返回异步任务 id。
async fn save_share_file(
    share_id: &str,
    stoken: &str,
    pdir_fid: &str,
    fid: &str,
    fid_token: &str,
    to_pdir_fid: &str,
    cookie: &str,
) -> crate::ApiResult<Option<String>> {
    let body = json!({
        "pwd_id": share_id,
        "stoken": stoken,
        "pdir_fid": pdir_fid,
        "to_pdir_fid": to_pdir_fid,
        "fid_list": [fid],
        "fid_token_list": [fid_token],
        "scene": "link",
    })
    .to_string();
    let data = execute_parse(|c| post_json_req(&c, SAVE_URL, cookie, &body), cookie).await?;
    let task_id = j_str(&data, "task_id");
    Ok((!task_id.is_empty()).then_some(task_id))
}

/// 轮询异步转存任务（最多 10 次 × 1s）：转存后的新 fid 在 data.save_as.save_as_top_fids[0]。
async fn poll_task(task_id: &str, cookie: &str) -> Option<String> {
    let url = format!("{TASK_URL}&task_id={}&retry_index=0", url_encode(task_id));
    for _ in 0..10 {
        let saved_fid = async {
            let client = crate::http::api_client().await;
            let resp = get_req(&client, &url, cookie).send().await.ok()?;
            let json: Value = serde_json::from_str(&resp.text().await.ok()?).ok()?;
            if j_long(&json, "status") != 200 {
                return None;
            }
            let data = json.get("data")?;
            let finished = j_long(data, "finished_at") > 0 || j_long(data, "status") == 2 || j_long(data, "task_status") == 2;
            if !finished {
                return None;
            }
            let fid = data.pointer("/save_as/save_as_top_fids/0").map(j_str_value).unwrap_or_default();
            (!fid.is_empty()).then_some(fid)
        }
        .await;
        if let Some(fid) = saved_fid {
            return Some(fid);
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    None
}

// ---------------------------------------------------------------------------
// 下载直链
// ---------------------------------------------------------------------------

/// download 接口响应解析（data 为数组；纯函数，可单测）。
fn parse_download_response(json: &Value) -> crate::ApiResult<DownloadLink> {
    let item = json
        .pointer("/data/0")
        .ok_or("未返回下载链接")?;
    Ok(DownloadLink {
        fid: j_str(item, "fid"),
        filename: {
            let n = j_str(item, "file_name");
            if n.is_empty() { j_str(item, "filename") } else { n }
        },
        download_url: j_str(item, "download_url"),
        size: j_long(item, "size"),
        ..Default::default()
    })
}

/// UC 官方下载流程（无需转存）：
/// POST file/download?entry=ft，body: {"fids":[分享fid],"pwd_id":短码,"stoken":..,"fids_token":[分享fid_token]}。
async fn get_share_download_link_api(
    fid: &str,
    fid_token: &str,
    stoken: &str,
    pwd_id: &str,
    cookie: &str,
) -> crate::ApiResult<DownloadLink> {
    let body = json!({ "fids": [fid], "pwd_id": pwd_id, "stoken": stoken, "fids_token": [fid_token] }).to_string();
    let client = crate::http::api_client().await;
    let resp = post_json_req(&client, DOWNLOAD_URL, cookie, &body).send().await.map_err(|e| e.to_string())?;
    persist_merged_cookie(cookie, &merge_from_set_cookies(cookie, &set_cookies_of(&resp)));
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if body.is_empty() {
        return Err("获取下载链接失败：响应为空".into());
    }
    let json: Value = serde_json::from_str(&body).map_err(|_| "响应解析失败".to_string())?;
    if j_long(&json, "status") != 200 {
        let msg = j_str(&json, "message");
        return Err(if msg.is_empty() { "获取下载链接失败".into() } else { msg });
    }
    parse_download_response(&json)
}

/// 游客取链的服务端错误码 → 中文提示（错误码表对齐相应适配器）。
fn guest_error_message(code: i64, message: &str) -> String {
    match code {
        31001 => "该分享需要登录 UC 网盘后才能下载".into(),
        23018 => "该文件超出游客可获取的大小上限，请先登录 UC 网盘再下载".into(),
        14001 => "分享已失效或提取码有误，请重新解析".into(),
        41020 => "文件令牌已过期，请重新解析分享".into(),
        _ => {
            if message.is_empty() { "获取下载链接失败".into() } else { message.to_string() }
        }
    }
}

/// 游客分享取链（未登录直链）：与登录态同一个端点、同一个 body
/// （不带账号 Cookie，只带分享参数 + uc-cloud-drive 客户端 UA）。
/// 下载层只认服务端随本次响应 Set-Cookie 下发的游客态 `__pugs`（缺它 CDN 直接 403）。
async fn get_guest_share_download_link_api(
    fid: &str,
    fid_token: &str,
    stoken: &str,
    pwd_id: &str,
) -> crate::ApiResult<DownloadLink> {
    let body = json!({ "fids": [fid], "pwd_id": pwd_id, "stoken": stoken, "fids_token": [fid_token] }).to_string();
    let cached = guest_pugs().lock().unwrap_or_else(|e| e.into_inner()).clone();
    let client = crate::http::api_client().await;
    let mut req = client
        .post(DOWNLOAD_URL)
        .header("User-Agent", GUEST_UA)
        .header("Sec-Ch-Ua", GUEST_SEC_CH_UA)
        .header("Content-Type", "application/json")
        .body(body);
    if !cached.trim().is_empty() {
        req = req.header("Cookie", cached.as_str());
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let http_code = resp.status().as_u16();
    // 先取本次响应的 __pugs（与本次直链同响应绑定，不能用别的响应/上一次的值）
    let response_pugs = pugs_from_set_cookies(&set_cookies_of(&resp));
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if body.is_empty() {
        return Err("获取下载链接失败：响应为空".into());
    }
    if let Some(pugs) = response_pugs.as_ref() {
        *guest_pugs().lock().unwrap_or_else(|e| e.into_inner()) = pugs.clone();
    }
    let json: Value = serde_json::from_str(&body).map_err(|_| format!("响应解析失败（HTTP {http_code}）"))?;
    let code = j_long(&json, "code");
    if j_long(&json, "status") != 200 && code != 0 {
        return Err(guest_error_message(code, &j_str(&json, "message")));
    }
    let mut link = parse_download_response(&json)?;
    link.guest_cookie = response_pugs.unwrap_or_else(|| guest_pugs().lock().unwrap_or_else(|e| e.into_inner()).clone());
    Ok(link)
}

/// 获取下载直链（转存后/个人网盘分享通道文件；对齐 Kotlin 接口项保留）。
#[allow(dead_code)]
async fn get_download_link(fid: &str, cookie: &str) -> crate::ApiResult<DownloadLink> {
    let body = json!({ "fids": [fid] }).to_string();
    let client = crate::http::api_client().await;
    let resp = post_json_req(&client, DOWNLOAD_URL, cookie, &body).send().await.map_err(|e| e.to_string())?;
    persist_merged_cookie(cookie, &merge_from_set_cookies(cookie, &set_cookies_of(&resp)));
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if body.is_empty() {
        return Err("获取下载链接失败：响应为空".into());
    }
    let json: Value = serde_json::from_str(&body).map_err(|_| "响应解析失败".to_string())?;
    if j_long(&json, "status") != 200 && j_long(&json, "code") != 0 {
        let msg = j_str(&json, "message");
        return Err(if msg.is_empty() { "获取下载链接失败".into() } else { msg });
    }
    parse_download_response(&json)
}

/// 云盘下载直链（个人云盘文件用，非 entry=ft 分享通道；CLOUD_UA）。
async fn cloud_get_download_link(fid: &str, cookie: &str) -> crate::ApiResult<DownloadLink> {
    let body = json!({ "fids": [fid] }).to_string();
    let client = crate::http::api_client().await;
    let resp = client
        .post(CLOUD_DOWNLOAD_URL)
        .header("Cookie", cookie)
        .header("User-Agent", CLOUD_UA)
        .header("Origin", "https://drive.uc.cn")
        .header("Referer", "https://drive.uc.cn/")
        .header("Content-Type", "application/json;charset=UTF-8")
        .body(body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if body.is_empty() {
        return Err("获取下载链接失败：响应为空".into());
    }
    let json: Value = serde_json::from_str(&body).map_err(|_| "响应解析失败".to_string())?;
    if j_long(&json, "status") != 200 && j_long(&json, "code") != 0 {
        let msg = j_str(&json, "message");
        return Err(if msg.is_empty() { "获取下载链接失败".into() } else { msg });
    }
    parse_download_response(&json)
}

/// 分享视频预览（原画直链，绕过非会员视频下载被换成宣传片的问题）。
/// GET share/sharepage/video_preview → data.play_info.url（原画 OSS 直链）+ size（原画大小）。
/// 仅对分享态视频有意义；链接约 3 小时有效（x-ttl=10800）。失败返回 None。
async fn get_video_preview(pwd_id: &str, stoken: &str, fid: &str, fid_token: &str, cookie: &str) -> Option<DownloadLink> {
    let url = format!(
        "{VIDEO_PREVIEW_URL}?pr=UCBrowser&fr=h5&pwd_id={}&stoken={}&fid={}&fid_token={}",
        url_encode(pwd_id),
        url_encode(stoken),
        url_encode(fid),
        url_encode(fid_token)
    );
    let client = crate::http::api_client().await;
    let resp = client
        .get(&url)
        .header("Cookie", cookie)
        .header("User-Agent", USER_AGENT)
        .header("Origin", WEB_ORIGIN)
        .header("Referer", DOWNLOAD_REFERER)
        .header("Content-Type", "application/json")
        .send()
        .await
        .ok()?;
    let json: Value = serde_json::from_str(&resp.text().await.ok()?).ok()?;
    if j_long(&json, "status") != 200 && j_long(&json, "code") != 0 {
        return None;
    }
    let play_info = json.pointer("/data/play_info")?;
    let url = j_str(play_info, "url");
    if url.is_empty() {
        return None;
    }
    Some(DownloadLink {
        fid: fid.to_string(),
        filename: String::new(),
        download_url: url,
        size: j_long(play_info, "size"),
        ..Default::default()
    })
}

// ---------------------------------------------------------------------------
// 云盘文件管理
// ---------------------------------------------------------------------------

/// 网盘空间详情（/1/clouddrive/member：total_capacity / use_capacity，CLOUD_UA）。
async fn get_quota(cookie: &str) -> Option<QuotaInfo> {
    let url = "https://pc-api.uc.cn/1/clouddrive/member?pr=UCBrowser&fr=pc&fetch_subscribe=true&_ch=home";
    let client = crate::http::api_client().await;
    let resp = client
        .get(url)
        .header("Cookie", cookie)
        .header("User-Agent", CLOUD_UA)
        .header("Origin", "https://drive.uc.cn")
        .header("Referer", "https://drive.uc.cn/")
        .send()
        .await
        .ok()?;
    let json: Value = serde_json::from_str(&resp.text().await.ok()?).ok()?;
    let data = json.get("data")?;
    Some(QuotaInfo {
        used: j_long(data, "use_capacity"),
        total: j_long(data, "total_capacity"),
        used_in_trash: 0,
    })
}

/// 云盘文件列表（/1/clouddrive/file/sort；CLOUD_UA）。
async fn list_cloud_files_page(pdir_fid: &str, cookie: &str, page: usize, size: usize) -> crate::ApiResult<Vec<CloudFile>> {
    let url = format!(
        "{CLOUD_FILE_SORT_URL}&pdir_fid={pdir_fid}&_page={page}&_size={size}&_fetch_total=1&_fetch_sub_dirs=0&_sort=file_type%3Aasc%2Cupdated_at%3Adesc"
    );
    let data = execute_parse(
        |c| {
            c.get(&url)
                .header("Cookie", cookie)
                .header("User-Agent", CLOUD_UA)
                .header("Origin", "https://drive.uc.cn")
                .header("Referer", "https://drive.uc.cn/")
        },
        cookie,
    )
    .await?;
    Ok(parse_cloud_sort_files(&data))
}

fn parse_cloud_sort_files(data: &Value) -> Vec<CloudFile> {
    let arr = data.get("list").and_then(Value::as_array).cloned().unwrap_or_default();
    arr.iter()
        .map(|item| {
            let fname = {
                let n = j_str(item, "file_name");
                if n.is_empty() { j_str(item, "fname") } else { n }
            };
            CloudFile {
                fid: j_str(item, "fid"),
                fname,
                fsize: j_long(item, "size"),
                isdir: j_bool(item, "dir", false),
                pdir_fid: j_str(item, "pdir_fid"),
                fid_token: String::new(),
                modify_time: j_str(item, "updated_at"),
                source_fid: String::new(),
            }
        })
        .collect()
}

/// 拉取整个目录的云盘文件列表（自动翻页 + fid 去重 + 整页无新增即停止）。
async fn list_all_cloud_files(pdir_fid: &str, cookie: &str, page_size: usize, max_pages: usize) -> crate::ApiResult<Vec<CloudFile>> {
    let first = list_cloud_files_page(pdir_fid, cookie, 1, page_size).await?;
    let mut merged: Vec<CloudFile> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let merge = |batch: Vec<CloudFile>, merged: &mut Vec<CloudFile>, seen: &mut std::collections::HashSet<String>| -> usize {
        let mut added = 0;
        for file in batch {
            let key = if file.fid.is_empty() {
                format!("{}/{}", file.pdir_fid, file.fname)
            } else {
                file.fid.clone()
            };
            if seen.insert(key) {
                merged.push(file);
                added += 1;
            }
        }
        added
    };
    merge(first.clone(), &mut merged, &mut seen);
    let mut page = 2;
    while first.len() >= page_size && page <= max_pages {
        let batch = list_cloud_files_page(pdir_fid, cookie, page, page_size).await?;
        if batch.is_empty() {
            break;
        }
        if merge(batch, &mut merged, &mut seen) == 0 {
            break;
        }
        page += 1;
    }
    Ok(merged)
}

/// 删除文件（action_type=2 + filelist + exclude_fids）；异步任务。
async fn delete_file(fid: &str, cookie: &str) -> crate::ApiResult<()> {
    let body = json!({ "action_type": 2, "filelist": [fid], "exclude_fids": [] }).to_string();
    execute_parse(|c| post_json_req(&c, DELETE_URL, cookie, &body), cookie).await?;
    Ok(())
}

/// 重命名（POST file/rename）。
async fn rename_file(fid: &str, new_name: &str, cookie: &str) -> crate::ApiResult<bool> {
    let body = json!({ "fid": fid, "file_name": new_name }).to_string();
    let client = crate::http::api_client().await;
    let resp = post_json_req(&client, RENAME_URL, cookie, &body).send().await.map_err(|e| e.to_string())?;
    let json: Value = serde_json::from_str(&resp.text().await.map_err(|e| e.to_string())?).unwrap_or(Value::Null);
    Ok(j_long(&json, "status") == 200)
}

/// 移动（action_type=1 + to_pdir_fid + filelist）；异步任务。
async fn move_file(fid: &str, to_pdir_fid: &str, cookie: &str) -> crate::ApiResult<()> {
    let body = json!({ "action_type": 1, "to_pdir_fid": to_pdir_fid, "filelist": [fid], "exclude_fids": [] }).to_string();
    execute_parse(|c| post_json_req(&c, MOVE_URL, cookie, &body), cookie).await?;
    Ok(())
}

/// 轮询分享创建任务（GET /1/clouddrive/task），返回 share_id；超时返回 None。
async fn poll_share_task(task_id: &str, cookie: &str) -> Option<String> {
    let url = format!("{TASK_URL}&task_id={}&retry_index=0", url_encode(task_id));
    for _ in 0..15 {
        let share_id = async {
            let client = crate::http::api_client().await;
            let resp = get_req(&client, &url, cookie).send().await.ok()?;
            let json: Value = serde_json::from_str(&resp.text().await.ok()?).ok()?;
            if j_long(&json, "status") != 200 {
                return None;
            }
            let data = json.get("data")?;
            let finished = j_long(data, "finished_at") > 0 || j_long(data, "status") == 2;
            if !finished {
                return None;
            }
            let id = j_str(data, "share_id");
            (!id.is_empty()).then_some(id)
        }
        .await;
        if let Some(id) = share_id {
            return Some(id);
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    None
}

/// 创建分享（异步任务：先拿 task_id 再轮询直到完成拿 share_id）。
async fn create_share_api(
    fid_list: &[String],
    title: &str,
    url_type: i32,
    passcode: &str,
    expired_type: i32,
    cookie: &str,
) -> crate::ApiResult<String> {
    let title = {
        let t = title.trim();
        if t.is_empty() { "分享文件".to_string() } else { t.to_string() }
    };
    let mut body = json!({
        "fid_list": fid_list,
        "title": title,
        "url_type": url_type,
        "expired_type": expired_type,
        "public_search": if passcode.trim().is_empty() { 1 } else { 0 },
    });
    if !passcode.trim().is_empty() {
        body["passcode"] = json!(passcode);
    }
    let data = execute_parse(|c| post_json_req(&c, SHARE_CREATE_URL, cookie, &body.to_string()), cookie).await?;
    let task_id = j_str(&data, "task_id");
    if task_id.is_empty() {
        return Err("创建分享失败".into());
    }
    poll_share_task(&task_id, cookie).await.ok_or_else(|| "创建分享超时".to_string())
}

/// 查询分享信息（POST share/password body={share_id} → 链接/提取码/标题）。
async fn get_share_info(share_id: &str, cookie: &str) -> crate::ApiResult<(String, String)> {
    let body = json!({ "share_id": share_id }).to_string();
    let data = execute_parse(|c| post_json_req(&c, SHARE_INFO_URL, cookie, &body), cookie).await?;
    Ok((j_str(&data, "share_url"), j_str(&data, "pwd_id")))
}

// ---------------------------------------------------------------------------
// 冻结签名实现（UCResolveRepository）
// ---------------------------------------------------------------------------

pub async fn create_session(url: &str, pwd: Option<&str>, cred: &str) -> crate::ApiResult<ShareSession> {
    let parsed = crate::share_link::parse_share(url).ok_or("无法识别分享链接")?;
    let effective_pwd = pwd.filter(|p| !p.trim().is_empty()).or(parsed.pwd.as_deref()).unwrap_or_default();
    let (stoken, title) = get_share_token(&parsed.share_id, effective_pwd, cred).await?;
    Ok(ShareSession {
        share_id: parsed.share_id,
        stoken,
        title,
    })
}

pub async fn list_files(session: &ShareSession, dir_fid: &str, cred: &str) -> crate::ApiResult<Vec<CloudFile>> {
    // 必须用 transfer_share/detail（带 stoken），返回的 share_fid_token 与 stoken 绑定
    let mut all: Vec<CloudFile> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut page = 1;
    while page <= MAX_PAGES {
        let batch = get_transfer_share_files(&session.share_id, &session.stoken, dir_fid, cred, page, PAGE_SIZE).await?;
        if batch.is_empty() {
            break;
        }
        let mut added = 0;
        for file in batch {
            let key = if file.fid.is_empty() {
                format!("{}/{}", file.pdir_fid, file.fname)
            } else {
                file.fid.clone()
            };
            if seen.insert(key) {
                all.push(file);
                added += 1;
            }
        }
        if added == 0 {
            break;
        }
        page += 1;
    }
    Ok(all)
}

/// 转存前置空间校验：空间不足直接抛出，不再走后面的转存与轮询。
async fn check_space(file: &CloudFile, cookie: &str, skip: bool) -> crate::ApiResult<()> {
    if skip {
        return Ok(());
    }
    let required = (file.fsize > 0).then_some(file.fsize);
    crate::share_link::ensure_enough_space(required, "UC", get_quota(cookie).await)
}

pub async fn transfer_file(
    session: &ShareSession,
    file: &CloudFile,
    to_dir_fid: &str,
    cred: &str,
    skip_space_check: bool,
) -> crate::ApiResult<Option<String>> {
    check_space(file, cred, skip_space_check).await?;
    let task_id = save_share_file(
        &session.share_id,
        &session.stoken,
        &file.pdir_fid,
        &file.fid,
        &file.fid_token,
        to_dir_fid,
        cred,
    )
    .await?
    .ok_or("转存失败")?;
    let fid = poll_task(&task_id, cred).await.ok_or_else(|| "转存超时，请稍后重试".to_string())?;
    Ok(Some(fid))
}

/// UC 官方下载流程：无需转存！直接用分享凭证调 download 接口取直链。
/// 视频优先用分享态 video_preview 取**原画**直链（走播放回调 checkplay，不换片）。
pub async fn get_share_download_link(
    session: &ShareSession,
    file: &CloudFile,
    cred: &str,
) -> crate::ApiResult<DownloadLink> {
    if is_video(&file.fname) {
        if let Some(preview) = get_video_preview(&session.share_id, &session.stoken, &file.fid, &file.fid_token, cred).await {
            return Ok(DownloadLink {
                fid: file.fid.clone(),
                filename: file.fname.clone(),
                download_url: preview.download_url,
                size: preview.size,
                is_hls: false,
                ..Default::default()
            });
        }
    }
    get_share_download_link_api(&file.fid, &file.fid_token, &session.stoken, &session.share_id, cred).await
}

/// UC 免转存取链与常规取链同一条路（官方流程本就不转存；对齐接口默认实现语义）。
pub async fn get_share_download_link_without_save(
    session: &ShareSession,
    file: &CloudFile,
    cred: &str,
) -> crate::ApiResult<DownloadLink> {
    get_share_download_link(session, file, cred).await
}

/// 游客取链（未登录）：与登录态同一条 download 接口，只是不带账号 Cookie，
/// 由服务端下发游客态 __pugs（UC 实测大文件也放行，不做大小限制）。
/// 视频不走 video_preview —— 那条链路依赖登录态，这里直接取普通直链。
pub async fn get_guest_share_download_link(
    session: &ShareSession,
    file: &CloudFile,
) -> crate::ApiResult<DownloadLink> {
    get_guest_share_download_link_api(&file.fid, &file.fid_token, &session.stoken, &session.share_id).await
}

pub async fn cleanup_temp_dir(_dir_fid: &str, _cred: &str) -> crate::ApiResult<()> {
    Ok(())
}

pub async fn ensure_batch_space(sizes: &[i64], cred: &str) -> crate::ApiResult<()> {
    crate::share_link::ensure_enough_space_for_batch(sizes, "UC", get_quota(cred).await).map(|_| ())
}

// ---------------------------------------------------------------------------
// 云盘文件操作
// ---------------------------------------------------------------------------

async fn require_cred(cred: &str) -> crate::ApiResult<String> {
    if cred.trim().is_empty() {
        Err("请先登录 UC 网盘".into())
    } else {
        Ok(cred.to_string())
    }
}

pub async fn cloud_list(dir_fid: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let cookie = require_cred(&credential().await).await?;
    let parent = if dir_fid.trim().is_empty() { DEFAULT_PDIR_FID } else { dir_fid };
    list_all_cloud_files(parent, &cookie, 50, 200).await
}

pub async fn cloud_mkdir(dir_fid: &str, name: &str) -> crate::ApiResult<()> {
    let cookie = require_cred(&credential().await).await?;
    let parent = if dir_fid.trim().is_empty() { DEFAULT_PDIR_FID } else { dir_fid };
    let fid = create_folder(name, parent, &cookie).await?;
    if fid.is_empty() {
        return Err("创建目录失败".into());
    }
    Ok(())
}

pub async fn cloud_rename(file: &CloudFile, new_name: &str) -> crate::ApiResult<()> {
    let cookie = require_cred(&credential().await).await?;
    if rename_file(&file.fid, new_name, &cookie).await? {
        Ok(())
    } else {
        Err("重命名失败".into())
    }
}

pub async fn cloud_move(files: &[CloudFile], target_fid: &str, _target_path: Option<&str>) -> crate::ApiResult<()> {
    let cookie = require_cred(&credential().await).await?;
    for file in files {
        move_file(&file.fid, target_fid, &cookie).await?;
    }
    Ok(())
}

pub async fn cloud_delete(files: &[CloudFile]) -> crate::ApiResult<()> {
    let cookie = require_cred(&credential().await).await?;
    for file in files {
        delete_file(&file.fid, &cookie).await?;
    }
    Ok(())
}

pub async fn cloud_quota() -> crate::ApiResult<Option<QuotaInfo>> {
    let cookie = credential().await;
    if cookie.is_empty() {
        return Ok(None);
    }
    Ok(get_quota(&cookie).await)
}

pub async fn cloud_download_link(file: &CloudFile) -> crate::ApiResult<DownloadLink> {
    // 取链前主动保鲜 __puus：直链签名绑定取链时刻的 Cookie，避免 90 分钟后预览/下载 403/412
    let cookie = require_cred(&fresh_credential().await).await?;
    cloud_get_download_link(&file.fid, &cookie).await
}

/// 创建分享两步：createShare（异步任务，轮询拿 share_id）→ getShareInfo 取 shareUrl。
pub async fn cloud_create_share(
    fids: &[String],
    title: &str,
    passcode: &str,
    expired_type: i32,
) -> crate::ApiResult<String> {
    let cookie = require_cred(&credential().await).await?;
    let url_type = if passcode.trim().is_empty() { 1 } else { 2 };
    let share_id = create_share_api(fids, title, url_type, passcode, expired_type, &cookie).await?;
    let (share_url, _) = get_share_info(&share_id, &cookie).await?;
    if share_url.is_empty() {
        return Err("创建分享失败：未返回分享链接".into());
    }
    Ok(share_url)
}

// ---------------------------------------------------------------------------
// 账号
// ---------------------------------------------------------------------------

/// 当前登录 Cookie；空串 = 游客。
pub async fn credential() -> String {
    crate::db::global().uc_primary().map(|a| a.cookie).unwrap_or_default()
}

/// 取链前刷新 `__puus`；失败回落现值。
pub async fn fresh_credential() -> String {
    let Some(acc) = crate::db::global().uc_primary() else {
        return String::new();
    };
    let need = now_millis() - *last_refresh_ts().lock().unwrap_or_else(|e| e.into_inner()) > PUUS_REFRESH_INTERVAL_MS;
    if !need {
        return acc.cookie;
    }
    match refresh_session(&acc.cookie).await {
        Some(refreshed) => {
            let mut updated = acc;
            updated.cookie = refreshed.clone();
            updated.updated_at = now_millis();
            let _ = crate::db::global().uc_upsert(&updated);
            *last_refresh_ts().lock().unwrap_or_else(|e| e.into_inner()) = now_millis();
            refreshed
        }
        None => acc.cookie,
    }
}

/// 校验 Cookie 有效性；有效则拉取昵称并落库，返回 true；无效返回 false。
pub async fn login_cookie(credential: &str, new_account: bool) -> crate::ApiResult<bool> {
    if !is_valid_cookie(credential) {
        return Ok(false);
    }
    let nickname = fetch_nickname(credential).await.unwrap_or_else(|| "UC用户".into());
    let db = crate::db::global();
    let existing = db.uc_primary();
    let (id, is_primary, remark) = crate::cloud::baidu::resolve_account_slot(existing.as_ref(), new_account, "uc");
    let _ = db.uc_upsert(&QuarkAccount {
        id,
        cookie: credential.to_string(),
        nickname,
        updated_at: now_millis(),
        is_primary,
        remark,
    });
    *last_refresh_ts().lock().unwrap_or_else(|e| e.into_inner()) = now_millis();
    Ok(true)
}

/// 多源备选（C2）：其它账号各自免转存取链。返回 (备选凭证, 直链)。
pub async fn alt_source_links(
    session: &ShareSession,
    file: &CloudFile,
    main_cred: &str,
) -> crate::ApiResult<Vec<(String, DownloadLink)>> {
    let db = crate::db::global();
    let accounts = db.uc_accounts().unwrap_or_default();
    let mut out = Vec::new();
    for account in accounts {
        if account.cookie.is_empty() || account.cookie == main_cred {
            continue;
        }
        let cookie = if account.is_primary {
            fresh_credential().await
        } else {
            refresh_session(&account.cookie).await.unwrap_or_else(|| account.cookie.clone())
        };
        if let Ok(link) = get_share_download_link_api(&file.fid, &file.fid_token, &session.stoken, &session.share_id, &cookie).await {
            out.push((cookie, link));
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 转存分享列表解析_兼容两种结构() {
        // data.list
        let a = json!({ "list": [ { "fid": "f1", "file_name": "a", "size": 5, "dir": false, "pdir_fid": "0", "share_fid_token": "t1", "updated_at": "u1" } ] });
        let files = parse_transfer_share_files(&a);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].fid_token, "t1");
        // data.detail_info.list
        let b = json!({ "detail_info": { "list": [ { "fid": "f2", "file_name": "b", "size": 6, "dir": true, "pdir_fid": "0", "share_fid_token": "t2", "updated_at": "u2" } ] } });
        let files = parse_transfer_share_files(&b);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].fid, "f2");
        assert!(files[0].isdir);
        // 都没有 → 空列表
        assert!(parse_transfer_share_files(&json!({})).is_empty());
    }

    #[test]
    fn download响应解析_data数组首项() {
        let json = json!({
            "status": 200,
            "data": [ { "fid": "f", "file_name": "n.mp4", "download_url": "https://oss/uc", "size": 7 } ]
        });
        let link = parse_download_response(&json).unwrap();
        assert_eq!(link.fid, "f");
        assert_eq!(link.filename, "n.mp4");
        assert_eq!(link.download_url, "https://oss/uc");
        assert_eq!(link.size, 7);
        // data 缺失 / 空数组 → 「未返回下载链接」
        assert_eq!(parse_download_response(&json!({})).unwrap_err(), "未返回下载链接");
        assert_eq!(parse_download_response(&json!({ "data": [] })).unwrap_err(), "未返回下载链接");
        // filename 回落
        let alt = json!({ "data": [ { "fid": "f", "filename": "x.txt", "download_url": "u", "size": 1 } ] });
        assert_eq!(parse_download_response(&alt).unwrap().filename, "x.txt");
    }

    #[test]
    fn 游客错误码映射() {
        assert_eq!(guest_error_message(31001, ""), "该分享需要登录 UC 网盘后才能下载");
        assert_eq!(guest_error_message(23018, ""), "该文件超出游客可获取的大小上限，请先登录 UC 网盘再下载");
        assert_eq!(guest_error_message(14001, ""), "分享已失效或提取码有误，请重新解析");
        assert_eq!(guest_error_message(41020, ""), "文件令牌已过期，请重新解析分享");
        assert_eq!(guest_error_message(999, ""), "获取下载链接失败");
        assert_eq!(guest_error_message(999, "服务端消息"), "服务端消息");
    }

    #[test]
    fn 视频扩展名判定() {
        assert!(is_video("MOVIE.MP4"));
        assert!(is_video("a/b.mkv"));
        assert!(is_video("ts"));
        assert!(!is_video("archive.zip"));
        assert!(!is_video("noext"));
    }

    #[test]
    fn cookie工具与游客令牌() {
        let merged = merge_from_set_cookies(
            "a=1; __puus=old",
            &["__puus=new; Path=/".to_string(), "__pus=p; Path=/".to_string()],
        );
        assert_eq!(merged, "a=1; __puus=new; __pus=p");
        assert_eq!(without_puus("a=1; __puus=x"), "a=1");
        let pugs = pugs_from_set_cookies(&["__pugs=tok; Path=/".to_string()]);
        assert_eq!(pugs.as_deref(), Some("__pugs=tok"));
        assert_eq!(pugs_from_set_cookies(&["x=1".to_string()]), None);
        assert!(is_valid_cookie("__pus=a; __puus=b"));
        assert!(!is_valid_cookie("__pus=a"));
    }

    #[test]
    fn 个人盘与云盘排序列表解析() {
        let personal = json!({ "list": [
            { "fid": "a", "file_name": "新", "size": 3, "dir": false, "pdir_fid": "0", "fid_token": "t", "modify_time": "m" },
            { "fid": "b", "fname": "旧", "fsize": 4, "isdir": 1, "pdir_fid": "0" }
        ] });
        let files = parse_personal_files(&personal);
        assert_eq!(files[0].fname, "新");
        assert_eq!(files[1].fname, "旧");
        assert_eq!(files[1].fsize, 4);
        assert!(files[1].isdir);
        let sort = json!({ "list": [ { "fid": "c", "file_name": "c", "size": 1, "dir": false, "pdir_fid": "0", "updated_at": "u" } ] });
        let files = parse_cloud_sort_files(&sort);
        assert_eq!(files[0].modify_time, "u");
    }

    #[test]
    fn 分享token与转存详情url() {
        // transfer_share/detail 必须带 stoken（与返回的 share_fid_token 绑定）
        let url = format!(
            "{TRANSFER_SHARE_DETAIL_URL}&pwd_id=abc&pdir_fid=0&fetch_file_list=1&passcode=&_page=1&_size=50&_fetch_total=1&_fetch_task=1&_fetch_share=1&_sort=&stoken={}",
            url_encode("st/1")
        );
        assert!(url.contains("&stoken=st%2F1"));
    }
}
