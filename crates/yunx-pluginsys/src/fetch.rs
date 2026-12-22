use std::time::Duration;

use encoding_rs::{BIG5, GB18030};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

const DESKTOP_CHROME_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const FETCH_MAX_BODY: usize = 8 << 20;
const FETCH_SNIFF_LEN: usize = 1024;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FetchResult {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: String,
}

pub fn http_fetch(url: &str) -> Result<FetchResult, String> {
    http_fetch_with_options(url, false)
}

pub fn http_fetch_with_options(url: &str, ignore_ssl: bool) -> Result<FetchResult, String> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(format!("yunx_fetch 仅支持 http/https: {url}"));
    }
    let client = Client::builder()
        .timeout(FETCH_TIMEOUT)
        .danger_accept_invalid_certs(ignore_ssl)
        .build()
        .map_err(|e| format!("构造 HTTP 客户端失败: {e}"))?;
    let resp = client
        .get(url)
        .header("User-Agent", DESKTOP_CHROME_UA)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Language", "zh-CN,zh;q=0.9")
        .send()
        .map_err(|e| format!("请求失败: {e}"))?;

    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let mut headers = HashMap::new();
    for (k, v) in resp.headers() {
        if let Ok(s) = v.to_str() {
            headers.insert(k.as_str().to_ascii_lowercase(), s.to_string());
        }
    }
    let bytes = resp.bytes().map_err(|e| format!("读响应失败: {e}"))?;
    if bytes.len() > FETCH_MAX_BODY {
        return Err(format!("响应超过 {}MB 上限", FETCH_MAX_BODY >> 20));
    }
    let body = decode_to_utf8(&bytes, &content_type);
    Ok(FetchResult {
        status,
        headers,
        body,
    })
}

pub fn decode_to_utf8(raw: &[u8], content_type: &str) -> String {
    let data = if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        &raw[3..]
    } else {
        raw
    };
    let charset = extract_charset(content_type).or_else(|| {
        let sniff_len = data.len().min(FETCH_SNIFF_LEN);
        let head = String::from_utf8_lossy(&data[..sniff_len]);
        extract_charset(&head)
    });
    if let Some(cs) = charset {
        match cs.trim().to_ascii_lowercase().as_str() {
            "gb2312" | "gbk" | "gb18030" => {
                let (cow, _, _) = GB18030.decode(data);
                return cow.into_owned();
            }
            "big5" | "big5-hkscs" => {
                let (cow, _, _) = BIG5.decode(data);
                return cow.into_owned();
            }
            _ => {}
        }
    }
    String::from_utf8_lossy(data).into_owned()
}

fn extract_charset(hay: &str) -> Option<String> {
    let lower = hay.to_ascii_lowercase();
    let idx = lower.find("charset")?;
    let rest = hay[idx + "charset".len()..].trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let rest = rest.trim_start_matches(['"', '\'']);
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .unwrap_or(rest.len());
    let name = &rest[..end];
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}
