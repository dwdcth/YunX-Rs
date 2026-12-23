use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use base64::Engine;
use url::Url;

const MAX_FETCH_SIZE: u64 = 64 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Ftp,
    Ftps,
    Sftp,
    Magnet,
    Torrent,
    Metalink,
    Http,
    Invalid,
}

#[derive(Debug, Clone)]
pub struct Classification {
    pub kind: Kind,
    pub url: String,
    pub name: String,
    pub torrent_data: Vec<u8>,
    pub metalink_data: Vec<u8>,
    pub err: String,
}

impl Classification {
    fn error(msg: impl Into<String>) -> Self {
        Self {
            kind: Kind::Invalid,
            url: String::new(),
            name: String::new(),
            torrent_data: Vec::new(),
            metalink_data: Vec::new(),
            err: msg.into(),
        }
    }
}

/// Decode private Chinese downloader wrapper links (`thunder://`, `flashget://`, `qqdl://`).
/// Returns `Ok(None)` if `raw` does not use a wrapper scheme, `Ok(Some(decoded_url))` on success,
/// or `Err(reason)` if a wrapper scheme is malformed. Recursively unwraps up to 3 layers.
pub fn decode_private_link(raw: &str) -> Result<Option<String>, String> {
    let mut current = raw.trim().to_string();
    let mut decoded_any = false;
    for _ in 0..3 {
        let next = if let Some(rest) = strip_prefix_ci(&current, "thunder://") {
            let bytes = decode_lenient_base64(rest)?;
            let text = decode_bytes_utf8_or_gb18030(&bytes);
            let inner = text.trim();
            let stripped = inner
                .strip_prefix("AA")
                .and_then(|s| s.strip_suffix("ZZ"))
                .ok_or_else(|| "无效的 thunder:// 链接（缺少 AA/ZZ 标记）".to_string())?;
            stripped.trim().to_string()
        } else if let Some(rest) = strip_prefix_ci(&current, "flashget://") {
            let body = rest.split('&').next().unwrap_or(rest);
            let bytes = decode_lenient_base64(body)?;
            let text = decode_bytes_utf8_or_gb18030(&bytes);
            let inner = text.trim();
            let stripped = strip_prefix_ci(inner, "[FLASHGET]")
                .and_then(|s| strip_suffix_ci(s, "[FLASHGET]"))
                .ok_or_else(|| "无效的 flashget:// 链接（缺少 [FLASHGET] 标记）".to_string())?;
            stripped.trim().to_string()
        } else if let Some(rest) = strip_prefix_ci(&current, "qqdl://") {
            let bytes = decode_lenient_base64(rest)?;
            decode_bytes_utf8_or_gb18030(&bytes).trim().to_string()
        } else {
            break;
        };
        if next.is_empty() {
            return Err("专用链接解码结果为空".to_string());
        }
        current = next;
        decoded_any = true;
    }
    if !decoded_any {
        return Ok(None);
    }
    let final_lower = current.to_ascii_lowercase();
    if final_lower.starts_with("thunder://")
        || final_lower.starts_with("flashget://")
        || final_lower.starts_with("qqdl://")
    {
        return Err("专用链接嵌套层数过多".to_string());
    }
    Ok(Some(current))
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn strip_suffix_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    if s.len() >= suffix.len() && s[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix) {
        Some(&s[..s.len() - suffix.len()])
    } else {
        None
    }
}

fn decode_lenient_base64(raw: &str) -> Result<Vec<u8>, String> {
    let cleaned: String = raw
        .trim()
        .trim_end_matches('/')
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    let unpadded = cleaned.trim_end_matches('=');
    if unpadded.is_empty() {
        return Err("专用链接 Base64 内容为空".to_string());
    }
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(unpadded)
        .map_err(|e| format!("专用链接 Base64 解码失败: {e}"))
}

fn decode_bytes_utf8_or_gb18030(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let (cow, _, _) = encoding_rs::GB18030.decode(bytes);
    cow.into_owned()
}

pub fn classify(input: &str) -> Classification {
    classify_with_options(input, false)
}

pub fn classify_with_options(input: &str, ignore_ssl: bool) -> Classification {
    let s = input.trim();
    if s.is_empty() {
        return Classification::error("下载链接为空");
    }
    match decode_private_link(s) {
        Ok(Some(unwrapped)) => return classify_with_options(&unwrapped, ignore_ssl),
        Ok(None) => {}
        Err(e) => return Classification::error(e),
    }
    let lower = s.to_ascii_lowercase();

    if lower.starts_with("base64:") {
        return classify_base64(s);
    }

    if lower.starts_with("ftp://") {
        return Classification {
            kind: Kind::Ftp,
            url: s.to_string(),
            name: name_from_url_path(s),
            torrent_data: Vec::new(),
            metalink_data: Vec::new(),
            err: String::new(),
        };
    }
    if lower.starts_with("ftps://") {
        return Classification {
            kind: Kind::Ftps,
            url: s.to_string(),
            name: name_from_url_path(s),
            torrent_data: Vec::new(),
            metalink_data: Vec::new(),
            err: String::new(),
        };
    }
    if lower.starts_with("sftp://") {
        return Classification {
            kind: Kind::Sftp,
            url: s.to_string(),
            name: name_from_url_path(s),
            torrent_data: Vec::new(),
            metalink_data: Vec::new(),
            err: String::new(),
        };
    }
    if lower.starts_with("magnet:") {
        return Classification {
            kind: Kind::Magnet,
            url: s.to_string(),
            name: name_from_magnet(s),
            torrent_data: Vec::new(),
            metalink_data: Vec::new(),
            err: String::new(),
        };
    }
    if lower.starts_with("ed2k:") || lower.starts_with("bc1:") {
        return Classification {
            kind: Kind::Magnet,
            url: s.to_string(),
            name: String::new(),
            torrent_data: Vec::new(),
            metalink_data: Vec::new(),
            err: String::new(),
        };
    }
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return classify_http(s, ignore_ssl);
    }

    let p = Path::new(s);
    if p.is_file() {
        return classify_local_file(p);
    }
    if lower.starts_with("file://")
        && let Ok(u) = Url::parse(s)
        && let Ok(fp) = u.to_file_path()
        && fp.is_file()
    {
        return classify_local_file(&fp);
    }
    Classification::error(
        "不支持的链接类型（支持 http/https/ftp/ftps/sftp/magnet/ed2k/thunder/flashget/qqdl、本地 .torrent/.metalink 文件）",
    )
}

fn classify_base64(s: &str) -> Classification {
    let rest = &s["base64:".len()..];
    let Some((name, b64)) = rest.split_once('|') else {
        return Classification::error("base64: 格式应为 base64:文件名|<base64 内容>");
    };
    if name.is_empty() || b64.is_empty() {
        return Classification::error("base64: 格式应为 base64:文件名|<base64 内容>");
    }
    match base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
        Ok(data) => classify_content(name, data),
        Err(e) => Classification::error(format!("base64 内容解码失败: {e}")),
    }
}

fn classify_local_file(p: &Path) -> Classification {
    match std::fs::read(p) {
        Ok(data) => classify_content(&p.to_string_lossy(), data),
        Err(e) => Classification::error(format!("读取文件失败: {e}")),
    }
}

pub fn classify_content(src: &str, data: Vec<u8>) -> Classification {
    let ext = Path::new(src)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "torrent" => {
            if looks_like_metalink(&data) {
                return Classification {
                    kind: Kind::Metalink,
                    url: String::new(),
                    name: String::new(),
                    torrent_data: Vec::new(),
                    metalink_data: data,
                    err: String::new(),
                };
            }
            if !looks_like_torrent(&data) {
                return Classification::error("不是有效的种子文件");
            }
            let name = crate::bencode::torrent_info(&data)
                .map(|(n, _, _)| n)
                .unwrap_or_default();
            return Classification {
                kind: Kind::Torrent,
                url: String::new(),
                name,
                torrent_data: data,
                metalink_data: Vec::new(),
                err: String::new(),
            };
        }
        "metalink" | "meta4" | "metalink3" => {
            return Classification {
                kind: Kind::Metalink,
                url: String::new(),
                name: String::new(),
                torrent_data: Vec::new(),
                metalink_data: data,
                err: String::new(),
            };
        }
        _ => {}
    }
    if looks_like_torrent(&data) {
        let name = crate::bencode::torrent_info(&data)
            .map(|(n, _, _)| n)
            .unwrap_or_default();
        return Classification {
            kind: Kind::Torrent,
            url: String::new(),
            name,
            torrent_data: data,
            metalink_data: Vec::new(),
            err: String::new(),
        };
    }
    if looks_like_metalink(&data) {
        return Classification {
            kind: Kind::Metalink,
            url: String::new(),
            name: String::new(),
            torrent_data: Vec::new(),
            metalink_data: data,
            err: String::new(),
        };
    }
    Classification::error("无法识别的文件类型（支持 .torrent / .metalink）")
}

fn classify_http(s: &str, ignore_ssl: bool) -> Classification {
    let Ok(u) = Url::parse(s) else {
        return Classification::error("无效的 http 链接");
    };
    if u.host_str().is_none() {
        return Classification::error("无效的 http 链接");
    }
    let path_lower = u.path().to_ascii_lowercase();
    if path_lower.ends_with(".torrent")
        || path_lower.ends_with(".metalink")
        || path_lower.ends_with(".meta4")
    {
        match fetch_bytes(s, ignore_ssl) {
            Ok(data) => return classify_content(u.path(), data),
            Err(e) => return Classification::error(format!("拉取文件失败: {e}")),
        }
    }
    Classification {
        kind: Kind::Http,
        url: s.to_string(),
        name: name_from_url_path(s),
        torrent_data: Vec::new(),
        metalink_data: Vec::new(),
        err: String::new(),
    }
}

/// 拉取 .torrent/.metalink 的复用客户端：按 `ignore_ssl` 两槽 OnceLock 缓存
/// （连接池 Keep-Alive + 合理超时），批量添加任务不再每次重建 TLS 栈；
/// ignore_ssl 翻转时自动换槽，旧槽实例无需失效。
fn fetch_client(ignore_ssl: bool) -> &'static reqwest::blocking::Client {
    static PLAIN: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    static INSECURE: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    let slot = if ignore_ssl { &INSECURE } else { &PLAIN };
    slot.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Duration::from_secs(60))
            .danger_accept_invalid_certs(ignore_ssl)
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new())
    })
}

fn fetch_bytes(raw_url: &str, ignore_ssl: bool) -> Result<Vec<u8>, String> {
    let client = fetch_client(ignore_ssl);
    let resp = client.get(raw_url).send().map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    if resp.content_length().unwrap_or(0) > MAX_FETCH_SIZE {
        return Err("文件超过 64MB 上限".to_string());
    }
    let bytes = resp.bytes().map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_FETCH_SIZE {
        return Err("文件超过 64MB 上限".to_string());
    }
    Ok(bytes.to_vec())
}

pub fn looks_like_torrent(data: &[u8]) -> bool {
    data.first() == Some(&b'd')
        && (data.windows(6).any(|w| w == b"4:info")
            || data.windows(10).any(|w| w == b"8:announce"))
}

pub fn looks_like_metalink(data: &[u8]) -> bool {
    data.windows(9).any(|w| w == b"<metalink")
}

pub fn name_from_url_path(raw_url: &str) -> String {
    let Ok(u) = Url::parse(raw_url) else {
        return String::new();
    };
    let Some(last) = u.path_segments().and_then(|mut s| s.next_back()) else {
        return String::new();
    };
    if last.is_empty() {
        return String::new();
    }
    percent_decode(last)
}

pub fn name_from_magnet(raw_url: &str) -> String {
    if let Ok(u) = Url::parse(raw_url) {
        for (k, v) in u.query_pairs() {
            if k.eq_ignore_ascii_case("dn") && !v.is_empty() {
                return v.into_owned();
            }
        }
    }
    String::new()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Pure helper aligned with frontend `isNormalDownloadLink`.
pub fn is_normal_download_link(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("ftp:")
        || lower.starts_with("ftps:")
        || lower.starts_with("sftp:")
        || lower.starts_with("magnet:")
        || lower.starts_with("ed2k:")
        || lower.starts_with("bc1:")
        || lower.starts_with("thunder:")
        || lower.starts_with("flashget:")
        || lower.starts_with("qqdl:")
    {
        return true;
    }
    let path_part = if lower.starts_with("http://") || lower.starts_with("https://") {
        Url::parse(&lower)
            .ok()
            .map(|u| u.path().to_string())
            .unwrap_or_default()
    } else if lower.contains(':') && !Path::new(s).exists() {
        return false;
    } else {
        lower
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .to_string()
    };
    path_part.ends_with(".torrent")
        || path_part.ends_with(".metalink")
        || path_part.ends_with(".meta4")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_all_supported_schemes() {
        assert_eq!(classify("ftp://host/a%20b.iso").kind, Kind::Ftp);
        assert_eq!(classify("ftp://host/a%20b.iso").name, "a b.iso");
        assert_eq!(classify("ftps://host/x.bin").kind, Kind::Ftps);
        let sftp = classify("sftp://user@host/dir/archive%201.tar.gz");
        assert_eq!(sftp.kind, Kind::Sftp);
        assert_eq!(sftp.name, "archive 1.tar.gz");
        let mag = classify("magnet:?xt=urn:btih:0123456789abcdef&dn=Demo+File");
        assert_eq!(mag.kind, Kind::Magnet);
        assert_eq!(mag.name, "Demo File");
        assert_eq!(classify("ed2k://|file|a.zip|10|abc|/").kind, Kind::Magnet);
        assert_eq!(classify("https://example.com/file.zip").kind, Kind::Http);
        assert_eq!(classify("https://example.com/file.zip").name, "file.zip");
        assert_eq!(classify("thunder://abc").kind, Kind::Invalid);
    }

    #[test]
    fn decodes_thunder_flashget_and_qqdl_links() {
        let enc = |s: &str| base64::engine::general_purpose::STANDARD.encode(s.as_bytes());
        let enc_no_pad = |s: &str| base64::engine::general_purpose::STANDARD_NO_PAD.encode(s.as_bytes());

        // thunder:// wrapping https, ftp, ftps, sftp, magnet, ed2k
        for (inner, want_kind) in [
            ("https://example.com/a.zip", Kind::Http),
            ("ftp://host/b.iso", Kind::Ftp),
            ("ftps://host/c.bin", Kind::Ftps),
            ("sftp://u@host/d.tar.gz", Kind::Sftp),
            ("magnet:?xt=urn:btih:0123456789abcdef&dn=Test", Kind::Magnet),
            ("ed2k://|file|e.zip|10|abc|/", Kind::Magnet),
        ] {
            let wrapped = format!("thunder://{}", enc(&format!("AA{inner}ZZ")));
            let c = classify(&wrapped);
            assert_eq!(c.kind, want_kind, "inner={inner}, err={}", c.err);
            assert_eq!(c.url, inner);
        }

        // Unpadded base64 thunder://
        let unpadded = format!(
            "thunder://{}",
            enc_no_pad("AAhttps://example.com/unpad.binZZ")
        );
        let cu = classify(&unpadded);
        assert_eq!(cu.kind, Kind::Http);
        assert_eq!(cu.url, "https://example.com/unpad.bin");

        // GB18030-encoded Chinese filename in thunder://
        let (gbk_bytes, _, _) =
            encoding_rs::GB18030.encode("AAftp://host/测试文件.mkvZZ");
        let gbk_wrapped = format!(
            "thunder://{}",
            base64::engine::general_purpose::STANDARD.encode(gbk_bytes.as_ref())
        );
        let cg = classify(&gbk_wrapped);
        assert_eq!(cg.kind, Kind::Ftp);
        assert_eq!(cg.url, "ftp://host/测试文件.mkv");
        assert_eq!(cg.name, "测试文件.mkv");

        // flashget:// with trailing &19269
        let fg = format!(
            "flashget://{}&19269",
            enc("[FLASHGET]https://example.com/fg.iso[FLASHGET]")
        );
        let cfg = classify(&fg);
        assert_eq!(cfg.kind, Kind::Http);
        assert_eq!(cfg.url, "https://example.com/fg.iso");

        // qqdl://
        let qq = format!("qqdl://{}", enc("https://example.com/qq.tar.xz"));
        let cqq = classify(&qq);
        assert_eq!(cqq.kind, Kind::Http);
        assert_eq!(cqq.url, "https://example.com/qq.tar.xz");
        assert!(is_normal_download_link(&qq));
        assert!(is_normal_download_link(&fg));
        assert!(is_normal_download_link(&unpadded));
        assert!(is_normal_download_link("sftp://host/f.bin"));
    }
}
