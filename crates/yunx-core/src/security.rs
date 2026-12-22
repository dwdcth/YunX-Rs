//! 安全层（DbKeyStore / DbEncryptionManager / FileCredentialCipher / StorageMigrator 的 Rust 移植）
//! 以及各平台 API 需要的密码学小工具（AES-128-CBC/ECB、MD5/SHA1/SHA256 hex）。

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use aes::cipher::{BlockDecrypt, BlockDecryptMut, BlockEncrypt, BlockEncryptMut, KeyIvInit};
use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::Engine as _;
use rand::RngCore;

use crate::context;
use crate::kv;

pub type CipherResult<T> = std::result::Result<T, String>;

// ---------------------------------------------------------------------------
// 通用密码学小工具
// ---------------------------------------------------------------------------

pub fn md5_hex(data: &[u8]) -> String {
    use md5::Digest;
    let mut h = md5::Md5::new();
    h.update(data);
    hex::encode(h.finalize())
}

pub fn sha1_hex(data: &[u8]) -> String {
    use sha1::Digest;
    let mut h = sha1::Sha1::new();
    h.update(data);
    hex::encode(h.finalize())
}

pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

pub fn hmac_sha1_hex(key: &[u8], data: &[u8]) -> String {
    use hmac::{Hmac, Mac};
    let mut mac = <Hmac<sha1::Sha1> as Mac>::new_from_slice(key).expect("hmac accepts any key length");
    mac.update(data);
    hex::encode(mac.finalize().into_bytes())
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    use hmac::{Hmac, Mac};
    let mut mac = <Hmac<sha2::Sha256> as Mac>::new_from_slice(key).expect("hmac accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

pub fn b64_encode(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

pub fn b64_decode(text: &str) -> CipherResult<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .map_err(|e| format!("Base64 解码失败: {e}"))
}

pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    rand::rng().fill_bytes(&mut buf);
    buf
}

fn rand_fill(buf: &mut [u8]) {
    rand::rng().fill_bytes(buf);
}

/// PBKDF2-HMAC-SHA256（210,000 次迭代级别；迭代数由调用方传入）。
pub fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32, key_len: usize) -> Vec<u8> {
    let mut out = vec![0u8; key_len];
    pbkdf2::pbkdf2::<hmac::Hmac<sha2::Sha256>>(password, salt, iterations, &mut out);
    out
}

/// AES-256-GCM 加密（12B 随机 IV + 128 位 tag），返回 (iv, ciphertext)。
pub fn aes256gcm_encrypt(key: &[u8], aad: &[u8], plaintext: &[u8]) -> CipherResult<(Vec<u8>, Vec<u8>)> {
    if key.len() != 32 {
        return Err("AES-256 密钥长度必须为 32 字节".into());
    }
    let mut iv = vec![0u8; 12];
    rand_fill(&mut iv);
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| "AES-GCM 加密失败".to_string())?;
    Ok((iv, ct))
}

/// AES-256-GCM 解密；认证失败返回 Err（绝不 panic——库里可能存着损坏的密文，#179 口径跳过）。
pub fn aes256gcm_decrypt(key: &[u8], aad: &[u8], iv: &[u8], ciphertext: &[u8]) -> CipherResult<Vec<u8>> {
    if key.len() != 32 {
        return Err("AES-256 密钥长度必须为 32 字节".into());
    }
    if iv.len() != 12 {
        return Err("AES-GCM IV 长度非法".into());
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    cipher
        .decrypt(
            Nonce::from_slice(iv),
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| "AES-GCM 解密失败（密钥不匹配或数据损坏）".to_string())
}

// ---------------------------------------------------------------------------
// AES-128-CBC / AES-128-ECB（C139 与 ILanzou 平台协议用）
// ---------------------------------------------------------------------------

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

pub fn pkcs7_pad(data: &[u8]) -> Vec<u8> {
    let pad_len = 16 - (data.len() % 16);
    let mut out = data.to_vec();
    out.extend(std::iter::repeat(pad_len as u8).take(pad_len));
    out
}

pub fn pkcs7_unpad(data: &[u8]) -> CipherResult<Vec<u8>> {
    let Some(&pad_len) = data.last() else {
        return Err("空数据无法去填充".into());
    };
    let pad_len = pad_len as usize;
    if pad_len == 0 || pad_len > 16 || pad_len > data.len() {
        return Err("非法的 PKCS7 填充".into());
    }
    if data[data.len() - pad_len..].iter().any(|&b| b != pad_len as u8) {
        return Err("非法的 PKCS7 填充".into());
    }
    Ok(data[..data.len() - pad_len].to_vec())
}

/// AES-128-CBC 加密 + PKCS7（密钥/IV 各 16 字节）。
pub fn aes128_cbc_encrypt(key: &[u8], iv: &[u8], plaintext: &[u8]) -> CipherResult<Vec<u8>> {
    if key.len() != 16 || iv.len() != 16 {
        return Err("AES-128-CBC 密钥与 IV 必须各 16 字节".into());
    }
    let padded = pkcs7_pad(plaintext);
    let mut buf = padded;
    let len = buf.len();
    let enc = Aes128CbcEnc::new_from_slices(key, iv).map_err(|e| e.to_string())?;
    enc.encrypt_padded_mut::<aes::cipher::block_padding::NoPadding>(&mut buf, len)
        .map_err(|e| e.to_string())?;
    Ok(buf)
}

/// AES-128-CBC 解密 + 去 PKCS7。
pub fn aes128_cbc_decrypt(key: &[u8], iv: &[u8], ciphertext: &[u8]) -> CipherResult<Vec<u8>> {
    if key.len() != 16 || iv.len() != 16 || ciphertext.len() % 16 != 0 {
        return Err("AES-128-CBC 参数非法".into());
    }
    let mut buf = ciphertext.to_vec();
    let dec = Aes128CbcDec::new_from_slices(key, iv).map_err(|e| e.to_string())?;
    let plain = dec
        .decrypt_padded_mut::<aes::cipher::block_padding::NoPadding>(&mut buf)
        .map_err(|e| e.to_string())?;
    pkcs7_unpad(plain)
}

/// AES-128-ECB 加密 + PKCS7（`ecb 0.2` 用的是 cipher 0.5 与现有依赖冲突，这里直接逐块加密）。
pub fn aes128_ecb_encrypt(key: &[u8], plaintext: &[u8]) -> CipherResult<Vec<u8>> {
    if key.len() != 16 {
        return Err("AES-128-ECB 密钥必须 16 字节".into());
    }
    let cipher = aes::Aes128::new_from_slice(key).map_err(|e| e.to_string())?;
    let padded = pkcs7_pad(plaintext);
    let mut out = Vec::with_capacity(padded.len());
    for chunk in padded.chunks(16) {
        let mut block = *aes::cipher::generic_array::GenericArray::from_slice(chunk);
        cipher.encrypt_block(&mut block);
        out.extend_from_slice(&block);
    }
    Ok(out)
}

/// AES-128-ECB 解密 + 去 PKCS7。
pub fn aes128_ecb_decrypt(key: &[u8], ciphertext: &[u8]) -> CipherResult<Vec<u8>> {
    if key.len() != 16 || ciphertext.len() % 16 != 0 {
        return Err("AES-128-ECB 参数非法".into());
    }
    let cipher = aes::Aes128::new_from_slice(key).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(ciphertext.len());
    for chunk in ciphertext.chunks(16) {
        let mut block = *aes::cipher::generic_array::GenericArray::from_slice(chunk);
        cipher.decrypt_block(&mut block);
        out.extend_from_slice(&block);
    }
    pkcs7_unpad(&out)
}

#[cfg(test)]
mod crypto_tests {
    use super::*;

    #[test]
    fn aes_gcm_roundtrip() {
        let key = random_bytes(32);
        let (iv, ct) = aes256gcm_encrypt(&key, b"aad", "hello 世界".as_bytes()).unwrap();
        let pt = aes256gcm_decrypt(&key, b"aad", &iv, &ct).unwrap();
        assert_eq!(pt, "hello 世界".as_bytes());
        assert!(aes256gcm_decrypt(&key, b"other", &iv, &ct).is_err());
    }

    #[test]
    fn aes128_cbc_ecb_roundtrip() {
        let key = b"0123456789abcdef";
        let iv = b"abcdef9876543210";
        let data = b"The quick brown fox jumps over the lazy dog";
        let ct = aes128_cbc_encrypt(key.as_slice(), iv.as_slice(), data).unwrap();
        assert_eq!(aes128_cbc_decrypt(key.as_slice(), iv.as_slice(), &ct).unwrap(), data);
        let ct2 = aes128_ecb_encrypt(key.as_slice(), data).unwrap();
        assert_eq!(aes128_ecb_decrypt(key.as_slice(), &ct2).unwrap(), data);
    }

    #[test]
    fn pbkdf2_known_vector() {
        // RFC 6070 风格向量（SHA-256 变体由 pbkdf2 crate 自测，这里只验证稳定性）
        let k1 = pbkdf2_sha256(b"password", b"salt", 1000, 32);
        let k2 = pbkdf2_sha256(b"password", b"salt", 1000, 32);
        assert_eq!(k1, k2);
        assert_eq!(k1.len(), 32);
    }
}

// ---------------------------------------------------------------------------
// 数据库加密等级 + 密钥保护（DbKeyStore）
// ---------------------------------------------------------------------------

/// 数据库加密等级（设置 → 储存目录 → 数据库加密等级）。
///
/// | 档位 | 库文件 | 凭证列 | 密钥文件 |
/// | --- | --- | --- | --- |
/// | Loose 宽松 | 明文 SQLite | AES-256-GCM | **明文**（换机器/便携用这档） |
/// | Normal 普通（默认） | 明文 SQLite | AES-256-GCM | 用**本机派生密钥**包裹（绑定本机） |
/// | Strict 较为严格 | 明文 SQLite | AES-256-GCM | 用 **Windows DPAPI** 包裹（绑定当前 Windows 用户） |
/// | Strictest 严格 | 整体加密（SQLCipher） | 同上 | DPAPI —— **尚未支持** |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbEncryptionLevel {
    Loose,
    Normal,
    Strict,
    Strictest,
}

impl DbEncryptionLevel {
    pub fn id(&self) -> &'static str {
        match self {
            Self::Loose => "loose",
            Self::Normal => "normal",
            Self::Strict => "strict",
            Self::Strictest => "strictest",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Loose => "宽松",
            Self::Normal => "普通",
            Self::Strict => "较为严格",
            Self::Strictest => "严格",
        }
    }

    pub fn is_supported(&self) -> bool {
        !matches!(self, Self::Strictest)
    }

    pub fn from_id(id: &str) -> Self {
        match id {
            "loose" => Self::Loose,
            "strict" => Self::Strict,
            "strictest" => Self::Strictest,
            _ => Self::Normal,
        }
    }

    pub fn all() -> [Self; 4] {
        [Self::Loose, Self::Normal, Self::Strict, Self::Strictest]
    }
}

pub const KEY_FILE_NAME: &str = "credential.key";
const KEY_PREFIX: &str = "yunx:key:";
/// PBKDF2 迭代次数：与认证备份同一量级（21 万次）。
const PBKDF2_ITERATIONS: u32 = 210_000;
const SALT_BYTES: usize = 16;

/// 宿主注入的 machineGuid（`host_set_machine_id`）；Windows/macOS 上由宿主提供。
static HOST_MACHINE_ID: OnceLock<RwLock<Option<String>>> = OnceLock::new();

pub fn set_host_machine_id(id: &str) {
    let cell = HOST_MACHINE_ID.get_or_init(|| RwLock::new(None));
    if let Ok(mut guard) = cell.write() {
        *guard = Some(id.to_string());
    }
}

/// 当前可用的机器标识：宿主注入 → `YUNX_MACHINE_ID` → 平台原生 MachineGuid/UUID
/// （Linux `/etc/machine-id`；Windows 注册表；macOS IOPlatformUUID）。
/// 读不到返回 None（= 暂时不可用，调用方绝不能据此换主密钥）。
pub fn machine_guid() -> Option<String> {
    if let Some(cell) = HOST_MACHINE_ID.get()
        && let Ok(guard) = cell.read()
        && let Some(id) = guard.as_ref()
        && !id.is_blank()
    {
        return Some(id.clone());
    }
    if let Ok(id) = std::env::var("YUNX_MACHINE_ID")
        && !id.is_empty()
    {
        return Some(id);
    }
    platform_machine_guid()
}

/// 平台原生机器标识（宿主未注入、环境变量未设时的兜底；命令执行失败返回 None）。
fn platform_machine_guid() -> Option<String> {
    use std::process::Command;
    let make_cmd = |program: &str| {
        // Windows 分支才会 creation_flags（变更 c）；Unix 下无变更，压掉 unused_mut
        #[allow(unused_mut)]
        let mut c = Command::new(program);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            c.creation_flags(CREATE_NO_WINDOW);
        }
        c
    };
    if cfg!(target_os = "linux") {
        let id = std::fs::read_to_string("/etc/machine-id").ok()?;
        let id = id.trim().to_string();
        return (!id.is_empty()).then_some(id);
    }
    if cfg!(target_os = "windows") {
        // reg query HKLM\SOFTWARE\Microsoft\Cryptography /v MachineGuid
        let out = make_cmd("reg")
            .args(["query", r"HKLM\SOFTWARE\Microsoft\Cryptography", "/v", "MachineGuid"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let guid = text
            .lines()
            .find_map(|l| {
                let l = l.trim();
                l.starts_with("MachineGuid").then(|| {
                    l.split_whitespace()
                        .last()
                        .unwrap_or("")
                        .to_string()
                })
            })?
            .to_string();
        return (!guid.is_empty()).then_some(guid);
    }
    if cfg!(target_os = "macos") {
        // ioreg -rd1 -c IOPlatformExpertDevice → "IOPlatformUUID" = "xxxx"
        let out = make_cmd("ioreg")
            .args(["-rd1", "-c", "IOPlatformExpertDevice"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let uuid = text
            .lines()
            .find_map(|l| {
                let idx = l.find("IOPlatformUUID")?;
                let rest = &l[idx..];
                let value = rest.split('=').nth(1)?;
                Some(value.trim().trim_matches('"').to_string())
            })?;
        return (!uuid.is_empty()).then_some(uuid);
    }
    None
}

trait StrBlank {
    fn is_blank(&self) -> bool;
}

impl StrBlank for String {
    fn is_blank(&self) -> bool {
        self.trim().is_empty()
    }
}

/// Rust 侧当前指纹：`yunx-desktop|<os>|<arch>|<machineGuid>`。
fn current_fingerprint() -> CipherResult<String> {
    let guid = machine_guid().ok_or_else(|| "暂时读不到 MachineGuid，本次不做密钥解包（下次会重试）".to_string())?;
    Ok(format!("yunx-desktop|{}|{}|{}", rust_os_name(), rust_arch(), guid))
}

fn rust_os_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        std::env::consts::OS
    }
}

fn rust_arch() -> &'static str {
    std::env::consts::ARCH
}

/// Java 旧版（Kotlin core）的 `os.name|os.arch` 组合：迁移来的密钥文件按这些指纹轮流试。
fn legacy_java_fingerprints(guid: &str) -> Vec<String> {
    let pairs = [
        ("Linux", "amd64"),
        ("Linux", "aarch64"),
        ("Windows 11", "amd64"),
        ("Windows 10", "amd64"),
        ("Mac OS X", "aarch64"),
        ("Mac OS X", "x86_64"),
    ];
    pairs
        .iter()
        .map(|(os, arch)| format!("yunx-desktop|{os}|{arch}|{guid}"))
        .collect()
}

pub struct DbKeyStore;

impl DbKeyStore {
    /// 密钥文件位置：数据库目录优先，其次数据根目录（只读回退，兼容老版本）。
    pub fn key_file(db_dir: &Path, legacy_data_dir: &Path) -> PathBuf {
        let primary = db_dir.join(KEY_FILE_NAME);
        if primary.exists() {
            return primary;
        }
        let legacy = legacy_data_dir.join(KEY_FILE_NAME);
        if legacy.exists() && !context::same_dir(&legacy, &primary) {
            legacy
        } else {
            primary
        }
    }

    /// 该文件里的密钥是否是「包裹过的」（老版本是裸字节）。
    pub fn is_wrapped(file: &Path) -> bool {
        let Ok(bytes) = std::fs::read(file) else {
            return false;
        };
        bytes.len() < 4096
            && String::from_utf8_lossy(&bytes).starts_with(KEY_PREFIX)
    }

    /// 读取主密钥（必要时按档位解包）。文件不存在时生成一把新密钥并按档位包裹落盘。
    pub fn load_or_create(file: &Path, level: DbEncryptionLevel) -> CipherResult<Vec<u8>> {
        if file.exists() {
            let raw = std::fs::read(file).map_err(|e| format!("读取密钥文件失败: {e}"))?;
            if !Self::is_wrapped(file) {
                if raw.len() != 32 {
                    return Err("invalid credential key file".into());
                }
                return Ok(raw);
            }
            let text = String::from_utf8(raw).map_err(|_| "密钥文件不是合法 UTF-8".to_string())?;
            return Self::unwrap(&text, level);
        }
        let fresh = random_bytes(32);
        if let Some(parent) = file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        Self::write_wrap_atomically(file, &fresh, level)?;
        Ok(fresh)
    }

    /// 切换加密等级：解包出主密钥 → 按新档位重新包裹 → 原子替换。
    /// 先解包成功再写，任何失败都保持原文件不动。
    pub fn switch_level(file: &Path, from: DbEncryptionLevel, to: DbEncryptionLevel) -> CipherResult<()> {
        if !to.is_supported() {
            return Err(format!("该加密等级暂未支持：{}", to.label()));
        }
        let key = Self::load_or_create(file, from)?;
        Self::write_wrap_atomically(file, &key, to)
    }

    /// 按档位解包；失败时抛出（调用方据此提示并保持现档位）。
    pub fn unwrap(wrapped: &str, level: DbEncryptionLevel) -> CipherResult<Vec<u8>> {
        let body = wrapped.strip_prefix(KEY_PREFIX).ok_or("未知的密钥封装格式")?;
        let actual = if body.starts_with("mk:v1:") {
            DbEncryptionLevel::Normal
        } else if body.starts_with("dpapi:v1:") {
            DbEncryptionLevel::Strict
        } else {
            return Err("未知的密钥封装格式".into());
        };
        let _ = level; // 封装格式自带标识，按文件实际格式解包即可
        let key = match actual {
            DbEncryptionLevel::Normal => Self::unwrap_machine_key(body.strip_prefix("mk:v1:").unwrap_or(body))?,
            _ => return Err("DPAPI 仅在 Windows 上可用".into()),
        };
        if key.len() != 32 {
            return Err("invalid credential key length".into());
        }
        Ok(key)
    }

    /// 按档位包裹并落盘：先写临时文件 → 立刻读回验证 → 原子替换。
    fn write_wrap_atomically(file: &Path, key: &[u8], level: DbEncryptionLevel) -> CipherResult<()> {
        let content: Vec<u8> = match level {
            DbEncryptionLevel::Loose => key.to_vec(),
            DbEncryptionLevel::Normal => Self::wrap_machine_key(key)?.into_bytes(),
            DbEncryptionLevel::Strict => return Err("DPAPI 仅在 Windows 上可用".into()),
            DbEncryptionLevel::Strictest => return Err("严格档需要 SQLCipher 支持，暂未实现".into()),
        };
        if let Some(parent) = file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = file.with_extension("tmp");
        std::fs::write(&tmp, &content).map_err(|e| format!("写密钥临时文件失败: {e}"))?;
        if level != DbEncryptionLevel::Loose {
            let check = Self::unwrap(&String::from_utf8_lossy(&content), level)?;
            if check != key {
                return Err("密钥回读校验失败".into());
            }
        }
        std::fs::rename(&tmp, file).map_err(|e| format!("密钥原子替换失败: {e}"))
    }

    /// 普通档：机器派生密钥 + AES-GCM 包裹。
    /// 解包时先试当前 Rust 指纹，再轮流试 Java 旧指纹（迁移的 Java DB 无缝解包）。
    fn wrap_machine_key(key: &[u8]) -> CipherResult<String> {
        let salt = random_bytes(SALT_BYTES);
        let fp = current_fingerprint()?;
        let kek = pbkdf2_sha256(fp.as_bytes(), &salt, PBKDF2_ITERATIONS, 32);
        let (iv, ct) = aes256gcm_encrypt(&kek, &[], key)?;
        Ok(format!("{KEY_PREFIX}mk:v1:{}:{}:{}", b64_encode(&salt), b64_encode(&iv), b64_encode(&ct)))
    }

    fn unwrap_machine_key(body: &str) -> CipherResult<Vec<u8>> {
        let parts: Vec<&str> = body.split(':').collect();
        if parts.len() != 3 {
            return Err("malformed machine-key blob".into());
        }
        let salt = b64_decode(parts[0])?;
        let iv = b64_decode(parts[1])?;
        let ct = b64_decode(parts[2])?;
        let fingerprints = {
            let mut fps = vec![current_fingerprint()?];
            if let Some(guid) = machine_guid() {
                fps.extend(legacy_java_fingerprints(&guid));
            }
            fps
        };
        let mut last_err = "无法解包机器密钥".to_string();
        for fp in fingerprints {
            let kek = pbkdf2_sha256(fp.as_bytes(), &salt, PBKDF2_ITERATIONS, 32);
            if let Ok(pt) = aes256gcm_decrypt(&kek, &[], &iv, &ct) {
                return Ok(pt);
            }
            last_err = format!("机器指纹 {} 解包失败", fp);
        }
        Err(last_err)
    }
}

#[cfg(test)]
mod keystore_tests {
    use super::*;

    #[test]
    fn loose_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(KEY_FILE_NAME);
        let k1 = DbKeyStore::load_or_create(&file, DbEncryptionLevel::Loose).unwrap();
        let k2 = DbKeyStore::load_or_create(&file, DbEncryptionLevel::Loose).unwrap();
        assert_eq!(k1, k2);
        assert_eq!(k1.len(), 32);
        assert!(!DbKeyStore::is_wrapped(&file));
    }

    #[test]
    fn normal_wrap_roundtrip_with_injected_guid() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(KEY_FILE_NAME);
        set_host_machine_id("test-guid-1234");
        let k1 = DbKeyStore::load_or_create(&file, DbEncryptionLevel::Normal).unwrap();
        assert!(DbKeyStore::is_wrapped(&file));
        let k2 = DbKeyStore::load_or_create(&file, DbEncryptionLevel::Normal).unwrap();
        assert_eq!(k1, k2);
        // 切档 loose → normal 再切回
        DbKeyStore::switch_level(&file, DbEncryptionLevel::Normal, DbEncryptionLevel::Loose).unwrap();
        let k3 = DbKeyStore::load_or_create(&file, DbEncryptionLevel::Loose).unwrap();
        assert_eq!(k1, k3);
    }
}

// ---------------------------------------------------------------------------
// 凭证列加密（FileCredentialCipher / CredentialDecoder）
// ---------------------------------------------------------------------------

const CIPHER_PREFIX: &str = "yunx:v1:";

/// 凭证加密器：AES-256-GCM，AAD = purpose，格式 `yunx:v1:<iv b64>:<ct b64>`。
/// 主密钥为 `<数据库目录>/credential.key`（按加密档位包裹，见 DbKeyStore）。
#[derive(Clone)]
pub struct FileCredentialCipher {
    // 惰性密钥：读失败记下错误，encrypt/decrypt 时再报
    key: Arc<OnceLock<Result<Vec<u8>, String>>>,
}

impl Default for FileCredentialCipher {
    fn default() -> Self {
        Self::new()
    }
}

impl FileCredentialCipher {
    pub fn new() -> Self {
        Self {
            key: Arc::new(OnceLock::new()),
        }
    }

    /// 在指定目录上构建（测试隔离：不触碰全局 context）。
    pub fn at_dirs(db_dir: &Path, data_dir: &Path, level: DbEncryptionLevel) -> Self {
        let key_file = DbKeyStore::key_file(db_dir, data_dir);
        let cipher = Self::new();
        // 预热密钥（对齐 Kotlin lazy 语义：首次使用时加载；失败按 #179 口径重试/换钥）
        let _ = cipher.load_key(&key_file, level);
        cipher
    }

    fn load_key(&self, key_file: &Path, level: DbEncryptionLevel) -> Result<Vec<u8>, String> {
        self.key
            .get_or_init(|| load_key_with_retry(key_file, level))
            .clone()
    }

    fn key(&self) -> Result<Vec<u8>, String> {
        self.key
            .get_or_init(|| {
                let dirs = context::ctx();
                let level = DbEncryptionManager::current_level();
                let file = DbKeyStore::key_file(&dirs.db_dir, &dirs.data_dir);
                load_key_with_retry(&file, level)
            })
            .clone()
    }

    pub fn encrypt(&self, plaintext: &str, purpose: &str) -> CipherResult<String> {
        let key = self.key()?;
        let (iv, ct) = aes256gcm_encrypt(&key, purpose.as_bytes(), plaintext.as_bytes())?;
        Ok(format!("{CIPHER_PREFIX}{}:{}", b64_encode(&iv), b64_encode(&ct)))
    }

    pub fn decrypt(&self, stored: &str, purpose: &str) -> CipherResult<String> {
        let body = stored
            .strip_prefix(CIPHER_PREFIX)
            .ok_or("stored value is not encrypted")?;
        let parts: Vec<&str> = body.split(':').collect();
        if parts.len() != 2 {
            return Err("malformed encrypted value".into());
        }
        let iv = b64_decode(parts[0])?;
        let ct = b64_decode(parts[1])?;
        let key = self.key()?;
        let pt = aes256gcm_decrypt(&key, purpose.as_bytes(), &iv, &ct)?;
        String::from_utf8(pt).map_err(|_| "解密结果不是合法 UTF-8".to_string())
    }

    pub fn is_encrypted(stored: &str) -> bool {
        stored.starts_with(CIPHER_PREFIX)
    }
}

/// 读取主密钥；**只有确认密钥彻底不可恢复时才换新密钥**（对齐上游 #179）。
fn load_key_with_retry(key_file: &Path, level: DbEncryptionLevel) -> Result<Vec<u8>, String> {
    if let Ok(k) = DbKeyStore::load_or_create(key_file, level) {
        return Ok(k);
    }
    match DbKeyStore::load_or_create(key_file, level) {
        Ok(k) => Ok(k),
        Err(err) => {
            // 暂时不可用（IO 失败 / 机器标识临时缺失）：直接向上抛，不换密钥、不动文件
            if err.contains("MachineGuid") || err.contains("读取密钥文件失败") || err.contains("写密钥临时文件失败") {
                return Err(err);
            }
            // 确实解不开（换机器 / 封装格式损坏）：旧密钥已废，换新（旧文件保留为 .unreadable）
            let _ = std::fs::rename(key_file, key_file.with_extension("unreadable"));
            DbKeyStore::load_or_create(key_file, level)
        }
    }
}

/// 公开的凭证解密入口（download_get_link 等场景）：解密失败返回 None，不抛异常。
pub fn credential_try_decrypt(stored: &str, purpose: &str) -> Option<String> {
    if !FileCredentialCipher::is_encrypted(stored) {
        return None;
    }
    FileCredentialCipher::new().decrypt(stored, purpose).ok()
}

// ---------------------------------------------------------------------------
// DbEncryptionManager
// ---------------------------------------------------------------------------

pub struct DbEncryptionManager;

impl DbEncryptionManager {
    /// 当前档位（读偏好；缺失/非法值一律回落到「普通」）。
    pub fn current_level() -> DbEncryptionLevel {
        DbEncryptionLevel::from_id(&kv::named("settings").get_or("db_encryption_level", "normal"))
    }

    /// 密钥文件位置（与 FileCredentialCipher 用的是同一处）。
    pub fn key_file() -> PathBuf {
        let dirs = context::ctx();
        DbKeyStore::key_file(&dirs.db_dir, &dirs.data_dir)
    }

    /// 密钥文件里的封装格式对应的档位（文件不存在时返回 None）。
    pub fn wrapped_level() -> Option<DbEncryptionLevel> {
        let file = Self::key_file();
        if !file.is_file() || !DbKeyStore::is_wrapped(&file) {
            return None;
        }
        let text = std::fs::read_to_string(&file).ok()?;
        if text.contains(":mk:v1:") {
            Some(DbEncryptionLevel::Normal)
        } else if text.contains(":dpapi:v1:") {
            Some(DbEncryptionLevel::Strict)
        } else {
            None
        }
    }

    /// **实际**生效的档位：密钥文件已存在时以文件里的封装格式为准；否则用偏好里的档位。
    pub fn effective_level() -> DbEncryptionLevel {
        let file = Self::key_file();
        if !file.is_file() {
            return Self::current_level();
        }
        Self::wrapped_level().unwrap_or(DbEncryptionLevel::Loose)
    }

    /// 切换档位。失败时保持原档位与原密钥文件不变。返回实际的旧档位（无密钥文件时 None）。
    pub fn switch_to(target: DbEncryptionLevel) -> CipherResult<Option<DbEncryptionLevel>> {
        if !target.is_supported() {
            return Err(format!("「{}」档需要 SQLCipher 原生库，暂未支持", target.label()));
        }
        let settings = kv::named("settings");
        let previous = DbEncryptionLevel::from_id(&settings.get_or("db_encryption_level", "normal"));
        let file = Self::key_file();
        let actual = Self::wrapped_level().unwrap_or(previous);
        DbKeyStore::switch_level(&file, actual, target)?;
        settings.put("db_encryption_level", target.id());
        Ok(if actual != previous { Some(actual) } else { Some(previous) })
    }
}

// ---------------------------------------------------------------------------
// StorageMigrator（储存目录搬迁）
// ---------------------------------------------------------------------------

/// 搬迁结果：拷贝的文件数 / 字节数，以及被跳过（占用、读不到）的文件。
#[derive(Debug, Clone, Default)]
pub struct MigrateReport {
    pub copied_files: i32,
    pub copied_bytes: i64,
    pub skipped: Vec<String>,
}

const DB_FILES: [&str; 3] = ["yunx.db", "yunx.db-wal", "yunx.db-shm"];

/// 缓存目录里属于本应用的顶层目录。
const OWNED_CACHE_DIRS: [&str; 5] = ["download_tmp", "merge", "jcef", "jcef-bundle", "logs"];
/// 缓存目录里属于本应用的顶层条目名前缀。
const OWNED_CACHE_PREFIXES: [&str; 4] = ["browser-cookies-", "ff-cookies-", "ffmpeg-download-", "jcef.crashed-"];
const JCEF_RUNNING_MARKER: &str = ".yunx-jcef-running";

/// 该顶层条目是否由本应用创建（共享位置只搬自己的条目；旧缓存目录整删前的安全判断）。
pub fn is_owned_cache_entry(name: &str) -> bool {
    OWNED_CACHE_DIRS.contains(&name)
        || name == JCEF_RUNNING_MARKER
        || OWNED_CACHE_PREFIXES.iter().any(|p| name.starts_with(p))
}

pub struct StorageMigrator;

impl StorageMigrator {
    /// 目标目录是否可写（真正写一个探针文件）。不可写时返回原因文本。
    pub fn check_writable(target: &Path) -> Option<String> {
        if !target.exists() && std::fs::create_dir_all(target).is_err() {
            return Some(format!("无法创建目录：{}", target.display()));
        }
        if !target.is_dir() {
            return Some(format!("目标不是目录：{}", target.display()));
        }
        let probe = target.join(".yunx-write-test");
        // 成功（写+删都成功）返回 None；失败返回原因文本
        (|| -> Option<String> {
            if let Err(e) = std::fs::write(&probe, "ok") {
                return Some(format!("该目录不可写：{}（{e}）", target.display()));
            }
            let _ = std::fs::remove_file(&probe);
            None
        })()
    }

    /// 数据库目标是否可用：已存在 `yunx.db` 时返回错误文本（拒绝覆盖另一套数据）。
    pub fn check_database_target(target: &Path) -> Option<String> {
        if target.join("yunx.db").is_file() {
            return Some("目标目录已存在数据库文件（yunx.db），请换一个空目录，或先在资源管理器里把它移走".into());
        }
        Self::check_writable(target)
    }

    /// 把数据库目录从 source 搬到 target（拷贝；旧文件由下次启动清理）。
    pub fn migrate_database(source: &Path, target: &Path) -> CipherResult<MigrateReport> {
        Self::checkpoint_wal(source);
        let report = Self::copy_database_files(source, target)?;
        if !target.join("yunx.db").is_file() {
            return Err("拷贝后未在目标目录找到 yunx.db".into());
        }
        Ok(report)
    }

    /// 把缓存目录从 source 整棵搬到 target（拷贝；旧目录由下次启动删除）。
    pub fn migrate_cache(source: &Path, target: &Path) -> CipherResult<MigrateReport> {
        let only_owned = Self::is_shared_location(source);
        Self::copy_tree(source, target, &["jcef-bundle"], only_owned)
    }

    /// 目录是否是「共享位置」：盘符根或用户主目录 —— 从不专属本应用。
    fn is_shared_location(dir: &Path) -> bool {
        let Ok(canonical) = dir.canonicalize() else {
            return false;
        };
        if canonical.parent().is_none() {
            return true;
        }
        if let Some(home) = dirs::home_dir()
            && let Ok(home) = home.canonicalize()
            && home == canonical
        {
            return true;
        }
        false
    }

    /// 把 WAL 落盘：避免拷贝时主库文件落后于 WAL。失败不抛（仍会把 -wal 一起拷过去兜底）。
    fn checkpoint_wal(db_dir: &Path) {
        let db_file = db_dir.join("yunx.db");
        if !db_file.is_file() {
            return;
        }
        let _ = crate::db::checkpoint_wal_at(&db_file);
    }

    fn copy_database_files(source: &Path, target: &Path) -> CipherResult<MigrateReport> {
        std::fs::create_dir_all(target).map_err(|e| e.to_string())?;
        let mut report = MigrateReport::default();
        for name in DB_FILES.iter().chain(std::iter::once(&KEY_FILE_NAME)) {
            let src = source.join(name);
            if !src.is_file() {
                continue;
            }
            let dst = target.join(name);
            match std::fs::copy(&src, &dst) {
                Ok(bytes) => {
                    report.copied_files += 1;
                    report.copied_bytes += bytes as i64;
                }
                Err(_) => report.skipped.push(name.to_string()),
            }
        }
        Ok(report)
    }

    /// 递归拷贝目录树；单个文件失败只记跳过，不中断整体搬迁。
    /// 目标在源内部时先对源做快照再拷贝，并把目标子树整棵跳过（防自我递归）。
    fn copy_tree(source: &Path, target: &Path, skip_top_level: &[&str], only_owned: bool) -> CipherResult<MigrateReport> {
        std::fs::create_dir_all(target).map_err(|e| e.to_string())?;
        let mut report = MigrateReport::default();
        let source_dir = source.canonicalize().ok();
        let target_dir = target.canonicalize().ok();
        let target_inside_source = match (&source_dir, &target_dir) {
            (Some(s), Some(t)) => t.starts_with(s),
            _ => false,
        };
        // 快照（遍历期间新写出的文件不会进入本次搬迁）
        let mut snapshot: Vec<PathBuf> = Vec::new();
        let top = std::fs::read_dir(source).map_err(|e| e.to_string())?;
        for entry in top.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if only_owned && !is_owned_cache_entry(&name) {
                continue;
            }
            collect_tree(&entry.path(), &mut snapshot);
        }
        for src in snapshot {
            let rel = source_dir
                .as_ref()
                .and_then(|s| src.strip_prefix(s).ok().map(|r| r.to_path_buf()));
            let Some(rel) = rel else { continue };
            let rel_str = rel.to_string_lossy().to_string();
            if rel_str.is_empty() || rel_str.starts_with("..") {
                continue;
            }
            // 自愈目录整棵跳过（按路径首组件比较，Windows 反斜杠分隔也能命中）
            let top_component = rel.components().next();
            if skip_top_level.iter().any(|s| {
                top_component
                    .is_some_and(|c| c.as_os_str() == std::ffi::OsStr::new(*s))
            }) {
                continue;
            }
            // 目标自身及其内容：跳过（只可能在「目标位于源内部」时出现）
            if target_inside_source
                && let Some(t) = &target_dir
                && let Ok(sp) = src.canonicalize()
                && sp.starts_with(t)
            {
                continue;
            }
            let dst = target.join(&rel);
            if src.is_dir() {
                let _ = std::fs::create_dir_all(&dst);
                continue;
            }
            match std::fs::copy(&src, &dst) {
                Ok(bytes) => {
                    report.copied_files += 1;
                    report.copied_bytes += bytes as i64;
                }
                Err(_) => report.skipped.push(rel_str),
            }
        }
        Ok(report)
    }
}

fn collect_tree(path: &Path, out: &mut Vec<PathBuf>) {
    out.push(path.to_path_buf());
    if path.is_dir()
        && let Ok(entries) = std::fs::read_dir(path)
    {
        for entry in entries.flatten() {
            collect_tree(&entry.path(), out);
        }
    }
}

/// 当前 misc KV 里的「旧位置待清理」标记（engine 的 storage_migrate_db 用）。
pub fn migrated_from_markers() -> (Option<String>, Option<String>) {
    let misc = context::misc_store();
    let db = misc.get(context::KEY_DB_MIGRATED_FROM).filter(|s| !s.trim().is_empty());
    let cache = misc.get(context::KEY_CACHE_MIGRATED_FROM).filter(|s| !s.trim().is_empty());
    (db, cache)
}
