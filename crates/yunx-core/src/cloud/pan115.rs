//! 115 网盘（Pan115Api.kt + Pan115Constants.kt + Pan115Crypto.kt（1024-bit modpow + XOR）+
//! Pan115AccountRepository.kt + Pan115ResolveRepository.kt 的 Rust 移植）。
//!
//! ⚠️ 本文件签名已冻结（cloud/mod.rs 依赖）；内部实现可自由组织。
//!
//! 要点：
//! - 业务 API 全部在 `webapi.115.com`，POST 默认表单编码；
//! - 写操作里的 `fid` 对文件是 `file_id`、对文件夹是 `cate_id`（即列表里的 `cid`）；
//! - 直链 CDN 需要「取链响应头下发的 900 秒 Cookie」，且要与登录 Cookie 拼接后一起发；
//! - 大文件直链必须走「电脑端」加密接口 `proapi.115.com/app/chrome/downurl`（见 [pan115_crypto]）。

use serde_json::{Value, json};

use crate::share_link::{CloudFile, DownloadLink, QuotaInfo, ShareSession};

/// 下载专用客户端 UA（形如 `Mozilla/5.0 115Browser/<版本>`；版本兜底值 36.0.1，
/// 运行期可用 [refresh_client_version] 从版本接口刷新进程内缓存）。
pub const CLIENT_UA: &str = "Mozilla/5.0 115Browser/36.0.1";
/// 个人盘根目录 cid。
pub const ROOT_CID: &str = "0";
/// 每页条数（与网页版一致）。
pub const PAGE_LIMIT: i32 = 100;

// ---------- 基址与端点（Pan115Constants） ----------

#[allow(dead_code)] // 对齐 Kotlin 常量表保留，供协议演进复用
const API_BASE: &str = "https://webapi.115.com";
const INDEX_INFO_URL: &str = "https://webapi.115.com/files/index_info?count_space_nums=1";
const FILES_URL: &str = "https://webapi.115.com/files";
const FILE_ADD_URL: &str = "https://webapi.115.com/files/add";
const FILE_MOVE_URL: &str = "https://webapi.115.com/files/move";
const MOVE_PROGRESS_URL: &str = "https://webapi.115.com/files/move_progress";
const FILE_RENAME_URL: &str = "https://webapi.115.com/files/batch_rename";
const FILE_DELETE_URL: &str = "https://webapi.115.com/rb/delete";
const FILE_DOWNLOAD_URL: &str = "https://webapi.115.com/files/download";
const APP_DOWNLOAD_URL: &str = "https://proapi.115.com/app/chrome/downurl";
const ALLOW_PROTOCOL_URL: &str = "https://webapi.115.com/user/allow_protocol";
const SHARE_SEND_URL: &str = "https://webapi.115.com/share/send";
const SHARE_UPDATE_URL: &str = "https://webapi.115.com/share/updateshare";
const SHARE_SNAP_URL: &str = "https://webapi.115.com/share/snap";
const SHARE_DOWNLOAD_URL: &str = "https://webapi.115.com/share/downurl";
const SHARE_RECEIVE_URL: &str = "https://webapi.115.com/share/receive";
const USER_INFO_URL: &str = "https://webapi.115.com/user/info?ct=json";
const APP_VERSION_URL: &str = "https://appversion.115.com/1/web/1.0/api/chrome";

const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/127.0.0.0 Safari/537.36";
const X_REQUESTED_WITH: &str = "XMLHttpRequest";
const REFERER: &str = "https://115.com/";
const DOWNLOAD_REFERER: &str = "https://115.com/";
const SHARE_HOST: &str = "https://115cdn.com";

/// 分享列目录每页条数。
const SHARE_PAGE_LIMIT: i32 = 100;
const MOVE_POLL_MAX: i32 = 20;
const MOVE_POLL_INTERVAL_MS: u64 = 400;
/// 临时转存根目录名（分享直链被拒时，先转存到这里再用电脑端接口取链，下载完删掉子目录）。
const TEMP_DIR_NAME: &str = "YunX临时转存";
/// 每次转存用的唯一子目录前缀（同名文件不会互相覆盖）。
const TEMP_SUBDIR_PREFIX: &str = "tr_";

// 错误码
const ERRNO_LOGIN_TIMEOUT: i64 = 990_001;
const ERRNO_NEED_CODE: i64 = 4_100_012;
const ERRNO_WRONG_CODE: i64 = 4_100_008;
const ERRNO_SHARE_GONE: i64 = 4_100_026;
const ERRNO_EMPTY_FOLDER: i64 = 4_100_016;
const ERRNO_BUSY: i64 = 990_009;
const ERRNO_NEED_CONFIRM: i64 = 800_007;
const ERRNO_WEB_SIZE_LIMIT: i64 = 50_028;
const ERRNO_CLIENT_TOO_OLD: i64 = 50_029;

/// 合并多段 Cookie（登录 Cookie + 直链响应下发的 CDN Cookie；对齐 mergeCookies 语义）。
pub fn merge_cookies(main: &str, guest: &str) -> String {
    [main, guest]
        .iter()
        .filter(|p| !p.trim().is_empty())
        .cloned()
        .collect::<Vec<&str>>()
        .join("; ")
}

// ---------------------------------------------------------------------------
// Pan115Crypto（115「电脑端」下载协议加解密）
// ---------------------------------------------------------------------------

mod pan115_crypto {
    use num_bigint::BigUint;

    /// XOR 密钥表（144 字节，与参考实现逐字节一致，改动前先核对）。
    const KEY_TABLE: [u8; 144] = [
        0xf0, 0xe5, 0x69, 0xae, 0xbf, 0xdc, 0xbf, 0x8a,
        0x1a, 0x45, 0xe8, 0xbe, 0x7d, 0xa6, 0x73, 0xb8,
        0xde, 0x8f, 0xe7, 0xc4, 0x45, 0xda, 0x86, 0xc4,
        0x9b, 0x64, 0x8b, 0x14, 0x6a, 0xb4, 0xf1, 0xaa,
        0x38, 0x01, 0x35, 0x9e, 0x26, 0x69, 0x2c, 0x86,
        0x00, 0x6b, 0x4f, 0xa5, 0x36, 0x34, 0x62, 0xa6,
        0x2a, 0x96, 0x68, 0x18, 0xf2, 0x4a, 0xfd, 0xbd,
        0x6b, 0x97, 0x8f, 0x4d, 0x8f, 0x89, 0x13, 0xb7,
        0x6c, 0x8e, 0x93, 0xed, 0x0e, 0x0d, 0x48, 0x3e,
        0xd7, 0x2f, 0x88, 0xd8, 0xfe, 0xfe, 0x7e, 0x86,
        0x50, 0x95, 0x4f, 0xd1, 0xeb, 0x83, 0x26, 0x34,
        0xdb, 0x66, 0x7b, 0x9c, 0x7e, 0x9d, 0x7a, 0x81,
        0x32, 0xea, 0xb6, 0x33, 0xde, 0x3a, 0xa9, 0x59,
        0x34, 0x66, 0x3b, 0xaa, 0xba, 0x81, 0x60, 0x48,
        0xb9, 0xd5, 0x81, 0x9c, 0xf8, 0x6c, 0x84, 0x77,
        0xff, 0x54, 0x78, 0x26, 0x5f, 0xbe, 0xe8, 0x1e,
        0x36, 0x9f, 0x34, 0x80, 0x5c, 0x45, 0x2c, 0x9b,
        0x76, 0xd5, 0x1b, 0x8f, 0xcc, 0xc3, 0xb8, 0xf5,
    ];

    /// 12 字节长密钥。
    const LONG_KEY: [u8; 12] = [0x78, 0x06, 0xad, 0x4c, 0x33, 0x86, 0x5d, 0x18, 0x4c, 0x01, 0x3f, 0x46];

    /// 1024 位 RSA 公钥模数（115 电脑端内置公钥）。
    const MODULUS_HEX: &str = concat!(
        "8686980c0f5a24c4b9d43020cd2c22703ff3f450756529058b1cf88f09b86021",
        "36477198a6e2683149659bd122c33592fdb5ad47944ad1ea4d36c6b172aad633",
        "8c3bb6ac6227502d010993ac967d1aef00f0c8e038de2e4d3bc2ec368af2e9f1",
        "0a6f1eda4f7262f136420c07c331b871bf139f74f3010e3c4fe57df3afb71683"
    );

    /// RSA 分块：加密 117 字节（128 - 11），解密 128 字节。
    const RSA_ENCODE_BLOCK: usize = 117;
    const RSA_BLOCK: usize = 128;

    fn modulus() -> BigUint {
        BigUint::parse_bytes(MODULUS_HEX.as_bytes(), 16).expect("115 公钥模数解析失败")
    }

    fn exponent() -> BigUint {
        BigUint::from(0x10001u32)
    }

    /// 生成一次请求用的 16 字节 key（响应用同一个 key 解）。
    pub fn new_key() -> Vec<u8> {
        crate::security::random_bytes(16)
    }

    /// 明文 payload → 请求体 `data` 参数值（base64）。
    pub fn encode(payload: &str, key: &[u8]) -> String {
        assert_eq!(key.len(), 16, "115 下载协议要求 16 字节 key");
        let mut body = payload.as_bytes().to_vec();
        symmetric_encode(&mut body, key);
        let mut plain = Vec::with_capacity(16 + body.len());
        plain.extend_from_slice(key);
        plain.extend_from_slice(&body);
        crate::security::b64_encode(&rsa_encrypt(&plain))
    }

    /// 响应 `data` 字段（base64）→ 明文 JSON。
    pub fn decode(data: &str, key: &[u8]) -> Result<String, String> {
        assert_eq!(key.len(), 16, "115 下载协议要求 16 字节 key");
        let bytes = b64_decode_lenient(data)?;
        let decrypted = rsa_decrypt(&bytes)?;
        if decrypted.len() <= 16 {
            return Err("115 下载响应长度异常".into());
        }
        let salt = decrypted[..16].to_vec();
        let mut body = decrypted[16..].to_vec();
        symmetric_decode(&mut body, key, &salt);
        String::from_utf8(body).map_err(|_| "115 下载响应编码异常".to_string())
    }

    /// 宽松 base64（对齐 Base64.getMimeDecoder：忽略空白、容忍缺 padding）。
    fn b64_decode_lenient(text: &str) -> Result<Vec<u8>, String> {
        let cleaned: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        let mut normalized = cleaned;
        while !normalized.is_empty() && normalized.len() % 4 != 0 {
            normalized.push('=');
        }
        crate::security::b64_decode(&normalized).map_err(|e| format!("115 下载响应解码失败：{e}"))
    }

    /// XOR → 反转 → 用长密钥再 XOR。
    pub fn symmetric_encode(data: &mut [u8], key: &[u8]) {
        xor_transform(data, &derive_key(key, 4));
        data.reverse();
        xor_transform(data, &LONG_KEY);
    }

    /// 用服务端 salt 反 XOR → 反转 → 用我们的 key 再 XOR。
    pub fn symmetric_decode(data: &mut [u8], key: &[u8], salt: &[u8]) {
        xor_transform(data, &derive_key(salt, 12));
        data.reverse();
        xor_transform(data, &derive_key(key, 4));
    }

    /// 长密钥（测试构造对偶 salt 用）。
#[allow(dead_code)] // 完整移植保留（当前路由未触达）
    pub fn long_key() -> [u8; 12] {
        LONG_KEY
    }

    /// XOR 密钥表（测试构造对偶 salt 用）。
#[allow(dead_code)] // 完整移植保留（当前路由未触达）
    pub fn key_table_at(index: usize) -> u8 {
        KEY_TABLE[index.min(KEY_TABLE.len() - 1)]
    }

    /// key[i] = ((seed[i] + KEY_TABLE[size*i]) & 0xff) ^ KEY_TABLE[size*(size-1-i)]
    pub fn derive_key(seed: &[u8], size: usize) -> Vec<u8> {
        (0..size)
            .map(|i| {
                let left = KEY_TABLE[size * i] as usize;
                let right = KEY_TABLE[size * (size - 1 - i)] as usize;
                ((((seed[i % seed.len()] as usize) + left) & 0xff) ^ right) as u8
            })
            .collect()
    }

    /// 先处理 len%4 的前缀，其余整体平移。
    fn xor_transform(data: &mut [u8], key: &[u8]) {
        let offset = data.len() % 4;
        for i in 0..offset {
            data[i] ^= key[i % key.len()];
        }
        for i in offset..data.len() {
            data[i] ^= key[(i - offset) % key.len()];
        }
    }

    /// RSA 分块「加密」：PKCS#1 v1.5 填充（0xff 填充段）后按公钥指数做 modPow。
    fn rsa_encrypt(input: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut offset = 0;
        while offset < input.len() {
            let size = RSA_ENCODE_BLOCK.min(input.len() - offset);
            let mut block = [0xffu8; RSA_BLOCK];
            block[0] = 0;
            block[1] = 2;
            let separator = RSA_BLOCK - size - 1;
            block[separator] = 0;
            block[separator + 1..separator + 1 + size].copy_from_slice(&input[offset..offset + size]);
            let value = BigUint::from_bytes_be(&block).modpow(&exponent(), &modulus());
            out.extend_from_slice(&to_fixed_length(&value));
            offset += size;
        }
        out
    }

    /// RSA 分块「解密」：服务端用私钥加密，这里用公钥指数还原。
    fn rsa_decrypt(input: &[u8]) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut offset = 0;
        while offset < input.len() {
            let size = RSA_BLOCK.min(input.len() - offset);
            let block = &input[offset..offset + size];
            let plain = to_fixed_length(&BigUint::from_bytes_be(block).modpow(&exponent(), &modulus()));
            // PKCS#1 v1.5：0x00 0x02 <填充> 0x00 <数据>，从第 2 字节起找第一个 0x00
            let mut start = None;
            for i in 2..plain.len() {
                if plain[i] == 0 {
                    start = Some(i + 1);
                    break;
                }
            }
            let start = start.filter(|s| (1..plain.len()).contains(s))
                .ok_or("115 下载响应缺少 RSA 分隔符")?;
            out.extend_from_slice(&plain[start..]);
            offset += size;
        }
        Ok(out)
    }

    /// BigUint → 固定 [RSA_BLOCK] 字节大端表示（左补 0 / 超长取末尾）。
    fn to_fixed_length(value: &BigUint) -> Vec<u8> {
        let raw = value.to_bytes_be();
        let mut out = vec![0u8; RSA_BLOCK];
        if raw.len() >= RSA_BLOCK {
            out.copy_from_slice(&raw[raw.len() - RSA_BLOCK..]);
        } else {
            out[RSA_BLOCK - raw.len()..].copy_from_slice(&raw);
        }
        out
    }
}

// ---------------------------------------------------------------------------
// 内部小工具
// ---------------------------------------------------------------------------

fn urlencode(v: &str) -> String {
    url::form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>()
}

fn jstr(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn jopt_str(v: &Value, key: &str) -> Option<String> {
    let s = jstr(v, key);
    (!s.trim().is_empty()).then_some(s)
}

/// 取 Cookie 中某字段的值（Cookie 形如 `UID=103616022_A1_169; CID=xxx`）。
fn cookie_value(cookie: &str, name: &str) -> Option<String> {
    cookie
        .split(';')
        .map(str::trim)
        .find(|kv| kv.starts_with(&format!("{name}=")))
        .and_then(|kv| kv.split_once('=').map(|(_, v)| v.to_string()))
        .filter(|v| !v.is_empty())
}

/// 登录态 Cookie 是否可用（只校验 UID；SEID/KID 会轮换，缺失时让服务端明确报错更好定位）。
fn has_login_cookie(cookie: &str) -> bool {
    cookie_value(cookie, "UID").is_some()
}

/// Cookie 里的 `UID` 形如 `103616022_A1_<时间戳>`，取前面的纯数字部分（创建/分享直链的 user_id）。
fn extract_user_id(cookie: &str) -> Option<String> {
    cookie_value(cookie, "UID")
        .and_then(|v| v.split('_').next().map(str::to_string))
        .filter(|v| !v.is_empty())
}

/// 分享会话 token：`<receive_code>|<分享者 user_id>`（ShareSession 只有三个字段，UID 只能随 stoken 带走）。
fn encode_share_token(receive_code: &str, user_id: &str) -> String {
    format!("{receive_code}|{user_id}")
}

/// 反解 [encode_share_token]；格式异常时把整串当提取码、UID 视为空。
fn decode_share_token(token: &str) -> (String, String) {
    match token.find('|') {
        Some(idx) => (token[..idx].to_string(), token[idx + 1..].to_string()),
        None => (token.to_string(), String::new()),
    }
}

/// 分享页 Referer（alist 实践：`https://115cdn.com/s/<code>?password=<code>&`）。
fn share_referer(share_code: &str, receive_code: &str) -> String {
    if receive_code.trim().is_empty() {
        format!("{SHARE_HOST}/s/{share_code}")
    } else {
        format!("{SHARE_HOST}/s/{share_code}?password={receive_code}&")
    }
}

fn errno_of(json: &Value) -> i64 {
    json.get("errno")
        .and_then(Value::as_i64)
        .or_else(|| json.get("errNo").and_then(Value::as_i64))
        .unwrap_or(0)
}

/// 成功判定：`state == true`；失败按抓包错误码给出可读提示。
fn check_state(json: &Value, fallback: &str) -> crate::ApiResult<()> {
    if json.get("state").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(());
    }
    let errno = errno_of(json);
    let raw = jopt_str(json, "error").or_else(|| jopt_str(json, "msg")).unwrap_or_default();
    let message = match errno {
        ERRNO_LOGIN_TIMEOUT => "登录已过期，请重新登录115网盘".to_string(),
        ERRNO_NEED_CODE => "该分享需要访问码，请填写访问码后重试".to_string(),
        ERRNO_WRONG_CODE => "访问码错误，请检查后重试".to_string(),
        ERRNO_SHARE_GONE => "分享链接不存在或已被删除".to_string(),
        ERRNO_EMPTY_FOLDER => "不允许分享空文件夹".to_string(),
        ERRNO_BUSY => "上一次操作还没完成，请稍后重试".to_string(),
        ERRNO_WEB_SIZE_LIMIT => "115 拒绝向网页端下发该文件的直链（文件过大），请改用115电脑端/手机客户端下载".to_string(),
        ERRNO_CLIENT_TOO_OLD => "115 判定当前标识版本过低、拒绝下发直链，请改用115电脑端/手机客户端下载".to_string(),
        _ => {
            if raw.is_empty() {
                fallback.to_string()
            } else {
                raw
            }
        }
    };
    let suffix = if errno != 0 && !message.contains(&errno.to_string()) {
        format!("（errno={errno}）")
    } else {
        String::new()
    };
    Err(format!("{message}{suffix}"))
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", urlencode(k), urlencode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// 从 Set-Cookie 里取「下载专用 Cookie」（32 位 hex 名值、path 绑定对象；
/// 直链 CDN 只认 path 绑定的那条，其余如 WAF 的 acw_tc 不是它）。
fn download_cookie(resp: &reqwest::Response) -> Option<String> {
    let path_re = regex::Regex::new(r"(?i)[;\s]path=([^;]+)").unwrap();
    let mut fallback: Option<String> = None;
    for raw in resp.headers().get_all(reqwest::header::SET_COOKIE) {
        let Ok(raw) = raw.to_str() else { continue };
        let pair = raw.split(';').next().unwrap_or("").trim().to_string();
        let Some(eq) = pair.find('=') else { continue };
        let name = &pair[..eq];
        if name.trim().is_empty() {
            continue;
        }
        if name.eq_ignore_ascii_case("expires") || name.eq_ignore_ascii_case("path") || name.eq_ignore_ascii_case("domain") {
            continue;
        }
        if fallback.is_none() {
            fallback = Some(pair.clone());
        }
        if let Some(m) = path_re.captures(raw)
            && let Some(p) = m.get(1).map(|g| g.as_str().trim())
            && !p.is_empty()
            && p != "/"
        {
            return Some(pair);
        }
    }
    fallback
}

/// 客户端 UA 进程级缓存（版本号过低会被 50029 拒发直链，运行期从版本接口刷新）。
fn dynamic_client_ua() -> String {
    static CELL: std::sync::OnceLock<std::sync::RwLock<Option<String>>> = std::sync::OnceLock::new();
    let cell = CELL.get_or_init(|| std::sync::RwLock::new(None));
    if let Ok(guard) = cell.read()
        && let Some(v) = guard.as_ref()
    {
        return v.clone();
    }
    CLIENT_UA.to_string()
}

fn apply_client_version(version: Option<&str>) {
    let value = version.unwrap_or("").trim();
    // 形如 36.0.1 / 36.0.10，过滤掉接口异常时的空值或垃圾串
    if value.is_empty() || !value.chars().next().is_some_and(|c| c.is_ascii_digit()) || value.len() > 16 {
        return;
    }
    if !value.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return;
    }
    let new_ua = format!("Mozilla/5.0 115Browser/{value}");
    if dynamic_client_ua() == new_ua {
        return;
    }
    static CELL: std::sync::OnceLock<std::sync::RwLock<Option<String>>> = std::sync::OnceLock::new();
    let cell = CELL.get_or_init(|| std::sync::RwLock::new(None));
    if let Ok(mut guard) = cell.write() {
        *guard = Some(new_ua);
    }
}

/// 基础请求构造（桌面 UA + X-Requested-With + Referer + Cookie）。
fn base_request(
    builder: reqwest::RequestBuilder,
    cookie: &str,
    referer: &str,
    user_agent: &str,
) -> reqwest::RequestBuilder {
    let mut b = builder
        .header("User-Agent", user_agent)
        .header("Accept", "application/json, text/plain, */*")
        .header("X-Requested-With", X_REQUESTED_WITH)
        .header("Referer", referer);
    if !cookie.trim().is_empty() {
        b = b.header("Cookie", cookie);
    }
    b
}

/// 执行请求：返回响应 JSON 与响应头里下发的「下载专用 Cookie」。
async fn execute_json(request: reqwest::RequestBuilder) -> crate::ApiResult<(Value, Option<String>)> {
    let resp = request.send().await.map_err(|e| format!("网络请求失败：{e}"))?;
    let status = resp.status().as_u16();
    let cdn_cookie = download_cookie(&resp);
    let text = resp.text().await.unwrap_or_default();
    if text.is_empty() {
        return Err(format!("请求失败：响应为空（HTTP {status}）"));
    }
    if !(200..300).contains(&status) && text.trim().is_empty() {
        return Err(format!("请求失败（HTTP {status}）"));
    }
    let json = serde_json::from_str(&text).map_err(|e| format!("请求失败（HTTP {status}）：{e}"))?;
    Ok((json, cdn_cookie))
}

async fn get_json(url: &str, cookie: &str, referer: &str) -> crate::ApiResult<Value> {
    let client = crate::http::api_client().await;
    let req = base_request(client.get(url), cookie, referer, WEB_UA);
    Ok(execute_json(req).await?.0)
}

async fn post_form(url: &str, cookie: &str, referer: &str, body: &str) -> crate::ApiResult<Value> {
    post_form_with_cookie(url, cookie, referer, body, &WEB_UA_).await.map(|(v, _)| v)
}

/// 仅供 [post_form] 的 UA 形参占位（与 Kotlin 默认参 WEB_UA 对应）。
const WEB_UA_: &str = WEB_UA;

async fn post_form_with_cookie(
    url: &str,
    cookie: &str,
    referer: &str,
    body: &str,
    user_agent: &str,
) -> crate::ApiResult<(Value, Option<String>)> {
    let client = crate::http::api_client().await;
    let req = base_request(client.post(url), cookie, referer, user_agent)
        // 与网页版一致（抓到的是 `application/x-www-form-urlencoded; charset=utf-8`）
        .header("Content-Type", "application/x-www-form-urlencoded; charset=utf-8")
        .body(body.to_string());
    execute_json(req).await
}

// ---------------------------------------------------------------------------
// API 层（Pan115Api.kt）
// ---------------------------------------------------------------------------

/// 刷新客户端版本号（进程内只拉一次；失败保留兜底值，不影响后续请求）。
async fn refresh_client_version() {
    static FETCHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if FETCHED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    if let Ok(json) = get_json(APP_VERSION_URL, "", REFERER).await
        && let Some(version) = json
            .get("data")
            .and_then(|d| d.get("win"))
            .and_then(|w| jopt_str(w, "version_code"))
    {
        apply_client_version(Some(&version));
    }
}

/// 校验登录态并取昵称：`GET /user/info?ct=json`（data 为脱敏手机号；失效 errno=990001）。
async fn fetch_nickname(cookie: &str) -> Option<String> {
    let json = get_json(USER_INFO_URL, cookie, REFERER).await.ok()?;
    check_state(&json, "获取用户信息失败").ok()?;
    jopt_str(&json, "data")
}

/// 网盘空间：`GET /files/index_info?count_space_nums=1`。
async fn fetch_quota(cookie: &str) -> Option<QuotaInfo> {
    let json = get_json(INDEX_INFO_URL, cookie, REFERER).await.ok()?;
    check_state(&json, "获取空间信息失败").ok()?;
    let space = json.get("data")?.get("space_info")?;
    Some(QuotaInfo {
        used: space.get("all_use").and_then(|v| v.get("size")).and_then(Value::as_i64).unwrap_or(0),
        total: space.get("all_total").and_then(|v| v.get("size")).and_then(Value::as_i64).unwrap_or(0),
        used_in_trash: 0,
    })
}

/// 个人盘列表项解析：文件夹无 `fid`（自身 ID 在 `cid`），文件的 `cid` 是父目录。
fn parse_personal_files(json: &Value) -> Vec<CloudFile> {
    let Some(arr) = json.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let fid = jstr(item, "fid");
            let is_dir = fid.trim().is_empty();
            let id = if is_dir { jstr(item, "cid") } else { fid };
            if id.is_empty() {
                return None;
            }
            Some(CloudFile {
                fid: id,
                fname: jstr(item, "n"),
                fsize: if is_dir { 0 } else { item.get("s").and_then(Value::as_i64).unwrap_or(0) },
                isdir: is_dir,
                pdir_fid: if is_dir { jstr(item, "pid") } else { jstr(item, "cid") },
                fid_token: jstr(item, "pc"),
                modify_time: jstr(item, "t"),
                source_fid: String::new(),
            })
        })
        .collect()
}

/// 分享列表解析：`fc == 0` 为目录，目录 ID 取 `cid`、文件 ID 取 `fid`。
fn parse_share_files(data: &Value) -> Vec<CloudFile> {
    let Some(arr) = data.get("list").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let fid = jstr(item, "fid");
            let fc = item.get("fc").and_then(Value::as_i64);
            let is_dir = fc.unwrap_or(if fid.trim().is_empty() { 0 } else { 1 }) == 0;
            let id = if is_dir { jstr(item, "cid") } else { fid };
            if id.is_empty() {
                return None;
            }
            Some(CloudFile {
                fid: id,
                fname: jstr(item, "n"),
                fsize: if is_dir { 0 } else { item.get("s").and_then(Value::as_i64).unwrap_or(0) },
                isdir: is_dir,
                pdir_fid: if is_dir { jstr(item, "pid") } else { jstr(item, "cid") },
                fid_token: String::new(),
                modify_time: jstr(item, "t"),
                source_fid: String::new(),
            })
        })
        .collect()
}

/// 分享列目录结果：文件列表 + 总数 + 分享者 UID + 标题 + 分享状态。
struct SharePage {
    files: Vec<CloudFile>,
    total: i64,
    user_id: String,
    title: String,
    #[allow(dead_code)]
    share_state: i64,
}

/// 分享列目录：`GET /share/snap`（`cid=0` 为分享根），带回分享者 user_id 与标题。
async fn get_share_page(
    share_code: &str,
    receive_code: &str,
    cid: &str,
    cookie: &str,
    offset: i32,
    limit: i32,
) -> crate::ApiResult<SharePage> {
    let url = format!(
        "{SHARE_SNAP_URL}?share_code={}&receive_code={}&offset={offset}&limit={limit}&asc=0&cid={}&format=json",
        urlencode(share_code),
        urlencode(receive_code),
        urlencode(if cid.trim().is_empty() { ROOT_CID } else { cid }),
    );
    let json = get_json(&url, cookie, &share_referer(share_code, receive_code)).await?;
    check_state(&json, "获取分享列表失败")?;
    let Some(data) = json.get("data") else {
        return Ok(SharePage {
            files: Vec::new(),
            total: 0,
            user_id: String::new(),
            title: String::new(),
            share_state: 0,
        });
    };
    let share_info = data.get("shareinfo");
    Ok(SharePage {
        files: parse_share_files(data),
        total: data.get("count").and_then(Value::as_i64).unwrap_or(0),
        user_id: jstr(data.get("userinfo").unwrap_or(&Value::Null), "user_id"),
        title: jstr(share_info.unwrap_or(&Value::Null), "share_title"),
        share_state: data
            .get("share_state")
            .and_then(Value::as_i64)
            .or_else(|| share_info.and_then(|s| s.get("share_state")).and_then(Value::as_i64))
            .unwrap_or(0),
    })
}

/// 个人盘列目录：`GET /files`（offset 为索引分页；文件夹用 cid、文件用 fid）。
async fn list_files_page(cid: &str, cookie: &str, offset: i32, limit: i32) -> crate::ApiResult<(Vec<CloudFile>, i64)> {
    let url = format!(
        "{FILES_URL}?aid=1&cid={}&o=user_ptime&asc=0&offset={offset}&show_dir=1&limit={limit}&snap=0&natsort=1&record_open_time=1&count_folders=1&format=json",
        urlencode(if cid.trim().is_empty() { ROOT_CID } else { cid }),
    );
    let json = get_json(&url, cookie, REFERER).await?;
    check_state(&json, "获取文件列表失败")?;
    let total = json.get("count").and_then(Value::as_i64).unwrap_or(0);
    Ok((parse_personal_files(&json), total))
}

/// 「电脑端」直链：`POST proapi.115.com/app/chrome/downurl?t=<unix秒>`（加密协议）。
async fn app_download_link(pick_code: &str, cookie: &str) -> crate::ApiResult<Option<DownloadLink>> {
    if pick_code.trim().is_empty() {
        return Ok(None);
    }
    let key = pan115_crypto::new_key();
    let payload = json!({ "pickcode": pick_code }).to_string();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let url = format!("{APP_DOWNLOAD_URL}?t={ts}");
    let (json, cdn_cookie) = post_form_with_cookie(
        &url,
        cookie,
        DOWNLOAD_REFERER,
        &form(&[("data", &pan115_crypto::encode(&payload, &key))]),
        &dynamic_client_ua(),
    )
    .await?;
    check_state(&json, "获取下载链接失败")?;
    let encrypted = jstr(&json, "data");
    if encrypted.trim().is_empty() {
        return Ok(None);
    }
    let decoded: Value = serde_json::from_str(&pan115_crypto::decode(&encrypted, &key)?)
        .map_err(|e| format!("115 电脑端下载响应解析失败：{e}"))?;
    // file_id → {file_name, file_size, url.url}
    let info = decoded
        .as_object()
        .and_then(|obj| {
            obj.values()
                .find(|v| v.get("url").map(Value::is_object).unwrap_or(false))
                .cloned()
        })
        .unwrap_or(Value::Null);
    let file_url = jstr(info.get("url").unwrap_or(&Value::Null), "url");
    if file_url.trim().is_empty() {
        return Ok(None);
    }
    let size_str = jstr(&info, "file_size");
    let size = size_str.parse::<i64>().unwrap_or(-1);
    Ok(Some(DownloadLink {
        fid: jopt_str(&info, "pick_code").unwrap_or_else(|| pick_code.to_string()),
        filename: jstr(&info, "file_name"),
        download_url: file_url,
        size,
        guest_cookie: cdn_cookie.unwrap_or_default(),
        ..Default::default()
    }))
}

/// 网页端直链：`GET /files/download?pickcode=<pc>`（响应头下发 CDN Cookie；大文件 50028 拒发）。
async fn web_download_link(pick_code: &str, file: &CloudFile, cookie: &str) -> crate::ApiResult<Option<DownloadLink>> {
    refresh_client_version().await;
    let url = format!("{FILE_DOWNLOAD_URL}?pickcode={}", urlencode(pick_code));
    let client = crate::http::api_client().await;
    let (json, cdn_cookie) = execute_json(base_request(client.get(&url), cookie, DOWNLOAD_REFERER, &dynamic_client_ua())).await?;
    check_state(&json, "获取下载链接失败")?;
    let Some(data) = json.get("data") else { return Ok(None) };
    let Some(file_url) = jopt_str(data, "file_url") else { return Ok(None) };
    Ok(Some(DownloadLink {
        fid: file.fid.clone(),
        filename: jopt_str(data, "file_name").unwrap_or_else(|| file.fname.clone()),
        download_url: file_url,
        size: jstr(data, "file_size").parse::<i64>().unwrap_or(file.fsize),
        guest_cookie: cdn_cookie.unwrap_or_default(),
        ..Default::default()
    }))
}

/// 个人盘直链：先走电脑端加密接口，失败退回网页端接口（小文件仍可用）。
async fn personal_download_link(file: &CloudFile, cookie: &str) -> crate::ApiResult<DownloadLink> {
    let pick_code = file.fid_token.clone();
    if pick_code.trim().is_empty() {
        return Err("缺少 pickcode，无法获取下载链接".into());
    }
    refresh_client_version().await;
    if let Ok(Some(app_link)) = app_download_link(&pick_code, cookie).await {
        return Ok(DownloadLink {
            fid: file.fid.clone(),
            filename: if app_link.filename.trim().is_empty() { file.fname.clone() } else { app_link.filename },
            size: if app_link.size > 0 { app_link.size } else { file.fsize },
            ..app_link
        });
    }
    web_download_link(&pick_code, file, cookie)
        .await?
        .ok_or_else(|| "取直链失败".to_string())
}

/// 新建文件夹：`POST /files/add` → cid。
async fn create_dir(pid: &str, name: &str, cookie: &str) -> crate::ApiResult<Option<String>> {
    let parent = if pid.trim().is_empty() { ROOT_CID } else { pid };
    let json = post_form(FILE_ADD_URL, cookie, REFERER, &form(&[("pid", parent), ("cname", name)])).await?;
    check_state(&json, "新建文件夹失败")?;
    // 有的接口把结果放 data 内层，两层都读
    let cid = jopt_str(&json, "cid").or_else(|| jopt_str(json.get("data").unwrap_or(&Value::Null), "cid"));
    Ok(cid)
}

/// 重命名：`POST /files/batch_rename`。
async fn rename(id: &str, new_name: &str, cookie: &str) -> crate::ApiResult<()> {
    let body = format!(
        "fid={}&file_name={}&files_new_name%5B{id}%5D={}",
        urlencode(id),
        urlencode(new_name),
        urlencode(new_name)
    );
    let json = post_form(FILE_RENAME_URL, cookie, REFERER, &body).await?;
    check_state(&json, "重命名失败")?;
    Ok(())
}

/// 移动：`POST /files/move`（异步，响应含 move_proid 时轮询进度）。
async fn move_files(fids: &[String], to_pid: &str, cookie: &str) -> crate::ApiResult<()> {
    let ids: Vec<&String> = fids.iter().filter(|f| !f.trim().is_empty()).collect();
    if ids.is_empty() {
        return Err("请选择要移动的文件".into());
    }
    let parent = if to_pid.trim().is_empty() { ROOT_CID } else { to_pid };
    let mut body = format!("pid={}", urlencode(parent));
    for (index, id) in ids.iter().enumerate() {
        body.push_str(&format!("&fid%5B{index}%5D={}", urlencode(id)));
    }
    let json = post_form(FILE_MOVE_URL, cookie, REFERER, &body).await?;
    check_state(&json, "移动失败")?;
    // 115 的字段层级不稳定，两层都读
    let move_id = jopt_str(&json, "move_proid")
        .or_else(|| jopt_str(json.get("data").unwrap_or(&Value::Null), "move_proid"));
    let Some(move_id) = move_id else { return Ok(()) };
    for _ in 0..MOVE_POLL_MAX {
        tokio::time::sleep(std::time::Duration::from_millis(MOVE_POLL_INTERVAL_MS)).await;
        let progress = match get_json(&format!("{MOVE_PROGRESS_URL}?move_proid={}", urlencode(&move_id)), cookie, REFERER).await {
            Ok(v) => v,
            Err(_) => return Ok(()),
        };
        if !progress.get("state").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(());
        }
        let Some(data) = progress.get("data") else { return Ok(()) };
        let percent = data.get("percent").and_then(Value::as_f64).unwrap_or(0.0);
        let count = data.get("count").and_then(Value::as_i64).unwrap_or(0);
        if percent >= 100.0 || count <= 0 {
            return Ok(());
        }
    }
    Ok(())
}

/// 删除（进回收站）：`POST /rb/delete`；errno=800007 时按文档再确认一次。
async fn delete_files(fids: &[String], pid: &str, cookie: &str) -> crate::ApiResult<()> {
    let ids: Vec<&String> = fids.iter().filter(|f| !f.trim().is_empty()).collect();
    if ids.is_empty() {
        return Err("请选择要删除的文件".into());
    }
    let parent = if pid.trim().is_empty() { ROOT_CID } else { pid };
    let mut body = format!("pid={}", urlencode(parent));
    for (index, id) in ids.iter().enumerate() {
        body.push_str(&format!("&fid%5B{index}%5D={}", urlencode(id)));
    }
    body.push_str("&ignore_warn=1");
    let mut json = post_form(FILE_DELETE_URL, cookie, REFERER, &body).await?;
    if errno_of(&json) == ERRNO_NEED_CONFIRM {
        json = post_form(FILE_DELETE_URL, cookie, REFERER, &body).await?;
    }
    check_state(&json, "删除失败")?;
    Ok(())
}

/// 分享直链：`GET /share/downurl`（user_id 必须是分享者 UID；必须用客户端 UA）。
async fn share_download_url(
    share_code: &str,
    receive_code: &str,
    user_id: &str,
    file: &CloudFile,
    cookie: &str,
) -> crate::ApiResult<Option<DownloadLink>> {
    if user_id.trim().is_empty() {
        return Err("缺少分享者标识，请重新解析分享链接".into());
    }
    refresh_client_version().await;
    let mut url = format!(
        "{SHARE_DOWNLOAD_URL}?dl=1&user_id={}&share_code={}&file_id={}",
        urlencode(user_id),
        urlencode(share_code),
        urlencode(&file.fid)
    );
    if !receive_code.trim().is_empty() {
        url.push_str(&format!("&receive_code={}", urlencode(receive_code)));
    }
    let client = crate::http::api_client().await;
    let (json, cdn_cookie) = execute_json(base_request(client.get(&url), cookie, &share_referer(share_code, receive_code), &dynamic_client_ua())).await?;
    check_state(&json, "获取下载链接失败")?;
    let Some(data) = json.get("data") else { return Ok(None) };
    // 网页 JS 取的是 file_url_302 || url.url，三种形态都兜住
    let Some(file_url) = jopt_str(data, "file_url_302")
        .or_else(|| jopt_str(data, "file_url"))
        .or_else(|| jopt_str(data.get("url").unwrap_or(&Value::Null), "url"))
    else {
        return Ok(None);
    };
    Ok(Some(DownloadLink {
        fid: file.fid.clone(),
        filename: jopt_str(data, "fn").unwrap_or_else(|| file.fname.clone()),
        download_url: file_url,
        size: jstr(data, "fs").parse::<i64>().unwrap_or(file.fsize),
        guest_cookie: cdn_cookie.unwrap_or_default(),
        ..Default::default()
    }))
}

/// 转存到自己的网盘：`POST /share/receive`（不返回新文件 id）。
async fn receive_share(share_code: &str, receive_code: &str, file_id: &str, to_cid: &str, cookie: &str) -> crate::ApiResult<()> {
    let json = post_form(
        SHARE_RECEIVE_URL,
        cookie,
        REFERER,
        &form(&[
            ("share_code", share_code),
            ("receive_code", receive_code),
            ("file_id", file_id),
            ("cid", if to_cid.trim().is_empty() { ROOT_CID } else { to_cid }),
        ]),
    )
    .await?;
    check_state(&json, "转存失败")?;
    Ok(())
}

/// 首次分享前确认「公开分享」协议（失败忽略，真正创建时服务端会再判）。
async fn allow_protocol(cookie: &str) {
    static ALLOWED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if ALLOWED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let _ = post_form(ALLOW_PROTOCOL_URL, cookie, REFERER, &form(&[("action", "pubshare")])).await;
}

/// 创建分享并设置有效期（创建接口没有有效期字段，必须再调 share/updateshare）。
/// 返回分享 URL（有效期设置失败不丢分享，错误以 Err 附注形式带回——此处只回传 URL）。
async fn create_share(file_ids: &[String], duration: &str, cookie: &str) -> crate::ApiResult<String> {
    let user_id = extract_user_id(cookie).ok_or("登录态缺少用户标识，请重新登录115网盘")?;
    let ids: Vec<&String> = file_ids.iter().filter(|f| !f.trim().is_empty()).collect();
    if ids.is_empty() {
        return Err("请选择要分享的文件".into());
    }
    allow_protocol(cookie).await;
    let id_text = ids.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(",");
    // 预检（ignore_warn=0）拿统计与提示，失败不阻塞真正创建
    let _ = post_form(
        SHARE_SEND_URL,
        cookie,
        REFERER,
        &form(&[("user_id", user_id.as_str()), ("file_ids", id_text.as_str()), ("ignore_warn", "0")]),
    )
    .await;
    let json = post_form(
        SHARE_SEND_URL,
        cookie,
        REFERER,
        &form(&[("user_id", user_id.as_str()), ("file_ids", id_text.as_str()), ("ignore_warn", "1")]),
    )
    .await?;
    check_state(&json, "创建分享失败")?;
    // `share/send` 的分享信息在 data 内层，两层都读
    let data = json.get("data").cloned().unwrap_or(Value::Null);
    let field = |name: &str| -> String {
        jopt_str(&data, name).or_else(|| jopt_str(&json, name)).unwrap_or_default()
    };
    let share_code = field("share_code");
    if share_code.is_empty() {
        return Err("创建分享失败：响应缺少分享编号".into());
    }
    // 有效期只能建完再改；改失败**不能丢掉已建好的分享**（Kotlin 侧把失败原因放进
    // ShareInfo.warning 提示，此处接口只回传 URL，故忽略 updateshare 的失败）
    let _ = post_form(
        SHARE_UPDATE_URL,
        cookie,
        REFERER,
        &form(&[("share_code", share_code.as_str()), ("share_duration", duration)]),
    )
    .await;
    let share_url = {
        let u = field("share_url");
        if u.is_empty() {
            format!("{SHARE_HOST}/s/{share_code}")
        } else {
            u
        }
    };
    Ok(share_url)
}

// ---------------------------------------------------------------------------
// 分享解析（Pan115ResolveRepository.kt）
// ---------------------------------------------------------------------------

pub async fn create_session(url: &str, pwd: Option<&str>, cred: &str) -> crate::ApiResult<ShareSession> {
    let parsed = crate::share_link::parse_share(url).ok_or("无法识别分享链接")?;
    // 提取码优先级：用户手输 > 链接 ?password= 或文案「访问码：xxxx」
    let receive_code = pwd
        .filter(|p| !p.trim().is_empty())
        .or(parsed.pwd.as_deref())
        .unwrap_or("")
        .to_string();
    // 先探分享根目录：既校验提取码（4100012/4100008 由 check_state 转成中文提示），
    // 又拿到分享者 UID 与分享标题（取直链的 user_id 只能是分享者）
    let page = get_share_page(&parsed.share_id, &receive_code, ROOT_CID, cred, 0, SHARE_PAGE_LIMIT).await?;
    Ok(ShareSession {
        share_id: parsed.share_id.clone(),
        stoken: encode_share_token(&receive_code, &page.user_id),
        title: if page.title.is_empty() { parsed.share_id } else { page.title },
    })
}

pub async fn list_files(session: &ShareSession, dir_fid: &str, cred: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let (receive_code, _) = decode_share_token(&session.stoken);
    // 分享里的目录 ID 就是 cid（文件夹项没有 fid），根目录固定 "0"
    let cid = if dir_fid.trim().is_empty() { ROOT_CID } else { dir_fid };
    let mut all = Vec::new();
    let mut offset: i32 = 0;
    loop {
        let page = get_share_page(&session.share_id, &receive_code, cid, cred, offset, SHARE_PAGE_LIMIT).await?;
        let count = page.files.len();
        all.extend(page.files);
        offset += count as i32;
        // 115 的 offset 是索引分页：空页 / 不足一页 / 已取满 count 都说明到底了
        if count == 0 || count < SHARE_PAGE_LIMIT as usize || (page.total > 0 && all.len() as i64 >= page.total) {
            break;
        }
    }
    Ok(all)
}

pub async fn get_share_download_link(session: &ShareSession, file: &CloudFile, cred: &str) -> crate::ApiResult<DownloadLink> {
    let (receive_code, user_id) = decode_share_token(&session.stoken);
    let web_result = share_download_url(&session.share_id, &receive_code, &user_id, file, cred).await;
    let link = match web_result {
        Ok(Some(link)) => link,
        Ok(None) => {
            if has_login_cookie(cred) {
                download_via_temp_transfer(session, file, &receive_code, cred, false).await?
            } else {
                return Err("获取下载链接失败".into());
            }
        }
        Err(err) => {
            if has_login_cookie(cred) {
                download_via_temp_transfer(session, file, &receive_code, cred, false).await
                    .map_err(|_| err)?
            } else {
                // 未登录只能走网页端，原样抛出 115 的提示（比如 50029）
                return Err(err);
            }
        }
    };
    // 文件名以列表为准（downurl 的 fn 偶发为空，会 fallback 成 file_id）
    Ok(fill_filename(link, file))
}

pub async fn get_share_download_link_without_save(session: &ShareSession, file: &CloudFile, cred: &str) -> crate::ApiResult<DownloadLink> {
    // 115 登录态取链 = 网页端优先、被拒时「转存到临时目录 + 电脑端接口取链」兜底（mod.rs 只调本入口）
    get_share_download_link(session, file, cred).await
}

pub async fn get_guest_share_download_link(session: &ShareSession, file: &CloudFile) -> crate::ApiResult<DownloadLink> {
    let (receive_code, user_id) = decode_share_token(&session.stoken);
    let link = share_download_url(&session.share_id, &receive_code, &user_id, file, "").await?;
    Ok(fill_filename(link.ok_or("获取下载链接失败")?, file))
}

/// 确保「YunX临时转存」下的**唯一子目录**存在，返回子目录 cid。
async fn ensure_temp_dir(cookie: &str) -> crate::ApiResult<String> {
    if !has_login_cookie(cookie) {
        return Err("请先登录115网盘".into());
    }
    let (root, _) = list_files_page(ROOT_CID, cookie, 0, PAGE_LIMIT).await?;
    let temp_root = match root.iter().find(|f| f.isdir && f.fname == TEMP_DIR_NAME) {
        Some(f) => f.fid.clone(),
        None => create_dir(ROOT_CID, TEMP_DIR_NAME, cookie).await?.ok_or("创建115临时目录失败")?,
    };
    let sub_name = format!("{TEMP_SUBDIR_PREFIX}{}", crate::db::now_millis());
    create_dir(&temp_root, &sub_name, cookie).await?.ok_or("创建115临时转存目录失败".into())
}

/// 下载完成（或用户取消）后清理：删掉本次转存的唯一子目录，里面的转存文件一并进回收站。
pub async fn cleanup_temp_dir(dir_fid: &str, cred: &str) -> crate::ApiResult<()> {
    if dir_fid.trim().is_empty() || !has_login_cookie(cred) {
        return Ok(());
    }
    let result: crate::ApiResult<()> = async {
        let (root, _) = list_files_page(ROOT_CID, cred, 0, PAGE_LIMIT).await?;
        let Some(temp_root) = root.iter().find(|f| f.isdir && f.fname == TEMP_DIR_NAME) else {
            return Ok(());
        };
        delete_files(&[dir_fid.to_string()], &temp_root.fid, cred).await
    }
    .await;
    // 清理失败不影响主流程（与 Kotlin runCatching 语义一致）
    result
}

pub async fn transfer_file(
    session: &ShareSession,
    file: &CloudFile,
    to_dir_fid: &str,
    cred: &str,
    skip_space_check: bool,
) -> crate::ApiResult<Option<String>> {
    if !has_login_cookie(cred) {
        return Err("请先登录115网盘".into());
    }
    // 转存前置空间校验：空间不足直接抛出，不白等一场
    if !skip_space_check {
        let quota = fetch_quota(cred).await;
        crate::share_link::ensure_enough_space(if file.fsize > 0 { Some(file.fsize) } else { None }, "115", quota)?;
    }
    let (receive_code, _) = decode_share_token(&session.stoken);
    let target_cid = if to_dir_fid.trim().is_empty() { ROOT_CID } else { to_dir_fid };
    receive_share(&session.share_id, &receive_code, &file.fid, target_cid, cred).await?;
    // share/receive 只回接收数量、不回新文件 id：按文件名在目标目录里认领新 fid
    match wait_new_fid(target_cid, &file.fname, cred).await {
        Some(fid) => Ok(Some(fid)),
        None => Err("转存已完成，但未在目标目录找到文件，请到115网盘查看".into()),
    }
}

pub async fn ensure_batch_space(sizes: &[i64], cred: &str) -> crate::ApiResult<()> {
    let quota = fetch_quota(cred).await;
    crate::share_link::ensure_enough_space_for_batch(sizes, "115", quota)?;
    Ok(())
}

/// 转存后列表有延迟，最多重试 5 次、每次间隔 500ms，按文件名找回新文件。
async fn wait_new_file(cid: &str, name: &str, cookie: &str) -> Option<CloudFile> {
    let base = name.rsplit_once('.').map(|(b, _)| b.to_string()).unwrap_or_else(|| name.to_string());
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_string()).unwrap_or_default();
    for index in 0..5 {
        if index > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        let Ok((files, _)) = list_files_page(cid, cookie, 0, PAGE_LIMIT).await else {
            continue;
        };
        if let Some(hit) = files.into_iter().find(|item| matches_name(&item.fname, name, &base, &ext)) {
            return Some(hit);
        }
    }
    None
}

async fn wait_new_fid(cid: &str, name: &str, cookie: &str) -> Option<String> {
    wait_new_file(cid, name, cookie).await.map(|f| f.fid)
}

/// 文件名是否为「原名」或重名后的「原名(序号).后缀」（115 同名转存会命名为 `xxx(1).txt`）。
fn matches_name(candidate: &str, name: &str, base: &str, ext: &str) -> bool {
    if candidate == name {
        return true;
    }
    if !candidate.starts_with(&format!("{base}(")) {
        return false;
    }
    if ext.is_empty() {
        candidate.ends_with(')')
    } else {
        candidate.ends_with(&format!(".{ext}"))
    }
}

/// 分享文件的「电脑端」通道：转存到临时子目录 → 按文件名认领新文件（拿到 pickcode）→
/// 电脑端接口取链，并把子目录 cid 放进 cleanup_dir_fid 交给下载完成后清理。
async fn download_via_temp_transfer(
    session: &ShareSession,
    file: &CloudFile,
    receive_code: &str,
    cookie: &str,
    skip_space_check: bool,
) -> crate::ApiResult<DownloadLink> {
    if !has_login_cookie(cookie) {
        return Err("该分享文件需要115电脑端才能下载，请先到「网盘」页登录115网盘".into());
    }
    if !skip_space_check {
        let quota = fetch_quota(cookie).await;
        crate::share_link::ensure_enough_space(if file.fsize > 0 { Some(file.fsize) } else { None }, "115", quota)?;
    }
    let temp_dir = ensure_temp_dir(cookie).await?;
    let result: crate::ApiResult<DownloadLink> = async {
        receive_share(&session.share_id, receive_code, &file.fid, &temp_dir, cookie).await?;
        let saved = wait_new_file(&temp_dir, &file.fname, cookie).await.ok_or_else(|| {
            // 转存成功但没认领到文件：别把垃圾留在用户网盘里（Kotlin 在外层清理）
            "分享文件转存后未取到下载链接，请稍后重试".to_string()
        })?;
        let link = app_download_link(&saved.fid_token, cookie)
            .await?
            .ok_or("该分享文件暂时无法获取电脑端下载链接，请稍后重试")?;
        Ok(DownloadLink {
            fid: saved.fid.clone(),
            filename: if file.fname.is_empty() { link.filename.clone() } else { file.fname.clone() },
            size: if link.size > 0 { link.size } else { saved.fsize },
            cleanup_dir_fid: Some(temp_dir.clone()),
            ..link
        })
    }
    .await;
    if result.is_err() {
        // 取链/认领失败：转存进来的文件不能留在用户网盘里
        let _ = cleanup_temp_dir(&temp_dir, cookie).await;
    }
    result
}

fn fill_filename(mut link: DownloadLink, file: &CloudFile) -> DownloadLink {
    if link.filename.trim().is_empty() {
        link.filename = file.fname.clone();
    }
    link
}

// ---------------------------------------------------------------------------
// 云盘文件操作（CloudGateway 的 115 分支）
// ---------------------------------------------------------------------------

fn require_cookie() -> crate::ApiResult<String> {
    crate::db::global()
        .pan115_primary()
        .map(|a| a.cookie)
        .filter(|c| !c.trim().is_empty())
        .ok_or_else(|| "未登录 115 网盘".to_string())
}

pub async fn cloud_list(dir_fid: &str) -> crate::ApiResult<Vec<CloudFile>> {
    let cookie = require_cookie()?;
    let mut all = Vec::new();
    let mut offset: i32 = 0;
    loop {
        let (files, total) = list_files_page(dir_fid, &cookie, offset, PAGE_LIMIT).await?;
        offset += files.len() as i32;
        all.extend(files);
        if total <= 0 || (all.len() as i64) >= total {
            break;
        }
    }
    Ok(all)
}

pub async fn cloud_mkdir(dir_fid: &str, name: &str) -> crate::ApiResult<()> {
    let cookie = require_cookie()?;
    create_dir(dir_fid, name, &cookie).await?;
    Ok(())
}

pub async fn cloud_rename(file: &CloudFile, new_name: &str) -> crate::ApiResult<()> {
    let cookie = require_cookie()?;
    rename(&file.fid, new_name, &cookie).await
}

pub async fn cloud_move(files: &[CloudFile], target_fid: &str, target_path: Option<&str>) -> crate::ApiResult<()> {
    let _ = target_path;
    let cookie = require_cookie()?;
    let fids: Vec<String> = files.iter().map(|f| f.fid.clone()).collect();
    move_files(&fids, target_fid, &cookie).await
}

pub async fn cloud_delete(files: &[CloudFile]) -> crate::ApiResult<()> {
    let cookie = require_cookie()?;
    let fids: Vec<String> = files.iter().map(|f| f.fid.clone()).collect();
    let pid = files.first().map(|f| f.pdir_fid.clone()).filter(|p| !p.is_empty()).unwrap_or_else(|| ROOT_CID.to_string());
    delete_files(&fids, &pid, &cookie).await
}

pub async fn cloud_quota() -> crate::ApiResult<Option<QuotaInfo>> {
    let cookie = require_cookie()?;
    Ok(fetch_quota(&cookie).await)
}

pub async fn cloud_download_link(file: &CloudFile) -> crate::ApiResult<DownloadLink> {
    let cookie = require_cookie()?;
    personal_download_link(file, &cookie).await
}

pub async fn cloud_create_share(fids: &[String], title: &str, passcode: &str, expired_type: i32) -> crate::ApiResult<String> {
    let _ = (title, passcode);
    let cookie = require_cookie()?;
    // UI 中性码 → 115 的 share_duration（-1 = 长期）
    let duration = crate::share_link::share_expire::pan115_duration(expired_type)?;
    create_share(fids, &duration, &cookie).await
}

// ---------------------------------------------------------------------------
// 账号
// ---------------------------------------------------------------------------

/// 当前登录 Cookie；空串 = 游客。
pub async fn credential() -> String {
    crate::db::global().pan115_primary().map(|a| a.cookie).unwrap_or_default()
}

/// 保存网页登录 Cookie：先用 `/user/info` 确认登录态有效并取昵称（脱敏手机号），成功才落库。
pub async fn login_cookie(credential: &str, new_account: bool) -> crate::ApiResult<bool> {
    let value = credential.trim();
    if !has_login_cookie(value) {
        return Ok(false);
    }
    let Some(nickname) = fetch_nickname(value).await else {
        return Ok(false);
    };
    let existing = crate::db::global().pan115_primary();
    // resolveAccountSlot：无账号 → 平台常量主键 + 主账号；「添加账号」→ 新主键非主账号；重登 → 覆盖主账号行
    let (slot_id, is_primary, remark) = if new_account && existing.is_some() {
        (format!("pan115-{}", base36_now()), false, String::new())
    } else {
        match &existing {
            None => ("pan115".to_string(), true, String::new()),
            Some(a) => (a.id.clone(), a.is_primary, a.remark.clone()),
        }
    };
    let account = crate::db::QuarkAccount {
        id: slot_id,
        cookie: value.to_string(),
        nickname: if nickname.is_empty() { "115用户".to_string() } else { nickname },
        updated_at: crate::db::now_millis(),
        is_primary,
        remark,
    };
    crate::db::global()
        .pan115_upsert(&account)
        .map_err(|e| format!("登录态保存失败：{e}"))?;
    Ok(true)
}

/// 新账号主键：`<平台>-<时间戳36进制>`（对齐 MultiAccountEntity.newAccountId）。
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

    #[test]
    fn crypto_encode_shape_and_determinism() {
        // 固定 key + 固定 payload：encode 确定性（0xff 填充无随机量）+ 形态校验
        let key: Vec<u8> = (0u8..16).collect();
        let payload = r#"{"pickcode":"abc123"}"#;
        let encoded = pan115_crypto::encode(payload, &key);
        let encoded2 = pan115_crypto::encode(payload, &key);
        assert_eq!(encoded, encoded2, "encode 应确定性");
        // 20 字节明文 → 16 字节 key 前缀 + 密文 = 36 字节 → 1 个 RSA 块（128B）→ base64 长度 172
        assert_eq!(encoded.len(), 172);
        // 合法标准 base64
        assert!(crate::security::b64_decode(&encoded).is_ok());
        // 不同 payload / 不同 key → 不同密文
        assert_ne!(encoded, pan115_crypto::encode(r#"{"pickcode":"xyz"}"#, &key));
        assert_ne!(encoded, pan115_crypto::encode(payload, &[9u8; 16]));
        // 说明：协议里 encode 用公钥指数 e（服务端持私钥 d 解），decode 同样用 e（解服务端
        // 私钥加密的响应）——e·e ≢ 1，故客户端侧 decode(encode(x)) 数学上不可逆，不做该 roundtrip。
    }

    #[test]
    fn crypto_multi_block_shape() {
        // 超过单个 RSA 块（117 字节）的多块：310 字节明文 → 3 块 → 384 字节密文 → base64 512
        let key = [7u8; 16];
        let payload = format!("{{\"data\":\"{}\"}}", "x".repeat(300));
        assert_eq!(payload.len(), 311);
        let encoded = pan115_crypto::encode(&payload, &key);
        assert_eq!(encoded.len(), 512);
        assert!(crate::security::b64_decode(&encoded).is_ok());
    }

    #[test]
    fn crypto_symmetric_roundtrip() {
        // 对称层（XOR/反转/长密钥）可自逆：构造使 derive_key(salt,12) == LONG_KEY 的对偶 salt，
        // 则 symmetric_decode(symmetric_encode(data,key),key,salt) == data（与真实协议同构）
        let long_key = pan115_crypto::long_key();
        let mut salt = [0u8; 12];
        for i in 0..12 {
            // derive_key(salt,12)[i] = ((salt[i] + KT[12i]) & 0xff) ^ KT[12*(11-i)] == LONG_KEY[i]
            let kt_left = pan115_crypto::key_table_at(12 * i) as u16;
            let kt_right = pan115_crypto::key_table_at(12 * (11 - i)) as u16;
            salt[i] = (((long_key[i] as u16) ^ kt_right).wrapping_sub(kt_left) & 0xff) as u8;
        }
        let key: Vec<u8> = (3u8..19).collect();
        for payload in ["short", "{\"pickcode\":\"abc\"}", &"x".repeat(117), &"y".repeat(118)] {
            let mut data = payload.as_bytes().to_vec();
            pan115_crypto::symmetric_encode(&mut data, &key);
            assert_ne!(data, payload.as_bytes(), "对称层应改变数据");
            pan115_crypto::symmetric_decode(&mut data, &key, &salt);
            assert_eq!(data, payload.as_bytes(), "payload={payload}");
        }
    }

    #[test]
    fn crypto_decode_rejects_garbage() {
        // 非法 base64 / 长度异常 → 明确报错（不 panic）
        let key = [1u8; 16];
        assert!(pan115_crypto::decode("!!!not-base64!!!", &key).is_err());
        // 不足 16 字节明文空间（单块 RSA 解出全 0xff padding 无分隔符等）→ 报错不 panic
        let short = crate::security::b64_encode(&[0u8; 8]);
        assert!(pan115_crypto::decode(&short, &key).is_err());
    }

    #[test]
    fn crypto_derive_key_vector() {
        // derive_key：out[i] = ((seed[i] + KEY_TABLE[size*i]) & 0xff) ^ KEY_TABLE[size*(size-1-i)]
        // seed 全 0、size=4：out[0] = KT[0] ^ KT[12]，out[3] = KT[12] ^ KT[0]（下标对称）
        let kt0 = pan115_crypto::key_table_at(0) as u16;
        let kt12 = pan115_crypto::key_table_at(12) as u16;
        let seed = [0u8; 4];
        let key = pan115_crypto::derive_key(&seed, 4);
        assert_eq!(key[0] as u16, kt0 ^ kt12);
        assert_eq!(key[3] as u16, kt12 ^ kt0);
        // seed 全 0xff：加法截断到字节再异或
        let seed = [0xffu8; 4];
        let key = pan115_crypto::derive_key(&seed, 4);
        let expected0 = (((0xffu16 + kt0) & 0xff) ^ kt12) as u8;
        assert_eq!(key[0], expected0);
        // seed 比 size 短时按下标取模循环（防御性）
        let key = pan115_crypto::derive_key(&[0x42], 4);
        assert_eq!(key.len(), 4);
    }

    #[test]
    fn cookie_helpers() {
        let cookie = "UID=103616022_A1_169; CID=xxx; SEID=abc";
        assert_eq!(cookie_value(cookie, "UID").as_deref(), Some("103616022_A1_169"));
        assert_eq!(cookie_value(cookie, "CID").as_deref(), Some("xxx"));
        assert_eq!(cookie_value(cookie, "KID"), None);
        assert!(has_login_cookie(cookie));
        assert!(!has_login_cookie("CID=1; SEID=2"));
        assert_eq!(extract_user_id(cookie).as_deref(), Some("103616022"));
        // 合并 Cookie：非空段以 "; " 拼接（对齐 mergeCookies）
        assert_eq!(merge_cookies("UID=1", "acw_tc=2"), "UID=1; acw_tc=2");
        assert_eq!(merge_cookies("", "acw_tc=2"), "acw_tc=2");
        assert_eq!(merge_cookies("UID=1", ""), "UID=1");
        assert_eq!(merge_cookies("", ""), "");
        // 分享 token 往返
        let token = encode_share_token("n307", "4133097");
        assert_eq!(decode_share_token(&token), ("n307".to_string(), "4133097".to_string()));
        assert_eq!(decode_share_token("plaincode"), ("plaincode".to_string(), String::new()));
    }

    #[test]
    fn share_referer_forms() {
        assert_eq!(share_referer("sw123", ""), "https://115cdn.com/s/sw123");
        assert_eq!(share_referer("sw123", "n307"), "https://115cdn.com/s/sw123?password=n307&");
    }

    #[test]
    fn errno_messages() {
        let json: Value = serde_json::from_str(r#"{"state":false,"errno":990001}"#).unwrap();
        assert_eq!(check_state(&json, "兜底").unwrap_err(), "登录已过期，请重新登录115网盘（errno=990001）");
        let json: Value = serde_json::from_str(r#"{"state":false,"errno":4100012,"error":"need code"}"#).unwrap();
        assert_eq!(
            check_state(&json, "兜底").unwrap_err(),
            "该分享需要访问码，请填写访问码后重试（errno=4100012）"
        );
        let json: Value = serde_json::from_str(r#"{"state":false,"error":"服务器说：errno=123 坏了"}"#).unwrap();
        // message 里已含 errno 字样时不重复追加
        assert_eq!(check_state(&json, "兜底").unwrap_err(), "服务器说：errno=123 坏了");
        let json: Value = serde_json::from_str(r#"{"state":true}"#).unwrap();
        assert!(check_state(&json, "兜底").is_ok());
    }
}
