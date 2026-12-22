//! 认证备份（AuthCrypto.kt + AuthBackupManager.kt 的 Rust 移植）。
//!
//! - 密钥：PBKDF2-HMAC-SHA256（16 字节随机盐；V2 = 210,000 次迭代，V1 = 10,000 仅解密兼容）；
//! - 加密：AES-256-GCM（128 位 tag）；
//! - 格式：Base64(魔数 `YUNX_AUTH_V2` + salt(16) + iv(12) + ciphertext)。
//! - Payload JSON：`{"app":"yunx_auth_backup","version":1,"exportedAt":<ms>,"accounts":[...],
//!   "githubToken":"..."}` —— 字段名与平台前缀 `video:<PLAT>` 与 Kotlin 版完全一致。

use serde_json::{Value, json};

use crate::db;
use crate::github::github_token_store;
use crate::security::{CipherResult, aes256gcm_decrypt, aes256gcm_encrypt, b64_decode, b64_encode, pbkdf2_sha256, random_bytes};

pub const APP_TAG: &str = "yunx_auth_backup";
pub const VERSION: i64 = 1;
/// 视频解析平台在备份里的前缀：哔哩哔哩存成 `video:BILIBILI`。
pub const VIDEO_PREFIX: &str = "video:";

const MAGIC_V1: &[u8] = b"YUNX_AUTH_V1";
const MAGIC_V2: &[u8] = b"YUNX_AUTH_V2";
const ITERATIONS_V1: u32 = 10_000;
const ITERATIONS_V2: u32 = 210_000;
const SALT_SIZE: usize = 16;
const IV_SIZE: usize = 12;

pub struct AuthCrypto;

impl AuthCrypto {
    /// 加密明文 JSON，返回 Base64 密文（含魔数头部）。备份口令至少 8 位。
    pub fn encrypt(plain: &str, password: &str) -> CipherResult<String> {
        if password.chars().count() < 8 {
            return Err("备份口令至少 8 位".into());
        }
        let salt = random_bytes(SALT_SIZE);
        let key = pbkdf2_sha256(password.as_bytes(), &salt, ITERATIONS_V2, 32);
        let (iv, ct) = aes256gcm_encrypt(&key, &[], plain.as_bytes())?;
        let mut payload = Vec::with_capacity(MAGIC_V2.len() + SALT_SIZE + IV_SIZE + ct.len());
        payload.extend_from_slice(MAGIC_V2);
        payload.extend_from_slice(&salt);
        payload.extend_from_slice(&iv);
        payload.extend_from_slice(&ct);
        Ok(b64_encode(&payload))
    }

    /// 解密 Base64 密文；密码错误/文件损坏抛异常。兼容旧版 V1（10000 次迭代）。
    pub fn decrypt(data: &str, password: &str) -> CipherResult<String> {
        let payload = b64_decode(data)?;
        let (magic, iterations) = if payload.starts_with(MAGIC_V2) {
            (MAGIC_V2, ITERATIONS_V2)
        } else if payload.starts_with(MAGIC_V1) {
            (MAGIC_V1, ITERATIONS_V1)
        } else {
            return Err("不是有效的加密备份文件".into());
        };
        if payload.len() < magic.len() + SALT_SIZE + IV_SIZE {
            return Err("加密备份文件已损坏".into());
        }
        let salt = &payload[magic.len()..magic.len() + SALT_SIZE];
        let iv = &payload[magic.len() + SALT_SIZE..magic.len() + SALT_SIZE + IV_SIZE];
        let ct = &payload[magic.len() + SALT_SIZE + IV_SIZE..];
        let key = pbkdf2_sha256(password.as_bytes(), salt, iterations, 32);
        let pt = aes256gcm_decrypt(&key, &[], iv, ct)?;
        String::from_utf8(pt).map_err(|_| "解密结果不是合法 UTF-8".to_string())
    }

    /// 判断内容是否为加密备份（检查魔数头部）。
    pub fn is_encrypted(data: &str) -> bool {
        match b64_decode(data) {
            Ok(payload) => payload.starts_with(MAGIC_V1) || payload.starts_with(MAGIC_V2),
            Err(_) => false,
        }
    }
}

pub struct AuthBackupManager;

impl AuthBackupManager {
    /// 导出网盘认证（强制 AES-GCM 加密）。
    pub fn export(password: &str, only_logged_in: bool) -> CipherResult<String> {
        let json = Self::export_json(only_logged_in)?;
        AuthCrypto::encrypt(&json, password)
    }

    /// 导出全部已登录平台为 JSON 字符串；无已登录平台时返回空 accounts。
    pub fn export_json(only_logged_in: bool) -> CipherResult<String> {
        let db = db::global();
        let mut accounts: Vec<Value> = Vec::new();
        let keep = |cred: &str| !only_logged_in || !cred.trim().is_empty();

        if let Some(a) = db.quark_primary() {
            if keep(&a.cookie) {
                accounts.push(json!({
                    "platform": "quark", "cookie": a.cookie, "nickname": a.nickname, "updatedAt": a.updated_at,
                }));
            }
        }
        if let Some(a) = db.uc_primary() {
            if keep(&a.cookie) {
                accounts.push(json!({
                    "platform": "uc", "cookie": a.cookie, "nickname": a.nickname, "updatedAt": a.updated_at,
                }));
            }
        }
        if let Some(a) = db.xunlei_primary() {
            if keep(&a.access_token) {
                accounts.push(json!({
                    "platform": "xunlei",
                    "accessToken": a.access_token,
                    "refreshToken": a.refresh_token,
                    "deviceId": a.device_id,
                    "captchaToken": a.captcha_token,
                    "nickname": a.nickname,
                    "authType": a.auth_type,
                    "updatedAt": a.updated_at,
                }));
            }
        }
        if let Some(a) = db.baidu_primary() {
            if keep(&a.cookie) {
                accounts.push(json!({
                    "platform": "baidu", "cookie": a.cookie, "nickname": a.nickname, "updatedAt": a.updated_at,
                }));
            }
        }
        if let Some(a) = db.c139_primary() {
            if keep(&a.cookie) {
                accounts.push(json!({
                    "platform": "c139", "cookie": a.cookie, "authorization": a.authorization,
                    "nickname": a.nickname, "updatedAt": a.updated_at,
                }));
            }
        }
        if let Some(a) = db.pan123_primary() {
            if keep(&a.access_token) {
                accounts.push(json!({
                    "platform": "pan123", "accessToken": a.access_token, "account": a.account,
                    "nickname": a.nickname, "updatedAt": a.updated_at,
                }));
            }
        }
        if let Some(a) = db.pan115_primary() {
            if keep(&a.cookie) {
                accounts.push(json!({
                    "platform": "pan115", "cookie": a.cookie, "nickname": a.nickname, "updatedAt": a.updated_at,
                }));
            }
        }
        if let Some(a) = db.guangya_primary() {
            if keep(&a.access_token) {
                accounts.push(json!({
                    "platform": "guangya",
                    "accessToken": a.access_token,
                    "refreshToken": a.refresh_token,
                    "deviceId": a.device_id,
                    "deviceSign": a.device_sign,
                    "account": a.account,
                    "nickname": a.nickname,
                    "updatedAt": a.updated_at,
                }));
            }
        }
        if let Some(a) = db.ilanzou_primary() {
            if keep(&a.app_token) {
                accounts.push(json!({
                    "platform": "ilanzou",
                    "appToken": a.app_token,
                    "uuid": a.uuid,
                    "account": a.account,
                    "password": a.password,
                    "userId": a.user_id,
                    "nickname": a.nickname,
                    "updatedAt": a.updated_at,
                }));
            }
        }
        if let Some(a) = db.lanzou_primary() {
            if keep(&a.cookie) {
                accounts.push(json!({
                    "platform": "lanzou", "cookie": a.cookie, "nickname": a.nickname, "updatedAt": a.updated_at,
                }));
            }
        }
        // 视频解析平台：一张表存全部平台、允许同平台多账号，逐行导出
        for a in db.video_accounts().unwrap_or_default() {
            if !a.cookie.trim().is_empty() {
                accounts.push(json!({
                    "platform": format!("{VIDEO_PREFIX}{}", a.platform),
                    "id": a.id,
                    "cookie": a.cookie,
                    "nickname": a.nickname,
                    "isPrimary": a.is_primary,
                    "remark": a.remark,
                    "updatedAt": a.updated_at,
                }));
            }
        }

        let mut root = json!({
            "app": APP_TAG,
            "version": VERSION,
            "exportedAt": db::now_millis(),
            "accounts": accounts,
        });
        // GitHub Token 单独顶层字段（仅在已配置且能读出时导出）
        if let Some(token) = github_token_store::get_token() {
            if !only_logged_in || github_token_store::has_token() {
                root["githubToken"] = json!(token);
            }
        }
        Ok(serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?)
    }

    /// 导入认证内容（可选 AES 解密）；返回成功恢复的平台数。
    pub fn import(content: &str, password: Option<&str>) -> CipherResult<usize> {
        let json = match password.filter(|p| !p.trim().is_empty()) {
            Some(p) => AuthCrypto::decrypt(content, p)?,
            None => content.to_string(),
        };
        Self::import_json(&json)
    }

    /// 导入 JSON，恢复各平台凭证；返回成功恢复的平台数。
    pub fn import_json(json_text: &str) -> CipherResult<usize> {
        let root: Value = serde_json::from_str(json_text).map_err(|e| format!("备份文件不是合法 JSON: {e}"))?;
        if root.get("app").and_then(Value::as_str).unwrap_or("") != APP_TAG {
            return Err("不是有效的云析认证备份文件".into());
        }
        let db = db::global();
        let empty = Vec::new();
        let accounts = root.get("accounts").and_then(Value::as_array).unwrap_or(&empty);
        let mut count = 0usize;
        let now = db::now_millis();
        for obj in accounts {
            let Some(obj) = obj.as_object() else { continue };
            let platform = obj.get("platform").and_then(Value::as_str).unwrap_or("");
            let get_str = |k: &str| obj.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let get_i64 = |k: &str| obj.get(k).and_then(Value::as_i64).unwrap_or(now);

            if let Some(name) = platform.strip_prefix(VIDEO_PREFIX) {
                // 只恢复本版本仍认识的平台
                if crate::video::VideoPlatform::from_name(name).is_none() {
                    continue;
                }
                let cookie = get_str("cookie");
                if !cookie.is_empty() {
                    let id = {
                        let id = get_str("id");
                        if id.is_empty() {
                            name.to_string()
                        } else {
                            id
                        }
                    };
                    db.video_upsert(&db::VideoAccount {
                        id,
                        platform: name.to_string(),
                        cookie,
                        nickname: get_str("nickname"),
                        updated_at: get_i64("updatedAt"),
                        is_primary: obj.get("isPrimary").and_then(Value::as_bool).unwrap_or(false),
                        remark: get_str("remark"),
                    })
                    .ok();
                    count += 1;
                }
                continue;
            }
            match platform {
                "quark" => {
                    let c = get_str("cookie");
                    if !c.is_empty() {
                        db.quark_upsert(&db::QuarkAccount {
                            id: "quark".into(),
                            cookie: c,
                            nickname: get_str("nickname"),
                            updated_at: get_i64("updatedAt"),
                            ..Default::default()
                        })
                        .ok();
                        count += 1;
                    }
                }
                "uc" => {
                    let c = get_str("cookie");
                    if !c.is_empty() {
                        db.uc_upsert(&db::QuarkAccount {
                            id: "uc".into(),
                            cookie: c,
                            nickname: get_str("nickname"),
                            updated_at: get_i64("updatedAt"),
                            ..Default::default()
                        })
                        .ok();
                        count += 1;
                    }
                }
                "xunlei" => {
                    let t = get_str("accessToken");
                    if !t.is_empty() {
                        db.xunlei_upsert(&db::XunleiAccount {
                            id: "xunlei".into(),
                            access_token: t,
                            refresh_token: get_str("refreshToken"),
                            device_id: get_str("deviceId"),
                            captcha_token: get_str("captchaToken"),
                            nickname: get_str("nickname"),
                            auth_type: get_str("authType"),
                            updated_at: get_i64("updatedAt"),
                            ..Default::default()
                        })
                        .ok();
                        count += 1;
                    }
                }
                "baidu" => {
                    let c = get_str("cookie");
                    if !c.is_empty() {
                        db.baidu_upsert(&db::QuarkAccount {
                            id: "baidu".into(),
                            cookie: c,
                            nickname: get_str("nickname"),
                            updated_at: get_i64("updatedAt"),
                            ..Default::default()
                        })
                        .ok();
                        count += 1;
                    }
                }
                "c139" => {
                    let c = get_str("cookie");
                    if !c.is_empty() {
                        db.c139_upsert(&db::C139Account {
                            id: "c139".into(),
                            cookie: c,
                            authorization: get_str("authorization"),
                            nickname: get_str("nickname"),
                            updated_at: get_i64("updatedAt"),
                            ..Default::default()
                        })
                        .ok();
                        count += 1;
                    }
                }
                "pan123" => {
                    let t = get_str("accessToken");
                    if !t.is_empty() {
                        db.pan123_upsert(&db::Pan123Account {
                            id: "pan123".into(),
                            access_token: t,
                            account: get_str("account"),
                            nickname: get_str("nickname"),
                            updated_at: get_i64("updatedAt"),
                            ..Default::default()
                        })
                        .ok();
                        count += 1;
                    }
                }
                "pan115" => {
                    let c = get_str("cookie");
                    if !c.is_empty() {
                        db.pan115_upsert(&db::QuarkAccount {
                            id: "pan115".into(),
                            cookie: c,
                            nickname: get_str("nickname"),
                            updated_at: get_i64("updatedAt"),
                            ..Default::default()
                        })
                        .ok();
                        count += 1;
                    }
                }
                "guangya" => {
                    let t = get_str("accessToken");
                    if !t.is_empty() {
                        db.guangya_upsert(&db::GuangYaAccount {
                            id: "guangya".into(),
                            access_token: t,
                            refresh_token: get_str("refreshToken"),
                            device_id: get_str("deviceId"),
                            device_sign: get_str("deviceSign"),
                            account: get_str("account"),
                            nickname: get_str("nickname"),
                            updated_at: get_i64("updatedAt"),
                            ..Default::default()
                        })
                        .ok();
                        count += 1;
                    }
                }
                "ilanzou" => {
                    let t = get_str("appToken");
                    if !t.is_empty() {
                        db.ilanzou_upsert(&db::ILanzouAccount {
                            id: "ilanzou".into(),
                            app_token: t,
                            uuid: get_str("uuid"),
                            account: get_str("account"),
                            password: get_str("password"),
                            user_id: get_str("userId"),
                            nickname: get_str("nickname"),
                            updated_at: get_i64("updatedAt"),
                            ..Default::default()
                        })
                        .ok();
                        count += 1;
                    }
                }
                "lanzou" => {
                    let c = get_str("cookie");
                    if !c.is_empty() {
                        db.lanzou_upsert(&db::QuarkAccount {
                            id: "lanzou".into(),
                            cookie: c,
                            nickname: get_str("nickname"),
                            updated_at: get_i64("updatedAt"),
                            ..Default::default()
                        })
                        .ok();
                        count += 1;
                    }
                }
                _ => {}
            }
        }
        // GitHub Token：顶层字段恢复（失败不阻断；旧备份无该字段时不清除现有 Token）
        if let Some(gh_token) = root.get("githubToken").and_then(Value::as_str) {
            if !gh_token.is_empty() && github_token_store::set_token(Some(gh_token)) {
                count += 1;
            }
        }
        Ok(count)
    }

    /// 默认备份文件名（.yunx 加密 / .json 明文）。
    pub fn default_backup_file_name(encrypted: bool) -> String {
        let ext = if encrypted { "yunx" } else { "json" };
        format!("yunx_auth_backup_{}.{ext}", timestamp())
    }

    /// 把备份内容写入指定目标文件。
    pub fn save_to(content: &str, target: &std::path::Path) -> bool {
        if let Some(parent) = target.parent()
            && !parent.exists()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(target, content).is_ok()
    }
}

fn timestamp() -> String {
    // yyyyMMdd_HHmmss（本地时区；chrono 本地时间）
    let local = chrono::Local::now();
    local.format("%Y%m%d_%H%M%S").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crypto_roundtrip_v2_and_v1_reject() {
        let cipher = AuthCrypto::encrypt(r#"{"app":"yunx_auth_backup"}"#, "password123").unwrap();
        assert!(AuthCrypto::is_encrypted(&cipher));
        let plain = AuthCrypto::decrypt(&cipher, "password123").unwrap();
        assert_eq!(plain, r#"{"app":"yunx_auth_backup"}"#);
        assert!(AuthCrypto::decrypt(&cipher, "wrong-password").is_err());
        assert!(AuthCrypto::decrypt("bm90LWEtYmFja3Vw", "password123").is_err());
        assert!(AuthCrypto::encrypt("x", "short").is_err());
    }

    #[test]
    fn v1_iteration_backcompat() {
        // 手工构造一个 V1 备份（10,000 迭代）验证解密兼容
        let plain = r#"hello v1"#;
        let salt = random_bytes(SALT_SIZE);
        let key = pbkdf2_sha256(b"password123", &salt, ITERATIONS_V1, 32);
        let (iv, ct) = aes256gcm_encrypt(&key, &[], plain.as_bytes()).unwrap();
        let mut payload = Vec::new();
        payload.extend_from_slice(MAGIC_V1);
        payload.extend_from_slice(&salt);
        payload.extend_from_slice(&iv);
        payload.extend_from_slice(&ct);
        let b64 = b64_encode(&payload);
        assert_eq!(AuthCrypto::decrypt(&b64, "password123").unwrap(), plain);
    }
}
