//! 夸克网盘（QuarkApi.kt + QuarkConstants.kt + QuarkCdn.kt + QuarkAccountRepository.kt +
//! QuarkResolveRepository.kt 的 Rust 移植）。
//!
//! ⚠️ 本文件签名已冻结（cloud/mod.rs 依赖）；内部实现可自由组织。

use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};

use crate::db::QuarkAccount;
use crate::settings::SettingsRepository;
use crate::share_link::{CloudFile, DownloadLink, QuotaInfo, ShareSession};

/// 解析/下载 API 强制 User-Agent（对齐 QuarkConstants.API_USER_AGENT）。
pub const API_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) quark-cloud-drive/2.5.20 Chrome/100.0.4896.160 Electron/18.3.5.12-a038f7b798 Safari/537.36 Channel/pckk_other_ch";

/// 夸克 PC 客户端 User-Agent（账号信息接口用；对齐 QuarkConstants.USER_AGENT）。
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36 QuarkPC/6.0.8.649";

/// 验证登录状态的接口。
pub const ACCOUNT_INFO_URL: &str = "https://pan.quark.cn/account/info";

/// 业务 API 基础域名。
pub const API_BASE: &str = "https://drive-pc.quark.cn";

/// 获取分享 Token。
pub const SHARE_TOKEN_URL: &str = "https://drive-pc.quark.cn/1/clouddrive/share/sharepage/token?pr=ucpro&fr=pc";

/// 获取分享文件列表。
pub const SHARE_DETAIL_URL: &str = "https://drive-pc.quark.cn/1/clouddrive/share/sharepage/detail?pr=ucpro&fr=pc";

/// 获取下载直链。
pub const DOWNLOAD_URL: &str = "https://drive-pc.quark.cn/1/clouddrive/file/download?pr=ucpro&fr=pc&sys=win32&ve=3.23.2";

/// 根目录 fid。
pub const DEFAULT_PDIR_FID: &str = "0";

/// 个人网盘文件列表 / 创建目录。
pub const FILE_URL: &str = "https://drive-pc.quark.cn/1/clouddrive/file?pr=ucpro&fr=pc";

/// 个人网盘文件列表（排序）。
pub const CLOUD_FILE_SORT_URL: &str = "https://drive-pc.quark.cn/1/clouddrive/file/sort?pr=ucpro&fr=pc";

/// 转存分享文件。
pub const SAVE_URL: &str = "https://drive-pc.quark.cn/1/clouddrive/share/sharepage/save?pr=ucpro&fr=pc";

/// 异步任务查询。
pub const TASK_URL: &str = "https://drive-pc.quark.cn/1/clouddrive/task?pr=ucpro&fr=pc";

/// 删除文件（取链成功后清理临时转存）。
pub const DELETE_URL: &str = "https://drive-pc.quark.cn/1/clouddrive/file/delete?pr=ucpro&fr=pc&uc_param_str=";

/// 重命名文件。
pub const RENAME_URL: &str = "https://drive-pc.quark.cn/1/clouddrive/file/rename?pr=ucpro&fr=pc&uc_param_str=";

/// 移动文件。
pub const MOVE_URL: &str = "https://drive-pc.quark.cn/1/clouddrive/file/move?pr=ucpro&fr=pc&uc_param_str=";

/// 创建分享。
pub const SHARE_CREATE_URL: &str = "https://drive-pc.quark.cn/1/clouddrive/share?pr=ucpro&fr=pc&uc_param_str=";

/// 查询分享信息（body: share_id → share_url / passcode / pwd_id）。
pub const SHARE_INFO_URL: &str = "https://drive-pc.quark.cn/1/clouddrive/share/password?pr=ucpro&fr=pc&uc_param_str=";

/// 临时转存目录名。
pub const TEMP_DIR_NAME: &str = "YunX临时转存";

/// 临时转存子目录前缀（唯一子目录 tr_<时间戳>_<随机>，供启动一次性清理识别）。
pub const TEMP_SUBDIR_PREFIX: &str = "tr_";

/// 下载直链防盗链必须携带的 Referer（与 AList quark_uc meta.go:37 一致）。
pub const DOWNLOAD_REFERER: &str = "https://pan.quark.cn/";

/// 会话刷新探测接口：任意接口均可，用于重新下发 __puus（AList util.go:224 用 /config）。
pub const CONFIG_URL: &str = "https://drive-pc.quark.cn/1/clouddrive/config?pr=ucpro&fr=pc";

/// __puus 有效期约 3 小时，提前到 90 分钟刷新（对齐 AList 100±5 分钟）。
pub const PUUS_REFRESH_INTERVAL_MS: i64 = 90 * 60 * 1000;

/// 分享列表单页条数（服务端可能截到 50，因此翻页逻辑不按本页条数判断结束）。
const PAGE_SIZE: usize = 50;

/// 翻页安全上限（50 × 200 = 1 万项），防止异常响应导致死循环。
const MAX_PAGES: usize = 200;

// ---------------------------------------------------------------------------
// 状态（QuarkApi 实例字段 / QuarkAccountRepository 计时的对应物）
// ---------------------------------------------------------------------------

/// 游客态令牌 `__pugs`（未登录访问分享时由响应 Set-Cookie 下发，约 3 小时有效）。
/// 游客直链（dl-guest-*）必须回带该令牌，缺了 CDN 直接 412；进程内复用。
fn guest_pugs() -> &'static Mutex<String> {
    static PUGS: OnceLock<Mutex<String>> = OnceLock::new();
    PUGS.get_or_init(|| Mutex::new(String::new()))
}

/// 上次主动刷新 __puus 的时间戳（进程内；跨进程重启后首次下载会因间隔超时触发刷新）。
fn last_refresh_ts() -> &'static Mutex<i64> {
    static TS: OnceLock<Mutex<i64>> = OnceLock::new();
    TS.get_or_init(|| Mutex::new(0))
}

fn now_millis() -> i64 {
    crate::db::now_millis()
}

// ---------------------------------------------------------------------------
// Cookie 工具（QuarkCookieUtil：合并/剥离 __puus、__pus；对应 AList pkg/cookie）
// ---------------------------------------------------------------------------

const TRACKED: [&str; 2] = ["__puus", "__pus"];

/// 把响应 Set-Cookie 列表里的最新 __puus/__pus 合并回原 Cookie 串。
pub fn merge_from_set_cookies(original: &str, set_cookies: &[String]) -> String {
    let mut cookie = original.to_string();
    for sc in set_cookies {
        let kv = sc.split(';').next().unwrap_or("").trim();
        let eq = kv.find('=');
        let Some(eq) = eq.filter(|i| *i > 0) else { continue };
        let (name, value) = kv.split_at(eq);
        let value = &value[1..];
        if TRACKED.contains(&name) {
            cookie = set_or_replace(&cookie, name, value);
        }
    }
    cookie
}

/// 去掉 __puus，用于触发服务端重新下发（AList refreshPuus）。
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

/// Cookie 回写落库（QuarkAccountRepository.cookieSink 的语义）：
/// 只回写「本次请求所用 Cookie 所属的那一行」——多账号下载会拿别的账号取链，
/// 把它的 __puus 合并进主账号那一行会让主账号的会话签名与 uid 对不上（取链/直链 412）。
fn persist_merged_cookie(original: &str, merged: &str) {
    if original.trim().is_empty() || original == merged {
        return;
    }
    let db = crate::db::global();
    let Some(target) = db
        .quark_accounts()
        .unwrap_or_default()
        .into_iter()
        .find(|a| a.cookie == original)
    else {
        return;
    };
    let mut updated = target;
    updated.cookie = merged.to_string();
    updated.updated_at = now_millis();
    let _ = db.quark_upsert(&updated);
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

/// 直接把 Value 读成字符串（字符串原样、数字转写；用于 pointer 定位的叶子节点）。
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

// ---------------------------------------------------------------------------
// 账号（QuarkApi + QuarkAccountRepository）
// ---------------------------------------------------------------------------

/// 关键 Cookie 字段，缺失则视为未登录（对齐 QuarkConstants.isValidCookie）。
pub fn is_valid_cookie(cookie: &str) -> bool {
    cookie.contains("__pus=") && cookie.contains("__puus=")
}

/// 获取昵称（account/info；该接口无 status 字段，成功标志为 success:true）。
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

/// 刷新会话 Cookie（对应 AList quark_uc refreshPuus，修复 AlistGo/alist#830）：
/// 剥离 __puus 后请求任意接口（/config），服务端会在 Set-Cookie 中重新下发 __puus/__pus。
async fn refresh_session(cookie: &str) -> Option<String> {
    let client = crate::http::api_client().await;
    let resp = client
        .get(CONFIG_URL)
        .header("Cookie", without_puus(cookie))
        .header("User-Agent", API_USER_AGENT)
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
    client
        .get(url)
        .header("Cookie", cookie)
        .header("User-Agent", API_USER_AGENT)
}

fn post_json_req(client: &reqwest::Client, url: &str, cookie: &str, body: &str) -> reqwest::RequestBuilder {
    client
        .post(url)
        .header("Cookie", cookie)
        .header("User-Agent", API_USER_AGENT)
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
    // 服务端返回非 JSON（多半是 HTML 错误页/风控页）时带上 HTTP 状态码，
    // 便于分辨「未登录被拒（401/403）」与「分享已失效」
    let json: Value = serde_json::from_str(&body).map_err(|_| format!("响应解析失败（HTTP {code}）"))?;
    if j_long(&json, "status") != 200 {
        // 透传服务端 message，如「提取码错误」「分享已失效」等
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

/// 4.1 获取分享 Token（请求体携带 pwd_id/passcode）。
async fn get_share_token(share_id: &str, pwd: &str, cookie: &str) -> crate::ApiResult<(String, String)> {
    let body = json!({
        "pwd_id": share_id,
        "passcode": pwd,
        "support_visit_limit_private_share": true,
    })
    .to_string();
    let data = execute_parse(|c| post_json_req(&c, SHARE_TOKEN_URL, cookie, &body), cookie).await?;
    Ok((j_str(&data, "stoken"), j_str(&data, "title")))
}

/// 分享列表 URL（sharepage/detail；参数名必须为 pwd_id，并追加 ver=2 / _page / _size 等固定参数）。
fn share_detail_url(share_id: &str, stoken: &str, pdir_fid: &str, page: usize, size: usize) -> String {
    format!(
        "{SHARE_DETAIL_URL}&pwd_id={share_id}&stoken={}&pdir_fid={pdir_fid}&ver=2&force=0&_page={page}&_size={size}&_fetch_banner=0&_fetch_share=0&fetch_relate_conversation=0&_fetch_total=1&_sort=file_type:asc,file_name:asc",
        url_encode(stoken)
    )
}

/// 分享文件列表解析（官方字段：file_name / size / dir / share_fid_token，与 kkdo.md 文档不同，以抓包为准）。
fn parse_share_files(data: &Value) -> Vec<CloudFile> {
    let arr = data.get("list").and_then(Value::as_array).cloned().unwrap_or_default();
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

/// 4.2 获取分享文件列表（该接口需携带 Origin / Referer，否则可能返回 400）。
async fn get_share_files(share_id: &str, stoken: &str, pdir_fid: &str, cookie: &str, page: usize, size: usize) -> crate::ApiResult<Vec<CloudFile>> {
    let url = share_detail_url(share_id, stoken, pdir_fid, page, size);
    let data = execute_parse(
        |c| {
            c.get(&url)
                .header("Cookie", cookie)
                .header("User-Agent", API_USER_AGENT)
                .header("Origin", "https://pan.quark.cn")
                .header("Referer", "https://pan.quark.cn/")
        },
        cookie,
    )
    .await?;
    Ok(parse_share_files(&data))
}

/// 个人网盘文件列表（兼容 file_name/fname、size/fsize、dir/isdir 两种字段形态）。
async fn get_file_list(pdir_fid: &str, cookie: &str, page: usize, size: usize) -> crate::ApiResult<Vec<CloudFile>> {
    let url = format!("{FILE_URL}&pdir_fid={pdir_fid}&page={page}&size={size}");
    let data = execute_parse(|c| get_req(&c, &url, cookie), cookie).await?;
    Ok(parse_personal_files(&data))
}

fn parse_personal_files(data: &Value) -> Vec<CloudFile> {
    let arr = data.get("list").and_then(Value::as_array).cloned().unwrap_or_default();
    arr.iter()
        .map(|item| {
            let fname = {
                let n = j_str(item, "file_name");
                if n.is_empty() { j_str(item, "fname") } else { n }
            };
            let fsize = if item.get("size").is_some() { j_long(item, "size") } else { j_long(item, "fsize") };
            CloudFile {
                fid: j_str(item, "fid"),
                fname,
                fsize,
                isdir: j_bool(item, "dir", false) || j_long(item, "isdir") == 1,
                pdir_fid: j_str(item, "pdir_fid"),
                fid_token: j_str(item, "fid_token"),
                modify_time: j_str(item, "modify_time"),
                source_fid: String::new(),
            }
        })
        .collect()
}

/// 云盘文件列表（网盘页浏览；抓包 /1/clouddrive/file/sort，单页最多 50 项）。
async fn list_cloud_files_page(pdir_fid: &str, cookie: &str, page: usize, size: usize) -> crate::ApiResult<Vec<CloudFile>> {
    let url = format!(
        "{CLOUD_FILE_SORT_URL}&uc_param_str=&pdir_fid={pdir_fid}&_page={page}&_size={size}&_fetch_total=1&_fetch_sub_dirs=0&_sort=file_type:asc,updated_at:desc&fetch_all_file=1&fetch_risk_file_name=1"
    );
    let data = execute_parse(
        |c| {
            c.get(&url)
                .header("Cookie", cookie)
                .header("User-Agent", API_USER_AGENT)
                .header("Origin", "https://pan.quark.cn")
                .header("Referer", "https://pan.quark.cn/")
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
    let mut merged: Vec<(String, CloudFile)> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let merge = |batch: Vec<CloudFile>, merged: &mut Vec<(String, CloudFile)>, seen: &mut std::collections::HashSet<String>| -> usize {
        let mut added = 0;
        for file in batch {
            // fid 理论上非空；异常数据退化为「名字 + 父目录」做键，避免被误去重
            let key = if file.fid.is_empty() {
                format!("{}/{}", file.pdir_fid, file.fname)
            } else {
                file.fid.clone()
            };
            if seen.insert(key.clone()) {
                merged.push((key, file));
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
    Ok(merged.into_iter().map(|(_, f)| f).collect())
}

/// 创建目录（个人网盘），返回新目录 fid。
async fn create_folder(name: &str, parent_fid: &str, cookie: &str) -> crate::ApiResult<String> {
    let body = json!({ "pdir_fid": parent_fid, "file_name": name, "dir_path": "", "dir_init_lock": false }).to_string();
    let data = execute_parse(|c| post_json_req(&c, FILE_URL, cookie, &body), cookie).await?;
    Ok(j_str(&data, "fid"))
}

/// 5. 转存分享文件到个人网盘目录，返回异步任务 id。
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

/// 轮询异步转存任务，直到完成或超时（最多 10 次 × 1s）。
/// 转存后的新 fid 在 data.save_as.save_as_top_fids[0]（download 必须用它）。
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
            // 完成：finished_at > 0 或 status/task_status == 2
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

/// 网盘空间详情（/1/clouddrive/member：total_capacity / use_capacity）。
async fn get_quota(cookie: &str) -> Option<QuotaInfo> {
    let url = "https://drive-pc.quark.cn/1/clouddrive/member?pr=ucpro&fr=pc&fetch_subscribe=true&_ch=home";
    let client = crate::http::api_client().await;
    let resp = get_req(&client, url, cookie).send().await.ok()?;
    let json: Value = serde_json::from_str(&resp.text().await.ok()?).ok()?;
    let data = json.get("data")?;
    Some(QuotaInfo {
        used: j_long(data, "use_capacity"),
        total: j_long(data, "total_capacity"),
        used_in_trash: 0,
    })
}

// ---------------------------------------------------------------------------
// 下载直链
// ---------------------------------------------------------------------------

/// download 接口响应解析（纯函数，可单测；游客/免转存/个人盘共用）。
fn parse_download_response(json: &Value) -> crate::ApiResult<DownloadLink> {
    let array = json.get("data").and_then(Value::as_array).ok_or("响应缺少 data")?;
    if array.is_empty() {
        return Err("未返回下载链接".into());
    }
    let item = array.first().ok_or("未返回下载链接")?;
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

/// 6.1 获取下载直链（个人网盘文件；失败响应无 status 字段时用 code 识别，如 21001 file not found）。
async fn get_download_link(fid: &str, cookie: &str) -> crate::ApiResult<DownloadLink> {
    let body = json!({ "fids": [fid] }).to_string();
    let client = crate::http::api_client().await;
    let resp = post_json_req(&client, DOWNLOAD_URL, cookie, &body).send().await.map_err(|e| e.to_string())?;
    let code = resp.status().as_u16();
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
    let _ = code;
    parse_download_response(&json)
}

/// 免转存取链的服务端错误码 → 中文提示（31001=登录态失效；23018=服务端仍按游客大小限制放行）。
fn no_save_error_message(code: i64, message: &str) -> String {
    match code {
        31001 => "夸克登录态已失效，请到「网盘」页重新登录后再试".into(),
        23018 => "服务端按游客限制拒绝了该文件（夸克约 50MB 上限）".into(),
        _ => {
            if message.is_empty() {
                "获取下载链接失败".into()
            } else {
                message.to_string()
            }
        }
    }
}

/// 游客取链的服务端错误码 → 中文提示（23018=超出游客大小上限、31001=需要登录）。
fn guest_error_message(code: i64, message: &str) -> String {
    match code {
        23018 => "该文件超出游客可获取的大小上限（夸克实测约 50MB），请先登录夸克网盘再下载".into(),
        31001 => "该分享需要登录夸克网盘后才能下载".into(),
        _ => {
            if message.is_empty() {
                "获取下载链接失败".into()
            } else {
                message.to_string()
            }
        }
    }
}

/// download 接口响应的公共校验：status!=200 且 code!=0 时按映射报错。
fn check_download_json(json: &Value, http_code: u16, error_of: fn(i64, &str) -> String) -> crate::ApiResult<()> {
    let code = j_long(json, "code");
    if j_long(json, "status") != 200 && code != 0 {
        return Err(error_of(code, &j_str(json, "message")));
    }
    let _ = http_code;
    Ok(())
}

/// 6.1b 游客分享取链（未登录直链，实测仅约 50MB 以内的小文件可用）。
/// 响应 Set-Cookie 会下发游客态 `__pugs`：它就是后续下载直链要带的 Cookie（缺失则 CDN 412）。
async fn get_guest_share_download_link_api(fid: &str, fid_token: &str, share_id: &str, stoken: &str) -> crate::ApiResult<DownloadLink> {
    let body = json!({
        "fids": [fid],
        "fids_token": [fid_token],
        "pwd_id": share_id,
        "stoken": stoken,
        "speedup_session": "",
        "token": "", // token 是社交转存令牌，游客取不到，官方前端同样 catch 之后传空串
    })
    .to_string();
    let cached = guest_pugs().lock().unwrap_or_else(|e| e.into_inner()).clone();
    let client = crate::http::api_client().await;
    // 游客请求构造：Cookie 为空时干脆不发该头（首次取链手上没有任何令牌）
    let mut req = client
        .post(DOWNLOAD_URL)
        .header("User-Agent", API_USER_AGENT)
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
    let json: Value = serde_json::from_str(&body)
        .map_err(|_| format!("响应解析失败（HTTP {http_code}）"))?;
    check_download_json(&json, http_code, guest_error_message)?;
    let mut link = parse_download_response(&json)?;
    link.guest_cookie = response_pugs.unwrap_or_else(|| guest_pugs().lock().unwrap_or_else(|e| e.into_inner()).clone());
    Ok(link)
}

/// 6.1c 免转存分享取链（登录态）：不转存直接把分享凭证交给 download 接口换直链。
/// 响应 Set-Cookie 的 __puus/__pus 照常合并回会话：直链签名绑定取链时刻的 Cookie。
async fn get_share_download_link_without_save_api(
    fid: &str,
    fid_token: &str,
    share_id: &str,
    stoken: &str,
    cookie: &str,
) -> crate::ApiResult<DownloadLink> {
    let body = json!({
        "fids": [fid],
        "fids_token": [fid_token],
        "pwd_id": share_id,
        "stoken": stoken,
        "speedup_session": "",
        "token": "",
    })
    .to_string();
    let client = crate::http::api_client().await;
    let resp = post_json_req(&client, DOWNLOAD_URL, cookie, &body).send().await.map_err(|e| e.to_string())?;
    let http_code = resp.status().as_u16();
    persist_merged_cookie(cookie, &merge_from_set_cookies(cookie, &set_cookies_of(&resp)));
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if body.is_empty() {
        return Err("获取下载链接失败：响应为空".into());
    }
    let json: Value = serde_json::from_str(&body)
        .map_err(|_| format!("响应解析失败（HTTP {http_code}）"))?;
    check_download_json(&json, http_code, no_save_error_message)?;
    parse_download_response(&json)
}

/// 6.2 删除文件（取链成功后清理临时转存；action_type=2 + filelist + exclude_fids；异步任务，无需轮询）。
async fn delete_file(fid: &str, cookie: &str) -> crate::ApiResult<()> {
    let body = json!({ "action_type": 2, "filelist": [fid], "exclude_fids": [] }).to_string();
    execute_parse(|c| post_json_req(&c, DELETE_URL, cookie, &body), cookie).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 云盘文件管理
// ---------------------------------------------------------------------------

/// 重命名文件（POST file/rename）。
async fn rename_file(fid: &str, new_name: &str, cookie: &str) -> crate::ApiResult<bool> {
    let body = json!({ "fid": fid, "file_name": new_name }).to_string();
    let client = crate::http::api_client().await;
    let resp = post_json_req(&client, RENAME_URL, cookie, &body).send().await.map_err(|e| e.to_string())?;
    let json: Value = serde_json::from_str(&resp.text().await.map_err(|e| e.to_string())?).unwrap_or(Value::Null);
    Ok(j_long(&json, "status") == 200)
}

/// 移动文件（action_type=1 + to_pdir_fid + filelist）；异步任务。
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

/// 创建分享（POST /1/clouddrive/share）：异步任务，先拿 task_id 再轮询直到完成拿 share_id。
/// url_type 1=链接无提取码 2=链接+提取码；expired_type 1=永久 2=一天 3=七天 4=三十天。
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
        "support_error_code": ["41060"],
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
// 冻结签名实现（QuarkResolveRepository）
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
    // 按 fid 去重：服务端截断单页大小（常见为 50）时，不能靠「本页是否满 100」判断结束
    let mut all: Vec<CloudFile> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut page = 1;
    while page <= MAX_PAGES {
        let batch = get_share_files(&session.share_id, &session.stoken, dir_fid, cred, page, PAGE_SIZE).await?;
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
        // 整页没有新条目：已到尽头（或服务端忽略了页码，避免死循环）
        if added == 0 {
            break;
        }
        page += 1;
    }
    Ok(all)
}

/// 转存前置空间校验：空间不足直接抛出，不再走后面的转存与轮询（避免被误报「转存超时」）。
async fn check_space(file: &CloudFile, cookie: &str, skip: bool) -> crate::ApiResult<()> {
    // 批量入口已做过整批预算校验 → 跳过逐项校验，避免同一批多次查配额
    if skip {
        return Ok(());
    }
    let required = (file.fsize > 0).then_some(file.fsize);
    crate::share_link::ensure_enough_space(required, "夸克", get_quota(cookie).await)
}

/// 确保「YunX临时转存」目录存在，返回其 fid；不存在则创建。
async fn ensure_temp_dir(cookie: &str) -> crate::ApiResult<String> {
    let root_files = get_file_list(DEFAULT_PDIR_FID, cookie, 1, 100).await?;
    if let Some(dir) = root_files.iter().find(|f| f.isdir && f.fname == TEMP_DIR_NAME) {
        return Ok(dir.fid.clone());
    }
    let fid = create_folder(TEMP_DIR_NAME, DEFAULT_PDIR_FID, cookie).await?;
    if fid.is_empty() {
        return Err("创建临时目录失败".into());
    }
    Ok(fid)
}

/// 转存到指定目录并轮询拿到新 fid（toPdirFid 由调用方指定）。
async fn transfer_file_to(session: &ShareSession, file: &CloudFile, to_pdir_fid: &str, cookie: &str) -> crate::ApiResult<String> {
    let task_id = save_share_file(
        &session.share_id,
        &session.stoken,
        &file.pdir_fid,
        &file.fid,
        &file.fid_token,
        to_pdir_fid,
        cookie,
    )
    .await?
    .ok_or("转存失败")?;
    poll_task(&task_id, cookie).await.ok_or_else(|| "转存超时，请稍后重试".to_string())
}

/// 先转存到临时目录再取链（取链后待清理目录记入 cleanup_dir_fid）。
///
/// 夸克取直链（修复版，文档《夸克网盘重复获取直链失败修复》方案二）：
/// 1) 每次转存落到「YunX临时转存」下的【唯一子目录 tr_<时间戳>_<随机>】，
///    使夸克 sharepage/save 去重键（to_pdir_fid）每次不同 → 永远生成新 fid；
/// 2) 取链成功后【不立即删】，把临时子目录 fid 通过 cleanup_dir_fid 带回，
///    由下载完成的回调删除，保证下载期间 fid 一直存活。
pub async fn get_share_download_link(
    session: &ShareSession,
    file: &CloudFile,
    cred: &str,
) -> crate::ApiResult<DownloadLink> {
    // 空间校验放在创建临时目录之前：空间不足时直接抛出，不在网盘留下空目录
    check_space(file, cred, false).await?;
    let base_dir = ensure_temp_dir(cred).await?;
    // 唯一临时子目录：to_pdir_fid 每次不同 → 绕开夸克去重
    let sub_dir_name = format!("{TEMP_SUBDIR_PREFIX}{}_{}", nanos(), (rand_float() * 1_000_000f64) as i64);
    let sub_dir_fid = create_folder(&sub_dir_name, &base_dir, cred).await?;
    if sub_dir_fid.is_empty() {
        return Err("创建临时转存目录失败".into());
    }
    let saved_fid = transfer_file_to(session, file, &sub_dir_fid, cred).await?;
    let mut link = get_download_link(&saved_fid, cred).await?;
    // 不在此删除！下载完成后再删整个子目录（含文件）
    link.cleanup_dir_fid = Some(sub_dir_fid);
    Ok(link)
}

fn nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

fn rand_float() -> f64 {
    use rand::Rng;
    rand::rng().random::<f64>()
}

/// 免转存直接换下载直链（默认路径；失败时上层回退 get_share_download_link）。
/// 设置「夸克取链方式=先转存」时直接报错，交由上层走转存路径。
pub async fn get_share_download_link_without_save(
    session: &ShareSession,
    file: &CloudFile,
    cred: &str,
) -> crate::ApiResult<DownloadLink> {
    if !SettingsRepository::new().quark_no_save_download() {
        return Err("夸克取链方式已设为「先转存」，本次不走免转存通道".into());
    }
    get_share_download_link_without_save_api(&file.fid, &file.fid_token, &session.share_id, &session.stoken, cred).await
}

/// 游客直链（携带 `__pugs` 游客 Cookie，缺了 CDN 返回 412）。
pub async fn get_guest_share_download_link(
    session: &ShareSession,
    file: &CloudFile,
) -> crate::ApiResult<DownloadLink> {
    get_guest_share_download_link_api(&file.fid, &file.fid_token, &session.share_id, &session.stoken).await
}

/// 转存到自己云盘目标目录（QuarkResolveRepository.saveToCloud 语义）。
pub async fn save_to_cloud(
    session: &ShareSession,
    file: &CloudFile,
    to_dir_fid: &str,
    cred: &str,
    skip_space_check: bool,
) -> crate::ApiResult<Option<String>> {
    check_space(file, cred, skip_space_check).await?;
    let fid = transfer_file_to(session, file, to_dir_fid, cred).await?;
    Ok(Some(fid))
}

/// 分享转存（对齐 QuarkResolveRepository.transferFile = saveToCloud 委托）。
pub async fn transfer_file(
    session: &ShareSession,
    file: &CloudFile,
    to_dir_fid: &str,
    cred: &str,
    skip_space_check: bool,
) -> crate::ApiResult<Option<String>> {
    save_to_cloud(session, file, to_dir_fid, cred, skip_space_check).await
}

pub async fn cleanup_temp_dir(dir_fid: &str, cred: &str) -> crate::ApiResult<()> {
    // 失败不阻断（下载已完成的清理是尽力而为）
    let _ = delete_file(dir_fid, cred).await;
    Ok(())
}

pub async fn ensure_batch_space(sizes: &[i64], cred: &str) -> crate::ApiResult<()> {
    crate::share_link::ensure_enough_space_for_batch(sizes, "夸克", get_quota(cred).await).map(|_| ())
}

// ---------------------------------------------------------------------------
// 云盘文件操作
// ---------------------------------------------------------------------------

async fn require_cred(cred: &str) -> crate::ApiResult<String> {
    if cred.trim().is_empty() {
        Err("请先登录夸克网盘".into())
    } else {
        Ok(cred.to_string())
    }
}

pub async fn cloud_list(dir_fid: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let cookie = require_cred(&credential().await).await?;
    list_all_cloud_files(dir_fid, &cookie, 50, 200).await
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

pub async fn cloud_move(
    files: &[CloudFile],
    target_fid: &str,
    _target_path: Option<&str>,
) -> crate::ApiResult<()> {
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
    get_download_link(&file.fid, &cookie).await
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
    crate::db::global().quark_primary().map(|a| a.cookie).unwrap_or_default()
}

/// 取链前刷新 `__puus`（直链签名绑定取链时刻的 Cookie）；失败回落现值。
pub async fn fresh_credential() -> String {
    let Some(acc) = crate::db::global().quark_primary() else {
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
            let _ = crate::db::global().quark_upsert(&updated);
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
    let nickname = fetch_nickname(credential).await.unwrap_or_else(|| "夸克用户".into());
    let db = crate::db::global();
    let existing = db.quark_primary();
    let (id, is_primary, remark) = crate::cloud::baidu::resolve_account_slot(existing.as_ref(), new_account, "quark");
    let _ = db.quark_upsert(&QuarkAccount {
        id,
        cookie: credential.to_string(),
        nickname,
        updated_at: now_millis(),
        is_primary,
        remark,
    });
    // 重置刷新计时：新登录的 __puus 是新鲜的，避免立刻触发一次无谓刷新
    *last_refresh_ts().lock().unwrap_or_else(|e| e.into_inner()) = now_millis();
    Ok(true)
}

// ---------------------------------------------------------------------------
// 夸克专属
// ---------------------------------------------------------------------------

/// CDN 节点「优选」（QuarkCdn::fastest）：关闭节点优选——AList 等成熟实现均原样使用
/// 夸克下发的直链；改写 host / 预先 GET 探测会消耗直链额度，且改写 host 可能命中节点
/// 绑定的签名 → 412。如需提速应改用「不消耗直链」的方式，且绝不改写服务端签发的 host。
pub async fn fastest_cdn(url: &str, _cookie: &str) -> String {
    url.to_string()
}

/// 多源备选（C2）：同一分享、其它账号各自免转存取链。返回 (备选凭证, 直链)。
/// 直链绑定账号，同 URL 换 Cookie 不可靠，所以每个账号各自取一条。
pub async fn alt_source_links(
    session: &ShareSession,
    file: &CloudFile,
    main_cred: &str,
) -> crate::ApiResult<Vec<(String, DownloadLink)>> {
    let db = crate::db::global();
    let accounts = db.quark_accounts().unwrap_or_default();
    let mut out = Vec::new();
    for account in accounts {
        if account.cookie.is_empty() || account.cookie == main_cred {
            continue;
        }
        // 主账号沿用时间节流刷新；其他账号按需刷新一次（cookieFor 语义）
        let cookie = if account.is_primary {
            fresh_credential().await
        } else {
            refresh_session(&account.cookie).await.unwrap_or_else(|| account.cookie.clone())
        };
        if let Ok(link) =
            get_share_download_link_without_save_api(&file.fid, &file.fid_token, &session.share_id, &session.stoken, &cookie).await
        {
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
    fn cookie合并与剥离_puus_pus() {
        let original = "a=1; __puus=old; b=2";
        let merged = merge_from_set_cookies(
            original,
            &[
                "__puus=new; Path=/; HttpOnly".into(),
                "ignored=x; Path=/".into(),
                "__pus=p1; Path=/".into(),
            ],
        );
        assert_eq!(merged, "a=1; __puus=new; b=2; __pus=p1");
        // 不相关的 Set-Cookie 不动原串
        assert_eq!(merge_from_set_cookies(original, &["c=3".into()]), original);
        // withoutPuus 去掉 __puus（触发服务端重新下发）
        assert_eq!(without_puus("__puus=x; a=1"), "a=1");
        assert_eq!(without_puus("a=1; __puus=x; b=2"), "a=1; b=2");
        assert_eq!(without_puus(""), "");
    }

    #[test]
    fn 游客令牌提取() {
        let pugs = pugs_from_set_cookies(&[
            "other=1; Path=/".into(),
            "__pugs=token123; Path=/; Max-Age=10800".into(),
        ]);
        assert_eq!(pugs.as_deref(), Some("__pugs=token123"));
        assert_eq!(pugs_from_set_cookies(&["__pugs=; Path=/".into()]), None, "空值不算");
        assert_eq!(pugs_from_set_cookies(&[]), None);
    }

    #[test]
    fn download响应解析() {
        let ok = json!({
            "status": 200,
            "data": [ { "fid": "f1", "file_name": "a.mp4", "download_url": "https://dl/quark", "size": 100 } ]
        });
        let link = parse_download_response(&ok).unwrap();
        assert_eq!(link.fid, "f1");
        assert_eq!(link.filename, "a.mp4");
        assert_eq!(link.download_url, "https://dl/quark");
        assert_eq!(link.size, 100);
        // filename 缺失时回落 filename 字段
        let alt = json!({ "status": 200, "data": [ { "fid": "f", "filename": "b.txt", "download_url": "u", "size": 1 } ] });
        assert_eq!(parse_download_response(&alt).unwrap().filename, "b.txt");
        // data 为空数组 / 缺 data
        assert_eq!(parse_download_response(&json!({ "data": [] })).unwrap_err(), "未返回下载链接");
        assert_eq!(parse_download_response(&json!({})).unwrap_err(), "响应缺少 data");
    }

    #[test]
    fn download错误码映射() {
        assert_eq!(
            guest_error_message(23018, ""),
            "该文件超出游客可获取的大小上限（夸克实测约 50MB），请先登录夸克网盘再下载"
        );
        assert_eq!(guest_error_message(31001, "x"), "该分享需要登录夸克网盘后才能下载");
        assert_eq!(guest_error_message(999, ""), "获取下载链接失败");
        assert_eq!(guest_error_message(999, "服务端消息"), "服务端消息");
        assert_eq!(
            no_save_error_message(31001, ""),
            "夸克登录态已失效，请到「网盘」页重新登录后再试"
        );
        assert_eq!(no_save_error_message(23018, ""), "服务端按游客限制拒绝了该文件（夸克约 50MB 上限）");
        assert_eq!(no_save_error_message(0, "file not found"), "file not found");
        // 校验器：status!=200 且 code!=0 才报错
        assert!(check_download_json(&json!({ "status": 200, "code": 31001 }), 200, guest_error_message).is_ok());
        assert!(check_download_json(&json!({ "status": 200 }), 200, guest_error_message).is_ok());
        let err = check_download_json(&json!({ "status": 429, "code": 31001, "message": "m" }), 429, guest_error_message);
        assert_eq!(err.unwrap_err(), "该分享需要登录夸克网盘后才能下载");
    }

    #[test]
    fn 分享文件列表解析() {
        let data = json!({
            "list": [
                { "fid": "f1", "file_name": "文件.mp4", "size": 2048, "dir": false, "pdir_fid": "0", "share_fid_token": "tok1", "updated_at": "t1" },
                { "fid": "d1", "file_name": "目录", "size": 0, "dir": true, "pdir_fid": "0", "share_fid_token": "tok2", "updated_at": "t2" }
            ]
        });
        let files = parse_share_files(&data);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].fid_token, "tok1");
        assert!(!files[0].isdir);
        assert!(files[1].isdir);
        assert_eq!(files[0].fsize, 2048);
        // list 缺失 → 空列表
        assert!(parse_share_files(&json!({})).is_empty());
    }

    #[test]
    fn 个人盘列表兼容双字段形态() {
        let data = json!({
            "list": [
                { "fid": "a", "file_name": "新形态", "size": 10, "dir": false, "pdir_fid": "0", "fid_token": "t", "modify_time": "m" },
                { "fid": "b", "fname": "旧形态", "fsize": 20, "isdir": 1, "pdir_fid": "0" }
            ]
        });
        let files = parse_personal_files(&data);
        assert_eq!(files[0].fname, "新形态");
        assert_eq!(files[0].fsize, 10);
        assert_eq!(files[1].fname, "旧形态");
        assert_eq!(files[1].fsize, 20);
        assert!(files[1].isdir);
        // 云盘排序列表（updated_at）
        let sort = json!({ "list": [ { "fid": "c", "file_name": "c", "size": 1, "dir": false, "pdir_fid": "0", "updated_at": "u" } ] });
        let files = parse_cloud_sort_files(&sort);
        assert_eq!(files[0].modify_time, "u");
        assert_eq!(files[0].fid_token, "");
    }

    #[test]
    fn cookie有效性判定() {
        assert!(is_valid_cookie("__pus=a; __puus=b"));
        assert!(!is_valid_cookie("__pus=a"));
        assert!(!is_valid_cookie(""));
    }

    #[test]
    fn 分享详情url参数次序对齐抓包() {
        let url = share_detail_url("abc", "st/oken+1=", "0", 2, 50);
        assert!(url.starts_with(SHARE_DETAIL_URL));
        assert!(url.contains("&pwd_id=abc"));
        assert!(url.contains("&stoken=st%2Foken%2B1%3D"));
        assert!(url.contains("&pdir_fid=0"));
        assert!(url.contains("&ver=2&force=0&_page=2&_size=50"));
        assert!(url.contains("&_sort=file_type:asc,file_name:asc"));
    }
}
