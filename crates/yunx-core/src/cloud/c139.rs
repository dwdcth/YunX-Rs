//! 139 云盘（和彩云）（C139Api.kt（AES-CBC + GZIP + MD5）+ C139Constants.kt + C139AccountRepository.kt + C139ResolveRepository.kt 的 Rust 移植）。
//!
//! ⚠️ 本文件签名已冻结（cloud/mod.rs 依赖）；内部实现可自由组织。
//!
//! 登录态：cookie（含账号信息，authorization 可选）。
//! 分享解析（§15，7.13+）：share-kd-njs.yun.139.com
//!   - 列目录 getOutLinkInfoV6（pCaID:"root"/父coID，passwd 提取码）
//!   - 下载 dlFromOutLinkV3（coIDLst.item:[coID] → data.redrUrl OBS 直链，900s）
//! 分享接口请求/响应均经 AES-CBC 加密（§14）：base64(IV(16B) ‖ AES_CBC(KEY, IV, 明文))；
//! mcloud-sign 按「明文 body」计算（§4），加密只是传输包装；mcloud-skey 可省略。

use std::io::Read;

use serde_json::{Value, json};

use crate::db::C139Account;
use crate::security::{aes128_cbc_decrypt, aes128_cbc_encrypt, b64_decode, b64_encode, md5_hex, random_bytes};
use crate::share_link::{CloudFile, DownloadLink, QuotaInfo, ShareSession};

/// 139 PC 桌面 UA（对齐 C139Constants.PC_UA）。
pub const PC_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

/// 分享接口 User-Agent（必须浏览器/WebView UA，不能用 okhttp/4.x）。
pub const SHARE_MOBILE_UA: &str =
    "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.0.0 Mobile Safari/537.36";

/// 分享专用 host（§9/§12）。
pub const SHARE_BASE: &str = "https://share-kd-njs.yun.139.com";

/// 分享列目录（§7/§15 share 类型；7.13+ 请求/响应加密，§14）。
pub const SHARE_LIST_URL: &str =
    "https://share-kd-njs.yun.139.com/yun-share/richlifeApp/devapp/IOutLink/getOutLinkInfoV6";

/// 分享取直链（§8/§15）。
pub const SHARE_LINK_URL: &str =
    "https://share-kd-njs.yun.139.com/yun-share/richlifeApp/devapp/IOutLink/dlFromOutLinkV3";

/// 分享标题信息（getOutLinkGeneral → outLinkGeneral[].lkName）。
pub const SHARE_GENERAL_URL: &str =
    "https://share-kd-njs.yun.139.com/yun-share/richlifeApp/devapp/IOutLink/getOutLinkGeneral";

/// §14 分享接口 AES-CBC 固定密钥（16 字节，所有账号共用）。
pub const SHARE_AES_KEY: &str = "PVGDwmcvfs1uV3d1";

/// 个人网盘管理 host（明文 JSON + Authorization + mcloud-sign）。
pub const CLOUD_BASE: &str = "https://personal-kd-njs.yun.139.com";

/// 列目录（可加 type:"folder" 仅列文件夹）。
pub const FILE_LIST_URL: &str = "https://personal-kd-njs.yun.139.com/hcy/file/list";

/// 重命名。
pub const FILE_UPDATE_URL: &str = "https://personal-kd-njs.yun.139.com/hcy/file/update";

/// 新建目录 / 上传预创建（同一个端点，靠 `type` 区分）。
pub const FILE_CREATE_URL: &str = "https://personal-kd-njs.yun.139.com/hcy/file/create";

/// 移动（异步，返回 taskId）。
pub const BATCH_MOVE_URL: &str = "https://personal-kd-njs.yun.139.com/hcy/file/batchMove";

/// 删除（异步移入回收站，返回 taskId）。
pub const BATCH_TRASH_URL: &str = "https://personal-kd-njs.yun.139.com/hcy/recyclebin/batchTrash";

/// 下载直链（OBS 预签名，900s 有效）。
pub const DOWNLOAD_URL: &str = "https://personal-kd-njs.yun.139.com/hcy/file/getDownloadUrl";

/// 异步任务轮询。
pub const TASK_GET_URL: &str = "https://personal-kd-njs.yun.139.com/hcy/task/get";

/// 创建分享（yun.139.com orchestration，需 Cookie + mcloud-skey + Authorization）。
pub const OUTLINK_CREATE_URL: &str =
    "https://yun.139.com/orchestration/personalCloud-rebuild/outlink/v1.0/getOutLink";

/// 转存：创建任务（share host，AES 加密）。
pub const TRANSFER_CREATE_URL: &str =
    "https://share-kd-njs.yun.139.com/yun-share/richlifeApp/devapp/IBatchOprTask/createOuterLinkBatchOprTask";

/// 转存：查询结果（share host，AES 加密）。
pub const TRANSFER_QUERY_URL: &str =
    "https://share-kd-njs.yun.139.com/yun-share/richlifeApp/devapp/IBatchOprTask/queryBatchOprTaskDetail";

// —— 渠道/上下文头（缺失 → 04000005 认证失败；值来自成功抓包写死）——
pub const YUN_CHANNEL_SOURCE: &str = "10000034";
pub const MCLOUD_VERSION: &str = "7.17.9";
pub const MCLOUD_CLIENT: &str = "10701";
pub const MCLOUD_CHANNEL: &str = "1000101";
pub const YUN_MODULE_TYPE: &str = "100";
pub const M4C_SRC: &str = "10002";
pub const M4C_CALLER: &str = "PC";
pub const X_DEVICEINFO: &str = "||9|7.17.9|chrome|116.0.0.0|2cdaf7ada9e353c70eba99092e177991||windows 10||zh-CN|||";
pub const X_CLIENT_INFO: &str =
    "||9|7.17.9|chrome|116.0.0.0|2cdaf7ada9e353c70eba99092e177991||windows 10||zh-CN|||dW5kZWZpbmVk||";

/// 分享接口必带设备/渠道上下文头（设备头修复文档 §3：缺任一即 9530）。
pub const SHARE_X_DEVICEINFO: &str = "||3|12.27.0|||||chrome 150.0.0.0|360X444|zh-cn|||";
pub const SHARE_X_HUAWEI_CHANNELSRC: &str = "10245500";
pub const SHARE_X_MM_SOURCE: &str = "0002";

// ---------------------------------------------------------------------------
// JSON / 工具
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

/// org.json `optBoolean(key, default)`：仅认布尔（可解析 "true"/"false" 字符串）。
fn j_bool(v: &Value, key: &str, def: bool) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) if s == "true" => true,
        Some(Value::String(s)) if s == "false" => false,
        _ => def,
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

/// §4.1：encodeURIComponent（+→%20，并还原 ! ' ( ) *）。
fn encode_uri_component(s: &str) -> String {
    url_encode(s)
        .replace('+', "%20")
        .replace("%21", "!")
        .replace("%27", "'")
        .replace("%28", "(")
        .replace("%29", ")")
        .replace("%2A", "*")
}

// ---------------------------------------------------------------------------
// mcloud-sign 签名（§4）
// ---------------------------------------------------------------------------

/// §4.2 calSign：body' 单字符升序 → base64 → md5(base64) + md5(ts:rand) → md5 → upper。
/// 注意：签名必须基于与实际发送一致的「明文 JSON」字符串（字段顺序、无空格）。
pub fn cal_sign(body_json: &str, ts: &str, rand: &str) -> String {
    let encoded = encode_uri_component(body_json);
    // encodeURIComponent 输出为纯 ASCII，按字符升序排序即等价于 Kotlin 的 CharArray 排序
    let mut chars: Vec<char> = encoded.chars().collect();
    chars.sort();
    let sorted: String = chars.into_iter().collect();
    let b64 = b64_encode(sorted.as_bytes());
    let res = format!(
        "{}{}",
        md5_hex(b64.as_bytes()),
        md5_hex(format!("{ts}:{rand}").as_bytes())
    );
    md5_hex(res.as_bytes()).to_uppercase()
}

/// 生成 mcloud-sign 头值：`<ts>,<rand>,<sign>`；ts 格式 YYYY-MM-DD HH:MM:SS，rand 16 位字母数字。
pub fn sign_header(body_json: &str) -> String {
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let pool = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let rand: String = (0..16)
        .map(|_| {
            let idx = (crate::db::now_millis() as usize + rand_pos()) % pool.len();
            pool.as_bytes()[idx] as char
        })
        .collect();
    format!("{ts},{rand},{}", cal_sign(body_json, &ts, &rand))
}

/// 每次调用推进的伪随机偏移（避免同一毫秒内 16 个字符全相同）。
fn rand_pos() -> usize {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    // 混入 security::random_bytes 的一个字节，保证跨进程不可预测
    (n.wrapping_mul(2654435761) as usize) ^ (random_bytes(1)[0] as usize)
}

/// 从 authorization（"Basic base64(pc:账号:authToken)"）解码账号。
pub fn account_from_authorization(authorization: &str) -> Option<String> {
    let b64 = authorization.strip_prefix("Basic")?.trim();
    let decoded = String::from_utf8(b64_decode(b64).ok()?).ok()?;
    decoded
        .split(':')
        .nth(1)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

// ---------------------------------------------------------------------------
// §14 分享接口 AES-CBC 加解密（固定密钥 + IV 前置）
// ---------------------------------------------------------------------------

/// 明文 JSON → 加密 base64（随机 IV(16B) 前置）。
fn encrypt_body(plaintext: &str) -> String {
    let iv = random_bytes(16);
    let ct = aes128_cbc_encrypt(SHARE_AES_KEY.as_bytes(), &iv, plaintext.as_bytes()).expect("AES-128 密钥长度固定 16 字节");
    b64_encode(&[iv, ct].concat())
}

/// 加密 base64 → 明文 JSON；解密后若为 gzip（首 2 字节 0x1f 0x8b）先解压（alist YunCrypto 同款）。
fn decrypt_body(b64: &str) -> crate::ApiResult<String> {
    let raw = b64_decode(b64)?;
    if raw.len() < 16 {
        return Err("响应解密失败：密文过短".into());
    }
    let (iv, ct) = raw.split_at(16);
    let mut d = aes128_cbc_decrypt(SHARE_AES_KEY.as_bytes(), iv, ct)?;
    if d.len() > 2 && d[0] == 0x1f && d[1] == 0x8b {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(&d[..])
            .read_to_end(&mut out)
            .map_err(|e| format!("gzip 解压失败: {e}"))?;
        d = out;
    }
    String::from_utf8(d).map_err(|_| "响应解密失败：不是合法 UTF-8".into())
}

// ---------------------------------------------------------------------------
// Cookie 工具（C139Constants）
// ---------------------------------------------------------------------------

/// 关键字段是否齐全（两种形式任一成立即视为有效登录态）：
/// 路径 A：Os_SSo_Sid + RMKEY 同时存在且非空；路径 B：authorization 存在且非空。
pub fn is_valid_cookie(cookie: &str) -> bool {
    if cookie.trim().is_empty() {
        return false;
    }
    let has = |key: &str| {
        cookie.split(';').any(|kv| {
            let kv = kv.trim();
            kv.starts_with(&format!("{key}=")) && kv.len() > key.len() + 1
        })
    };
    // 路径 B：网页版直接给的 authorization
    if has("authorization") {
        return true;
    }
    // 路径 A：fast login 双字段
    has("Os_SSo_Sid") && has("RMKEY")
}

/// 提取 authorization（形如 "Basic cGM6..."）；没有返回 None。
pub fn extract_authorization(cookie: &str) -> Option<String> {
    if cookie.trim().is_empty() {
        return None;
    }
    for kv in cookie.split(';') {
        let kv = kv.trim();
        if let Some(v) = kv.strip_prefix("authorization=") {
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// 从 Cookie 提取完整账号（解析接口用，必须完整手机号）：
/// 优先 ORCHES-I-ACCOUNT-ENCRYPT（base64 解码）→ authorization 解码 → Login_UserNumber。
pub fn extract_account_full(cookie: &str) -> Option<String> {
    if cookie.trim().is_empty() {
        return None;
    }
    // 1) ORCHES-I-ACCOUNT-ENCRYPT：base64 手机号（解码失败继续尝试后续来源）
    for kv in cookie.split(';') {
        let kv = kv.trim();
        if let Some(v) = kv.strip_prefix("ORCHES-I-ACCOUNT-ENCRYPT=") {
            if !v.is_empty() {
                if let Some(decoded) = b64_decode(v).ok().and_then(|b| String::from_utf8(b).ok()) {
                    if !decoded.trim().is_empty() {
                        return Some(decoded);
                    }
                }
            }
        }
    }
    // 2) authorization："Basic base64(pc:账号:authToken)"
    if let Some(auth) = extract_authorization(cookie) {
        if let Some(account) = account_from_authorization(&auth) {
            return Some(account);
        }
    }
    // 3) Login_UserNumber：手机号/账号
    for kv in cookie.split(';') {
        let kv = kv.trim();
        if let Some(v) = kv.strip_prefix("Login_UserNumber=") {
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// 从 Cookie 提取账号昵称（优先脱敏手机号 → base64 手机号 → Login_UserNumber）。
pub fn extract_account(cookie: &str) -> Option<String> {
    if cookie.trim().is_empty() {
        return None;
    }
    // 1) ORCHES-I-ACCOUNT-SIMPLIFY：脱敏手机号，形如 177****8634
    for kv in cookie.split(';') {
        let kv = kv.trim();
        if let Some(v) = kv.strip_prefix("ORCHES-I-ACCOUNT-SIMPLIFY=") {
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    // 2) ORCHES-I-ACCOUNT-ENCRYPT：base64 手机号
    for kv in cookie.split(';') {
        let kv = kv.trim();
        if let Some(v) = kv.strip_prefix("ORCHES-I-ACCOUNT-ENCRYPT=") {
            if !v.is_empty() {
                let decoded = String::from_utf8(b64_decode(v).ok()?).ok();
                return Some(decoded.filter(|d| !d.trim().is_empty()).unwrap_or_else(|| v.to_string()));
            }
        }
    }
    // 3) Login_UserNumber：手机号/账号
    for kv in cookie.split(';') {
        let kv = kv.trim();
        if let Some(v) = kv.strip_prefix("Login_UserNumber=") {
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// 分享解析（§15，7.13+ 加密）
// ---------------------------------------------------------------------------

/// 分享标题：getOutLinkGeneral（匿名，§2.3）→ outLinkGeneral[].lkName；失败返回 None。
pub async fn get_out_link_title(link_id: &str) -> Option<String> {
    let req = json!({ "linkID": link_id, "isPasswd": 1, "account": "" });
    let plain = json!({ "getOutLinkGeneralReq": req }).to_string();
    let resp = share_post_anonymous(SHARE_GENERAL_URL, &plain).await.ok()?;
    parse_out_link_field(&resp, "lkName")
}

/// 分享明文提取码：getOutLinkGeneral（匿名）→ outLinkGeneral[].passwd。
/// 139 会在该接口明文回吐提取码（官方 Web 同样自动填），避免下载因缺密码报 9188。
pub async fn get_out_link_password(link_id: &str) -> Option<String> {
    let req = json!({ "linkID": link_id, "isPasswd": 1, "account": "" });
    let plain = json!({ "getOutLinkGeneralReq": req }).to_string();
    let resp = share_post_anonymous(SHARE_GENERAL_URL, &plain).await.ok()?;
    parse_out_link_field(&resp, "passwd")
}

/// getOutLinkGeneral 响应解析（纯函数）：resultCode/success 校验后取 outLinkGeneral[0][field]。
fn parse_out_link_field(resp: &Value, field: &str) -> Option<String> {
    let code = j_str(resp, "resultCode");
    if !code.is_empty() && code != "0" {
        return None;
    }
    if !j_bool(resp, "success", true) {
        return None;
    }
    let first = resp
        .pointer("/data/getOutLinkGeneralResp/outLinkGeneral")?
        .as_array()?
        .first()?;
    let value = j_str(first, field);
    (!value.is_empty()).then_some(value)
}

/// 分享列目录：getOutLinkInfoV6 —— 官方为「匿名」调用（§9530 修复文档 §2/§3）。
/// ⚠️ 139 把【子文件夹】放在 caLst、【文件】放在 coLst（coType==2 也可能是文件夹），合并返回（文件夹在前）。
pub async fn get_share_files(link_id: &str, pca_id: &str, passwd: &str, begin: i64, end: i64) -> crate::ApiResult<Vec<CloudFile>> {
    let req = json!({
        "account": "",          // 列表端点 account 必须为空串，且本调用不带鉴权头（§3）
        "linkID": link_id,
        "passwd": passwd,
        "caSrt": 1,             // 排序：目录按创建时间
        "coSrt": 1,             // 排序：文件按创建时间
        "srtDr": 0,             // 排序方向：降序
        "bNum": begin,          // 分页起始
        "pCaID": pca_id,
        "eNum": end,            // 分页结束
    });
    let plain = json!({ "getOutLinkInfoReq": req }).to_string();
    let resp = share_post_anonymous(SHARE_LIST_URL, &plain).await?;
    parse_share_files_response(&resp, pca_id)
}

/// getOutLinkInfoV6 响应解析（纯函数，可单测）。
fn parse_share_files_response(resp: &Value, pca_id: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let code = j_str(resp, "resultCode");
    if !code.is_empty() && code != "0" {
        let desc = j_str(resp, "desc");
        return Err(if desc.is_empty() {
            format!("获取文件列表失败（{code}）")
        } else {
            desc
        });
    }
    if !j_bool(resp, "success", true) {
        let desc = j_str(resp, "desc");
        return Err(if desc.is_empty() { "获取文件列表失败".into() } else { desc });
    }
    let Some(data) = resp.get("data") else {
        return Ok(Vec::new());
    };
    let mut result = Vec::new();
    // 1) 子文件夹列表 caLst（曾因被忽略导致含子文件夹的分享显示为空）
    if let Some(ca) = data.get("caLst").and_then(Value::as_array) {
        for item in ca {
            result.push(CloudFile {
                fid: j_str(item, "caID"),
                fname: j_str(item, "caName"),
                fsize: 0,
                isdir: true,
                pdir_fid: pca_id.to_string(),
                fid_token: String::new(),
                modify_time: {
                    let t = j_str(item, "udTime");
                    if t.is_empty() { j_str(item, "ctTime") } else { t }
                },
                source_fid: String::new(),
            });
        }
    }
    // 2) 文件列表 coLst（含 coType==2 的文件夹）
    if let Some(co) = data.get("coLst").and_then(Value::as_array) {
        for item in co {
            let co_type = match item.get("coType") {
                Some(Value::Number(n)) => n.as_i64().unwrap_or(1),
                Some(Value::String(s)) => s.trim().parse().unwrap_or(1),
                _ => 1,
            };
            result.push(CloudFile {
                fid: j_str(item, "coID"),
                fname: j_str(item, "coName"),
                fsize: j_long(item, "coSize"),
                isdir: j_bool(item, "isdir", co_type == 2),
                pdir_fid: pca_id.to_string(),
                fid_token: String::new(),
                modify_time: {
                    let t = j_str(item, "udTime");
                    if t.is_empty() { j_str(item, "ctTime") } else { t }
                },
                source_fid: String::new(),
            });
        }
    }
    Ok(result)
}

/// 分享下载：dlFromOutLinkV3 → data.redrUrl（OBS S3 签名直链，900s 有效）。
pub async fn get_share_download_link_api(
    co_id: &str,
    link_id: &str,
    account: &str,
    authorization: Option<&str>,
) -> crate::ApiResult<Option<DownloadLink>> {
    let req = json!({
        "account": account,
        "linkID": link_id,
        "coIDLst": { "item": [co_id] },
        "commonAccountInfo": { "account": account, "accountType": 1 },
    });
    let plain = json!({ "dlFromOutLinkReqV3": req }).to_string();
    let resp = share_post_encrypted(SHARE_LINK_URL, &plain, authorization).await?;
    let code = j_str(&resp, "resultCode");
    if !code.is_empty() && code != "0" {
        let desc = j_str(&resp, "desc");
        return Err(if desc.is_empty() {
            format!("获取下载链接失败（{code}）")
        } else {
            desc
        });
    }
    if !j_bool(&resp, "success", true) {
        let desc = j_str(&resp, "desc");
        return Err(if desc.is_empty() { "获取下载链接失败".into() } else { desc });
    }
    let Some(data) = resp.get("data") else {
        return Ok(None);
    };
    let url = j_str(data, "redrUrl");
    if url.is_empty() {
        return Ok(None);
    }
    let filename = {
        let f = j_str(data, "fileName");
        if f.is_empty() {
            let c = j_str(data, "coName");
            if c.is_empty() { co_id.to_string() } else { c }
        } else {
            f
        }
    };
    // optLong("coSize", optLong("size"))：coSize 缺失或 null 时回落 size
    let size = match data.get("coSize").filter(|v| !v.is_null()) {
        Some(_) => j_long(data, "coSize"),
        None => j_long(data, "size"),
    };
    Ok(Some(DownloadLink {
        fid: co_id.to_string(),
        filename,
        download_url: url,
        size,
        ..Default::default()
    }))
}

// ---------------------------------------------------------------------------
// 个人网盘管理（§1 明文 JSON + Authorization + mcloud-sign）
// ---------------------------------------------------------------------------

/// 列目录（含翻页游标）；返回 (文件列表, 下一页游标 or None)。
pub async fn list_cloud_files_page(
    parent_file_id: &str,
    cookie: &str,
    page_cursor: Option<&str>,
) -> crate::ApiResult<(Vec<CloudFile>, Option<String>)> {
    let authorization = extract_authorization(cookie).ok_or("登录态缺少 authorization，请重新登录")?;
    // org.json put(k, null) 是省略该键而非写 null（写 null 服务端会按游标缺失整页重发）
    let mut page_info = json!({ "pageSize": 100 });
    if let Some(c) = page_cursor {
        page_info["pageCursor"] = json!(c);
    }
    let req = json!({
        "pageInfo": page_info,
        "orderBy": "updated_at",
        "orderDirection": "DESC",
        "parentFileId": parent_file_id,
        "imageThumbnailStyleList": ["Small", "Large"],
    });
    let resp = cloud_post(FILE_LIST_URL, &req.to_string(), &authorization, None, false).await?;
    check_cloud(&resp, "获取文件列表失败")?;
    let Some(data) = resp.get("data") else {
        return Ok((Vec::new(), None));
    };
    let files = data
        .get("items")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|item| CloudFile {
                    fid: j_str(item, "fileId"),
                    fname: j_str(item, "name"),
                    fsize: j_long(item, "size"),
                    isdir: j_str(item, "type") == "folder",
                    pdir_fid: parent_file_id.to_string(),
                    fid_token: j_str(item, "fileId"),
                    modify_time: j_str(item, "updatedAt"),
                    source_fid: String::new(),
                })
                .collect()
        })
        .unwrap_or_default();
    let next = {
        let n = j_str(data, "nextPageCursor");
        (!n.is_empty()).then_some(n)
    };
    Ok((files, next))
}

/// 新建文件夹（个人盘）：`POST /hcy/file/create`；`fileRenameMode='force_rename'` 重名自动改名。
pub async fn create_dir(parent_file_id: &str, name: &str, cookie: &str) -> crate::ApiResult<String> {
    let authorization = extract_authorization(cookie).ok_or("登录态缺少 authorization，请重新登录")?;
    let req = json!({
        "parentFileId": parent_file_id,
        "name": name,
        "description": "",
        "type": "folder",
        "fileRenameMode": "force_rename",
    });
    let resp = cloud_post(FILE_CREATE_URL, &req.to_string(), &authorization, None, false).await?;
    check_cloud(&resp, "新建文件夹失败")?;
    resp.pointer("/data/fileId")
        .map(|v| j_str_from(v))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "移动云盘未返回文件夹编号".to_string())
}

fn j_str_from(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// 重命名。
pub async fn rename_file(file_id: &str, new_name: &str, cookie: &str) -> crate::ApiResult<()> {
    let authorization = extract_authorization(cookie).ok_or("登录态缺少 authorization，请重新登录")?;
    let req = json!({ "fileId": file_id, "name": new_name, "description": "" });
    let resp = cloud_post(FILE_UPDATE_URL, &req.to_string(), &authorization, None, false).await?;
    check_cloud(&resp, "重命名失败")
}

/// 移动（异步），返回 taskId。
pub async fn move_files(file_ids: &[String], to_parent_file_id: &str, cookie: &str) -> crate::ApiResult<Option<String>> {
    let authorization = extract_authorization(cookie).ok_or("登录态缺少 authorization，请重新登录")?;
    let req = json!({ "fileIds": file_ids, "toParentFileId": to_parent_file_id });
    let resp = cloud_post(BATCH_MOVE_URL, &req.to_string(), &authorization, None, false).await?;
    check_cloud(&resp, "移动失败")?;
    Ok(resp.pointer("/data/taskId").map(j_str_from).filter(|s| !s.is_empty()))
}

/// 删除（异步，移入回收站），返回 taskId。
pub async fn delete_files(file_ids: &[String], cookie: &str) -> crate::ApiResult<Option<String>> {
    let authorization = extract_authorization(cookie).ok_or("登录态缺少 authorization，请重新登录")?;
    let req = json!({ "fileIds": file_ids });
    let resp = cloud_post(BATCH_TRASH_URL, &req.to_string(), &authorization, None, false).await?;
    check_cloud(&resp, "删除失败")?;
    Ok(resp.pointer("/data/taskId").map(j_str_from).filter(|s| !s.is_empty()))
}

/// 下载直链（OBS 预签名，900s 有效）。
pub async fn get_download_url(file_id: &str, cookie: &str) -> crate::ApiResult<Option<DownloadLink>> {
    let authorization = extract_authorization(cookie).ok_or("登录态缺少 authorization，请重新登录")?;
    let req = json!({ "fileId": file_id });
    let resp = cloud_post(DOWNLOAD_URL, &req.to_string(), &authorization, None, false).await?;
    check_cloud(&resp, "获取下载链接失败")?;
    let Some(data) = resp.get("data") else {
        return Ok(None);
    };
    let url = j_str(data, "url");
    if url.is_empty() {
        return Ok(None);
    }
    Ok(Some(DownloadLink {
        fid: file_id.to_string(),
        // getDownloadUrl 响应不含 name（§4.6 仅 url/expiration/size）；文件名由调用方用列表 name 填充
        filename: j_str(data, "name"),
        download_url: url,
        size: j_long(data, "size"),
        ..Default::default()
    }))
}

/// 创建分享（getOutLink，需 Cookie + mcloud-skey；提取码系统自动生成）。
/// period 为有效期天数：None=永久（不传 period 字段）、1/7/30=天数（非 UI 中性码）。
pub async fn create_share(
    co_id_lst: &[String],
    ca_id_lst: &[String],
    period: Option<i32>,
    dedicated_name: &str,
    cookie: &str,
) -> crate::ApiResult<String> {
    let authorization = extract_authorization(cookie).ok_or("登录态缺少 authorization，请重新登录")?;
    let account = account_from_authorization(&authorization).ok_or("无法从登录态解析账号，请重新登录")?;
    let mut get_out_link_req = json!({
        "subLinkType": 0,
        "encrypt": 1,
        "coIDLst": co_id_lst,
        "caIDLst": ca_id_lst,
        "pubType": 1,
        "dedicatedName": dedicated_name,
        "periodUnit": 1,
        "viewerLst": [],
        "extInfo": { "isWatermark": 0, "shareChannel": "3001" },
        "commonAccountInfo": { "account": account, "accountType": 1 },
    });
    if let Some(days) = period {
        get_out_link_req["period"] = json!(days);
    }
    let plain = json!({ "getOutLinkReq": get_out_link_req }).to_string();
    let resp = cloud_post(OUTLINK_CREATE_URL, &plain, &authorization, Some(cookie), true).await?;
    // 分享接口成功码为 "0"
    if !j_bool(&resp, "success", true) || j_str(&resp, "code") != "0" {
        let msg = j_str(&resp, "message");
        return Err(if msg.is_empty() { "创建分享失败".into() } else { msg });
    }
    let link_url = resp
        .pointer("/data/getOutLinkRes/getOutLinkResSet/0")
        .map(|set| j_str(set, "linkUrl"))
        .unwrap_or_default();
    if link_url.is_empty() {
        return Err("创建分享失败：未返回链接".into());
    }
    Ok(link_url)
}

/// 网盘空间详情（user-njs.yun.139.com：diskSize/freeDiskSize，单位 MB；需 Cookie+mcloud-skey）。
pub async fn get_quota(cookie: &str) -> Option<QuotaInfo> {
    let authorization = extract_authorization(cookie)?;
    let account = account_from_authorization(&authorization)?;
    let req = json!({
        "userDomainId": "",
        "commonAccountInfo": { "account": account, "accountType": 1 },
    });
    let resp = cloud_post(
        "https://user-njs.yun.139.com/user/disk/quota/detail",
        &req.to_string(),
        &authorization,
        Some(cookie),
        true,
    )
    .await
    .ok()?;
    check_cloud(&resp, "获取空间详情失败").ok()?;
    let data = resp.get("data")?;
    let total = j_long(data, "diskSize") * 1024 * 1024;
    let used = data
        .pointer("/quotaList/0")
        .map(|q| j_long(q, "usedSize") * 1024 * 1024)
        .unwrap_or(total - j_long(data, "freeDiskSize") * 1024 * 1024);
    Some(QuotaInfo { used, total, used_in_trash: 0 })
}

// ---------------------------------------------------------------------------
// 转存（分享导入，share host AES 加密）
// ---------------------------------------------------------------------------

/// 创建转存任务，返回 taskID（含 sk* 前缀）。
pub async fn create_transfer_task(
    co_id_lst: &[String],
    catalog_id_lst: &[String],
    to_folder_id: &str,
    link_id: &str,
    account: &str,
    authorization: Option<&str>,
) -> crate::ApiResult<Option<String>> {
    let content_info_list: Vec<String> = co_id_lst.iter().map(|id| format!("/{id}")).collect();
    let req = json!({
        "createOuterLinkBatchOprTaskReq": {
            "msisdn": account,
            "ownerAccount": "",
            "taskType": 1,
            "taskInfo": {
                "contentInfoList": content_info_list,
                "catalogInfoList": catalog_id_lst,
                "newCatalogID": to_folder_id,
                "linkID": link_id,
                "newCatalogName": "手机图片",
                "needPassword": true,
            },
            "linkID": link_id,
            "needPassword": true,
        },
        "commonAccountInfo": { "account": account, "accountType": 1 },
    });
    let resp = share_post_encrypted(TRANSFER_CREATE_URL, &req.to_string(), authorization).await?;
    let code = {
        let c = j_str(&resp, "resultCode");
        if c.is_empty() { j_str(&resp, "code") } else { c }
    };
    if !code.is_empty() && code != "0" {
        let desc = j_str(&resp, "desc");
        return Err(if desc.is_empty() {
            format!("创建转存任务失败（{code}）")
        } else {
            desc
        });
    }
    Ok(resp.pointer("/data/taskID").map(j_str_from).filter(|s| !s.is_empty()))
}

/// 查询转存结果：(是否完成, 分享文件id → 转存后新id 映射)。
pub async fn query_transfer_task(
    task_id: &str,
    account: &str,
    authorization: Option<&str>,
) -> crate::ApiResult<(bool, std::collections::HashMap<String, String>)> {
    let req = json!({
        "queryBatchOprTaskDetailReq": {
            "taskID": task_id,
            "msisdn": account,
            "commonAccountInfo": { "account": account, "accountType": 1 },
        },
    });
    let resp = share_post_encrypted(TRANSFER_QUERY_URL, &req.to_string(), authorization).await?;
    let code = {
        let c = j_str(&resp, "resultCode");
        if c.is_empty() { j_str(&resp, "code") } else { c }
    };
    if !code.is_empty() && code != "0" {
        let desc = j_str(&resp, "desc");
        return Err(if desc.is_empty() {
            format!("查询转存结果失败（{code}）")
        } else {
            desc
        });
    }
    let Some(data) = resp.get("data") else {
        return Ok((false, std::collections::HashMap::new()));
    };
    let task = data.get("batchOprTask");
    let progress = task.map(|t| j_long(t, "progress")).unwrap_or(0);
    let task_status = task.map(|t| j_long(t, "taskStatus")).unwrap_or(0);
    let done = progress >= 100 && task_status == 2;
    let mut mapping = std::collections::HashMap::new();
    if let Some(arr) = data.pointer("/contentList/idRspInfo").and_then(Value::as_array) {
        for item in arr {
            if j_str(item, "reason") == "0000" {
                mapping.insert(j_str(item, "srcId"), j_str(item, "rstId"));
            }
        }
    }
    Ok((done, mapping))
}

// ---------------------------------------------------------------------------
// 请求构造与响应解析
// ---------------------------------------------------------------------------

/// 个人网盘管理专用 POST（§1：明文 JSON，Authorization + mcloud-sign 按明文算；
/// 可选 Cookie + mcloud-skey（创建分享 getOutLink 必需））。
/// APISIX 网关鉴权层强制要求全套 x-yun-* / mcloud-* 渠道头（缺失 → 04000005 认证失败）。
async fn cloud_post(
    url: &str,
    plain_body: &str,
    authorization: &str,
    cookie: Option<&str>,
    need_skey: bool,
) -> crate::ApiResult<Value> {
    let client = crate::http::api_client().await;
    let mut req = post_common_with(&client, url, plain_body, PC_UA);
    req = req
        // —— 鉴权 ——
        .header("Authorization", authorization)
        .header("mcloud-sign", sign_header(plain_body))
        // —— 渠道/上下文头（值来自成功抓包写死）——
        .header("x-yun-channel-source", YUN_CHANNEL_SOURCE)
        .header("x-yun-app-channel", YUN_CHANNEL_SOURCE)
        .header("x-huawei-channelSrc", YUN_CHANNEL_SOURCE)
        .header("mcloud-version", MCLOUD_VERSION)
        .header("mcloud-client", MCLOUD_CLIENT)
        .header("mcloud-channel", MCLOUD_CHANNEL)
        .header("mcloud-route", "001")
        .header("x-yun-module-type", YUN_MODULE_TYPE)
        .header("x-yun-api-version", "v1")
        .header("x-yun-svc-type", "1")
        .header("x-SvcType", "1")
        .header("caller", "web")
        .header("x-inner-ntwk", "2")
        .header("CMS-DEVICE", "default")
        .header("x-m4c-src", M4C_SRC)
        .header("x-m4c-caller", M4C_CALLER)
        .header("X-Deviceinfo", X_DEVICEINFO)
        .header("x-yun-client-info", X_CLIENT_INFO)
        .header("INNER-HCY-ROUTER-HTTPS", "1")
        .header("Sec-Fetch-Site", "same-site")
        .header("Sec-Fetch-Mode", "cors")
        .header("Sec-Fetch-Dest", "empty")
        .header("X-Requested-With", "mark.via");
    if let Some(cookie) = cookie {
        req = req.header("Cookie", cookie);
        if need_skey {
            let skey = cookie
                .split(';')
                .map(str::trim)
                .find_map(|kv| kv.strip_prefix("skey="));
            if let Some(skey) = skey.filter(|s| !s.is_empty()) {
                req = req.header("mcloud-skey", skey);
            }
        }
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if body.is_empty() {
        return Err("请求失败：响应为空".into());
    }
    serde_json::from_str(&body).map_err(|_| "响应解析失败".into()) // 管理接口明文响应
}

/// 匿名 POST（列表端点 getOutLinkInfoV6 专用，§9530 修复文档 §3/§5）：
/// 不带 Authorization、不带 mcloud-sign、不带 mcloud-* 头；body 仍加密；
/// 必须带 hcy-cool-flag: 1（139 网关选择解密方案的开关，缺它业务层拿不到明文 → 9530）。
async fn share_post_anonymous(url: &str, plain_body: &str) -> crate::ApiResult<Value> {
    let encrypted = encrypt_body(plain_body);
    let client = crate::http::api_client().await;
    let req = post_common_with(&client, url, &encrypted, SHARE_MOBILE_UA)
        .header("hcy-cool-flag", "1")
        .header("x-deviceinfo", SHARE_X_DEVICEINFO)
        .header("x-huawei-channelsrc", SHARE_X_HUAWEI_CHANNELSRC)
        .header("x-mm-source", SHARE_X_MM_SOURCE);
    share_send_and_decrypt(req).await
}

/// 分享专用 POST（§14/§15）：body 加密发送，mcloud-sign 按明文算，必须带 hcy-cool-flag: 1。
async fn share_post_encrypted(url: &str, plain_body: &str, authorization: Option<&str>) -> crate::ApiResult<Value> {
    let encrypted = encrypt_body(plain_body);
    let client = crate::http::api_client().await;
    let mut req = post_common_with(&client, url, &encrypted, SHARE_MOBILE_UA)
        .header("hcy-cool-flag", "1")
        .header("x-deviceinfo", SHARE_X_DEVICEINFO)
        .header("x-huawei-channelsrc", SHARE_X_HUAWEI_CHANNELSRC)
        .header("x-mm-source", SHARE_X_MM_SOURCE)
        .header("mcloud-sign", sign_header(plain_body));
    if let Some(auth) = authorization.filter(|a| !a.trim().is_empty()) {
        req = req.header("Authorization", auth);
    }
    share_send_and_decrypt(req).await
}

/// POST 公共头（Content-Type / UA / Origin / Referer / Accept）。
fn post_common_with(client: &reqwest::Client, url: &str, body: &str, ua: &str) -> reqwest::RequestBuilder {
    client
        .post(url)
        .header("Content-Type", "application/json;charset=UTF-8")
        .header("User-Agent", ua)
        .header("Origin", "https://yun.139.com")
        .header("Referer", "https://yun.139.com/")
        .header("Accept", "application/json, text/plain, */*")
        .body(body.to_string())
}

async fn share_send_and_decrypt(req: reqwest::RequestBuilder) -> crate::ApiResult<Value> {
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if body.is_empty() {
        return Err("请求失败：响应为空".into());
    }
    // 响应体应为加密 base64（§14）；网关透传明文时兜底
    match decrypt_body(&body) {
        Ok(plain) => serde_json::from_str(&plain).map_err(|_| "响应解析失败".into()),
        Err(_) => serde_json::from_str(&body).map_err(|_| "响应解析失败".into()),
    }
}

/// 管理接口成功判定：success==true 且 code ∈ {"0000","0"}。
fn check_cloud(json: &Value, fallback: &str) -> crate::ApiResult<()> {
    let code = j_str(json, "code");
    if j_bool(json, "success", true) && (code == "0000" || code == "0") {
        return Ok(());
    }
    let msg = j_str(json, "message");
    let msg = if msg.is_empty() { fallback.to_string() } else { msg };
    Err(format!("{msg}（code={code}）"))
}

/// 根目录约定：mod 层传 "" 时映射为 "/"（列目录/移动/建目录共用）。
fn map_root(dir: &str) -> String {
    if dir.trim().is_empty() || dir == "/" { "/".to_string() } else { dir.to_string() }
}

// ---------------------------------------------------------------------------
// 冻结签名实现
// ---------------------------------------------------------------------------

/// 当前登录 Cookie；空串 = 游客。
pub async fn credential() -> String {
    crate::db::global().c139_primary().map(|a| a.cookie).unwrap_or_default()
}

async fn require_cred(cred: &str) -> crate::ApiResult<String> {
    if cred.trim().is_empty() {
        Err("请先登录 139 云盘".into())
    } else {
        Ok(cred.to_string())
    }
}

/// 账号槽位（MultiAccountEntity.resolveAccountSlot 同一套规则，C139Account 形态）：
/// 无账号 ⇒ 平台常量主键并设主账号；「添加账号」⇒ 新主键非主账号；日常重登 ⇒ 覆盖主账号行。
fn resolve_c139_slot(existing: Option<&C139Account>, new_account: bool) -> (String, bool, String) {
    match existing {
        None => ("c139".to_string(), true, String::new()),
        Some(_) if new_account => (format!("c139-{}", crate::cloud::baidu::ts36()), false, String::new()),
        Some(acc) => (acc.id.clone(), acc.is_primary, acc.remark.clone()),
    }
}

pub async fn create_session(url: &str, pwd: Option<&str>, _cred: &str) -> crate::ApiResult<ShareSession> {
    let parsed = crate::share_link::parse_share(url).ok_or("无法识别分享链接")?;
    // 游客模式：139 的列表端点（getOutLinkInfoV6）本身就是匿名调用，空 cookie 也能列出目录。
    // 139 分享无 token：shareId 即 linkID，stoken 暂存提取码
    // 密码优先级：用户手输 > 139 getOutLinkGeneral 明文回吐的 passwd（避免下载因缺密码报 9188）
    let leaked_pwd = get_out_link_password(&parsed.share_id).await;
    let passwd = pwd
        .filter(|p| !p.trim().is_empty())
        .or(parsed.pwd.as_deref().filter(|p| !p.trim().is_empty()))
        .or(leaked_pwd.as_deref().filter(|p| !p.trim().is_empty()))
        .unwrap_or_default()
        .to_string();
    // 标题从 getOutLinkGeneral 拿（失败回退短链 ID）
    let title = get_out_link_title(&parsed.share_id)
        .await
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| parsed.share_id.clone());
    Ok(ShareSession {
        share_id: parsed.share_id,
        stoken: passwd,
        title,
    })
}

pub async fn list_files(session: &ShareSession, dir_fid: &str, _cred: &str) -> crate::ApiResult<Vec<CloudFile>> {
    // pCaID 根目录必须传 "root"（§16.2：空串会报 pCaID不能为空），子目录传父 caID / coID
    let pca_id = if dir_fid == "0" || dir_fid.trim().is_empty() { "root".to_string() } else { dir_fid.to_string() };
    // passwd = 分享提取码（createSession 时存入 stoken；无则空串）
    let mut all = Vec::new();
    let mut begin: i64 = 1;
    loop {
        let batch = get_share_files(&session.share_id, &pca_id, &session.stoken, begin, begin + 199).await?;
        let count = batch.len();
        all.extend(batch);
        begin += 200;
        if count != 200 || begin > 20_000 {
            break;
        }
    }
    Ok(all)
}

pub async fn get_share_download_link(session: &ShareSession, file: &CloudFile, cred: &str) -> crate::ApiResult<DownloadLink> {
    let cookie = require_cred(cred).await?;
    let account = extract_account_full(&cookie).ok_or("登录态缺少账号信息，请重新登录")?;
    let authorization = extract_authorization(&cookie);
    let link = get_share_download_link_api(&file.fid, &session.share_id, &account, authorization.as_deref())
        .await?
        .ok_or("获取下载链接失败")?;
    // 文件名用列表里的 coName（dlFromOutLinkV3 响应不含文件名，否则会 fallback 成 coID 乱码）
    let mut link = link;
    if !file.fname.trim().is_empty() {
        link.filename = file.fname.clone();
    }
    Ok(link)
}

/// 139 分享本来就不转存直接取链，免转存通道与常规通道一致（接口默认实现语义）。
pub async fn get_share_download_link_without_save(session: &ShareSession, file: &CloudFile, cred: &str) -> crate::ApiResult<DownloadLink> {
    get_share_download_link(session, file, cred).await
}

pub async fn get_guest_share_download_link(_session: &ShareSession, _file: &CloudFile) -> crate::ApiResult<DownloadLink> {
    Err("该平台未登录时无法下载，请先登录 139 云盘".into())
}

pub async fn transfer_file(
    session: &ShareSession,
    file: &CloudFile,
    to_dir_fid: &str,
    cred: &str,
    skip_space_check: bool,
) -> crate::ApiResult<Option<String>> {
    let cookie = require_cred(cred).await?;
    let account = extract_account_full(&cookie).ok_or("登录态缺少账号信息，请重新登录")?;
    let authorization = extract_authorization(&cookie);
    // 139 转存：创建批量任务（AES 加密接口）→ 轮询查询结果 → 返回转存后新 fileId
    if !skip_space_check {
        let required = (file.fsize > 0).then_some(file.fsize);
        crate::share_link::ensure_enough_space(required, "139", get_quota(&cookie).await)?;
    }
    // isdir 分流（对齐 Kotlin contentInfoList/catalogInfoList 双列表）：目录放 catalogIDLst
    let (co_ids, catalog_ids): (Vec<String>, Vec<String>) = if file.isdir {
        (Vec::new(), vec![file.fid.clone()])
    } else {
        (vec![file.fid.clone()], Vec::new())
    };
    let task_id = create_transfer_task(
        &co_ids,
        &catalog_ids,
        &map_root(to_dir_fid),
        &session.share_id,
        &account,
        authorization.as_deref(),
    )
    .await?
    .ok_or("创建转存任务失败")?;
    let mut new_id: Option<String> = None;
    for _ in 0..30 {
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        let (done, mapping) = query_transfer_task(&task_id, &account, authorization.as_deref()).await?;
        if done {
            new_id = mapping.get(&file.fid).cloned();
            break;
        }
    }
    new_id.map(Some).ok_or_else(|| "转存超时或失败".to_string())
}

pub async fn cleanup_temp_dir(_dir_fid: &str, _cred: &str) -> crate::ApiResult<()> {
    Ok(())
}

pub async fn ensure_batch_space(sizes: &[i64], cred: &str) -> crate::ApiResult<()> {
    crate::share_link::ensure_enough_space_for_batch(sizes, "139", get_quota(cred).await).map(|_| ())
}

pub async fn cloud_list(dir_fid: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let cookie = require_cred(&credential().await).await?;
    let parent = map_root(dir_fid);
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let (files, next) = list_cloud_files_page(&parent, &cookie, cursor.as_deref()).await?;
        all.extend(files);
        cursor = next;
        if cursor.is_none() {
            break;
        }
    }
    Ok(all)
}

pub async fn cloud_mkdir(dir_fid: &str, name: &str) -> crate::ApiResult<()> {
    let cookie = require_cred(&credential().await).await?;
    create_dir(&map_root(dir_fid), name, &cookie).await?;
    Ok(())
}

pub async fn cloud_rename(file: &CloudFile, new_name: &str) -> crate::ApiResult<()> {
    let cookie = require_cred(&credential().await).await?;
    rename_file(&file.fid, new_name, &cookie).await
}

pub async fn cloud_move(files: &[CloudFile], target_fid: &str, _target_path: Option<&str>) -> crate::ApiResult<()> {
    let cookie = require_cred(&credential().await).await?;
    let fids: Vec<String> = files.iter().map(|f| f.fid.clone()).collect();
    move_files(&fids, &map_root(target_fid), &cookie).await?;
    Ok(())
}

pub async fn cloud_delete(files: &[CloudFile]) -> crate::ApiResult<()> {
    let cookie = require_cred(&credential().await).await?;
    let fids: Vec<String> = files.iter().map(|f| f.fid.clone()).collect();
    delete_files(&fids, &cookie).await?;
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
    let cookie = require_cred(&credential().await).await?;
    get_download_url(&file.fid, &cookie)
        .await?
        .ok_or_else(|| "获取下载链接失败".to_string())
}

pub async fn cloud_create_share(fids: &[String], title: &str, _passcode: &str, expired_type: i32) -> crate::ApiResult<String> {
    let cookie = require_cred(&credential().await).await?;
    let period = crate::share_link::share_expire::days_or_null(expired_type)?;
    let dedicated_name = {
        let t = title.trim();
        if t.is_empty() { "分享文件".to_string() } else { t.to_string() }
    };
    create_share(fids, &[], period, &dedicated_name, &cookie).await
}

pub async fn login_cookie(credential: &str, new_account: bool) -> crate::ApiResult<bool> {
    if !is_valid_cookie(credential) {
        return Ok(false);
    }
    let nickname = extract_account(credential).unwrap_or_else(|| "139用户".into());
    let authorization = extract_authorization(credential).unwrap_or_default();
    let db = crate::db::global();
    let existing = db.c139_primary();
    let (id, is_primary, remark) = resolve_c139_slot(existing.as_ref(), new_account);
    let _ = db.c139_upsert(&C139Account {
        id,
        cookie: credential.to_string(),
        nickname,
        authorization,
        updated_at: crate::db::now_millis(),
        is_primary,
        remark,
    });
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 已知向量（与 Kotlin cal_sign 公式对拍）：固定 ts/rand 下的签名。
    #[test]
    fn cal_sign已知向量() {
        let ts = "2026-01-02 03:04:05";
        let rand = "abcdef0123456789";
        assert_eq!(
            cal_sign(r#"{"getOutLinkInfoReq":{"account":"","linkID":"abc","passwd":""}}"#, ts, rand),
            "1E348A8D6C6D259A5DD52CA077D93492"
        );
        assert_eq!(cal_sign("{}", ts, rand), "CB3D3ADE886466A5C8DECCE827F8EE08");
        // 签名随 ts / rand / body 变化
        assert_ne!(cal_sign("{}", "2026-01-02 03:04:06", rand), cal_sign("{}", ts, rand));
        assert_ne!(cal_sign("{\"a\":1}", ts, rand), cal_sign("{}", ts, rand));
        // 恒为 32 位大写十六进制
        let s = cal_sign(r#"{"x":"中文也参与排序"}"#, ts, rand);
        assert_eq!(s.len(), 32);
        assert!(s.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()));
    }

    #[test]
    fn aes_cbc加解密roundtrip含gzip() {
        let plain = r#"{"getOutLinkInfoReq":{"account":"","linkID":"abc"}}"#;
        let enc = encrypt_body(plain);
        assert_eq!(decrypt_body(&enc).unwrap(), plain);
        // 解密后为 gzip 的路径：手动构造 IV+AES(gzip(json))
        let json = r#"{"data":{"caLst":[]}}"#;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        use std::io::Write;
        gz.write_all(json.as_bytes()).unwrap();
        let gzipped = gz.finish().unwrap();
        assert_eq!(&gzipped[..2], &[0x1f, 0x8b]); // gzip 魔数
        let iv = random_bytes(16);
        let ct = aes128_cbc_encrypt(SHARE_AES_KEY.as_bytes(), &iv, &gzipped).unwrap();
        let wrapped = b64_encode(&[iv, ct].concat());
        assert_eq!(decrypt_body(&wrapped).unwrap(), json);
        // 密文过短报错
        assert!(decrypt_body("AAAA").is_err());
    }

    #[test]
    fn cookie工具() {
        let cookie = "Os_SSo_Sid=x; RMKEY=y; authorization=Basic cGM6MTM5MDAwMDAwMDA6dG9rZW4=; other=1";
        assert!(is_valid_cookie(cookie));
        assert!(is_valid_cookie("Os_SSo_Sid=x; RMKEY=y"));
        assert!(!is_valid_cookie("Os_SSo_Sid=x"));
        assert!(!is_valid_cookie(""));
        // authorization = base64("pc:13900000000:tokenen") → 账号 13900000000
        assert_eq!(extract_authorization(cookie).as_deref(), Some("Basic cGM6MTM5MDAwMDAwMDA6dG9rZW4="));
        assert_eq!(account_from_authorization(&extract_authorization(cookie).unwrap()).as_deref(), Some("13900000000"));
        assert_eq!(
            extract_account_full(cookie).as_deref(),
            Some("13900000000"),
            "authorization 解码优先于 Login_UserNumber"
        );
        // ORCHES-I-ACCOUNT-ENCRYPT（base64 手机号）优先
        let b64_phone = b64_encode("13800138000".as_bytes());
        let cookie2 = format!("ORCHES-I-ACCOUNT-ENCRYPT={b64_phone}; Login_UserNumber=10086");
        assert_eq!(extract_account_full(&cookie2).as_deref(), Some("13800138000"));
        // 兜底 Login_UserNumber
        assert_eq!(extract_account_full("Login_UserNumber=10086").as_deref(), Some("10086"));
        assert_eq!(extract_account_full("").is_none(), true);
        // 昵称：脱敏手机号优先
        assert_eq!(
            extract_account("ORCHES-I-ACCOUNT-SIMPLIFY=177****8634; Login_UserNumber=10086").as_deref(),
            Some("177****8634")
        );
    }

    #[test]
    fn 分享列目录响应解析_ca_lst与co_lst合并() {
        let resp = json!({
            "resultCode": "0",
            "success": true,
            "data": {
                "caLst": [
                    { "caID": "ca1", "caName": "文件夹A", "udTime": "2026-01-01 00:00:00" },
                    { "caID": "ca2", "caName": "文件夹B", "ctTime": "2025-12-01 00:00:00" }
                ],
                "coLst": [
                    { "coID": "co1", "coName": "文件1", "coSize": 1024, "coType": 1 },
                    { "coID": "co2", "coName": "文件夹C", "coSize": 0, "coType": 2 },
                    { "coID": "co3", "coName": "显式目录", "coSize": 0, "isdir": true, "coType": 1 }
                ]
            }
        });
        let files = parse_share_files_response(&resp, "root").unwrap();
        assert_eq!(files.len(), 5);
        // 文件夹在前（caLst），文件在后（coLst）
        assert!(files.iter().take(3).all(|f| f.isdir) || (files[0].isdir && files[1].isdir));
        assert_eq!(files[0].fid, "ca1");
        assert_eq!(files[0].fname, "文件夹A");
        assert_eq!(files[0].pdir_fid, "root");
        assert_eq!(files[0].modify_time, "2026-01-01 00:00:00");
        assert_eq!(files[1].modify_time, "2025-12-01 00:00:00", "udTime 缺失时回落 ctTime");
        // coLst：coType==2 也是文件夹；isdir 字段优先于 coType
        assert!(!files[2].isdir);
        assert_eq!(files[2].fsize, 1024);
        assert!(files[3].isdir);
        assert!(files[4].isdir);
        // 空目录
        let empty = json!({ "resultCode": "0", "success": true, "data": {} });
        assert!(parse_share_files_response(&empty, "root").unwrap().is_empty());
        // 无 data 也视为空目录
        let no_data = json!({ "resultCode": "0", "success": true });
        assert!(parse_share_files_response(&no_data, "root").unwrap().is_empty());
        // resultCode 非 0 → 透传 desc
        let err = json!({ "resultCode": "9188", "desc": "提取码错误" });
        assert_eq!(parse_share_files_response(&err, "root").unwrap_err(), "提取码错误");
        let err_no_desc = json!({ "resultCode": "9530" });
        assert_eq!(parse_share_files_response(&err_no_desc, "root").unwrap_err(), "获取文件列表失败（9530）");
        // success=false
        let err2 = json!({ "resultCode": "0", "success": false, "desc": "失败" });
        assert_eq!(parse_share_files_response(&err2, "root").unwrap_err(), "失败");
    }

    #[test]
    fn get_out_link_general解析() {
        let resp = json!({
            "resultCode": "0",
            "success": true,
            "data": { "getOutLinkGeneralResp": { "outLinkGeneral": [ { "lkName": "标题", "passwd": "1a2b" } ] } }
        });
        assert_eq!(parse_out_link_field(&resp, "lkName").as_deref(), Some("标题"));
        assert_eq!(parse_out_link_field(&resp, "passwd").as_deref(), Some("1a2b"));
        // resultCode 非 0 / 无数据 / 空字段
        assert_eq!(parse_out_link_field(&json!({ "resultCode": "1" }), "lkName"), None);
        assert_eq!(parse_out_link_field(&json!({ "resultCode": "0" }), "lkName"), None);
        let blank = json!({ "data": { "getOutLinkGeneralResp": { "outLinkGeneral": [ { "lkName": "" } ] } } });
        assert_eq!(parse_out_link_field(&blank, "lkName"), None);
    }

    #[test]
    fn 根目录映射() {
        assert_eq!(map_root(""), "/");
        assert_eq!(map_root("/"), "/");
        assert_eq!(map_root("/YunX临时转存"), "/YunX临时转存");
    }
}
