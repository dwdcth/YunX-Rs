//! AcFun 解析器（AcFunParser.kt 的 Rust 移植）。
//!
//! 作品页带 `ajaxpipe=1` 时会直接把 `window.videoInfo` 内嵌在返回的 HTML 里，
//! 从中取到 `currentVideoInfo.ksPlayJson`（一段**再嵌一层的 JSON 字符串**），
//! 其 `adaptationSet[0].representation` 是各清晰度的 m3u8 直链数组。
//!
//! 产出 `is_hls = true` 的媒体：m3u8 分片合并不在这里做，交给 HLS 下载路径。

use std::collections::HashMap;

use serde_json::Value;

use crate::video::{
    UA_CHROME, VideoMedia, VideoMediaKind, VideoParseErrorKind as Kind, VideoParseResult,
    extract_inline_json, get_text, unescape_quotes,
};

const REFERER: &str = "https://www.acfun.cn/";

/// 解析入口（签名冻结：video/mod.rs::parse_video 分发依赖）。
pub async fn parse(url: &str, id: &str, cookie: Option<&str>) -> crate::ApiResult<VideoParseResult> {
    let cookie = cookie.unwrap_or("").trim();
    let request_url = format!("https://www.acfun.cn/v/ac{id}?quickViewId=videoInfo_new&ajaxpipe=1");
    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), UA_CHROME.to_string());
    headers.insert("Referer".to_string(), REFERER.to_string());
    if !cookie.is_empty() {
        headers.insert("Cookie".to_string(), cookie.to_string());
    }
    let html = get_text(&request_url, &headers, "AcFun 视频").await?;

    let raw = extract_inline_json(&html, "window.videoInfo", "</script>").ok_or_else(|| {
        Kind::NotFound.user_message("AcFun 视频信息解析失败（页面里没有 videoInfo，可能已删除）")
    })?;
    let info: Value = parse_video_info_json(&raw)
        .ok_or_else(|| Kind::Unknown.user_message("AcFun 视频信息解析失败（不是合法 JSON）"))?;

    let title = str_of(&info, "title");
    let description = str_of(&info, "description");
    let m3u8_url = pick_m3u8(&info)
        .ok_or_else(|| Kind::Unknown.user_message("AcFun 未取到视频流地址"))?;

    Ok(VideoParseResult {
        platform: Some(crate::video::VideoPlatform::Acfun),
        title: title.clone(),
        author: info
            .get("user")
            .filter(|u| u.is_object())
            .map(|u| str_of(u, "name"))
            .unwrap_or_default(),
        // 参考实现没取封面，这里顺带带上 videoInfo 里的 coverUrl
        cover: str_of(&info, "coverUrl"),
        text: description,
        timestamp_seconds: parse_create_time(&str_of(&info, "createTime")),
        url: url.to_string(),
        medias: vec![VideoMedia {
            url: m3u8_url,
            kind: Some(VideoMediaKind::Video),
            file_name: format!("{}.mp4", file_base(&title, id)),
            is_hls: true,
            headers: media_headers(cookie),
            quality: "720P".to_string(),
            ..Default::default()
        }],
        ..Default::default()
    })
}

/// 解析 `window.videoInfo` 的内嵌 JSON：不同版本的转义层数不同（0/1/2 层），
/// 依次尝试「原文 → 还原 `\\"`→`\"` → 再 `\"`→`"`」，取第一个能解析的。
fn parse_video_info_json(raw: &str) -> Option<Value> {
    let once = raw.replace("\\\\\"", "\\\"");
    let twice = unescape_quotes(&once);
    for candidate in [raw, once.as_str(), twice.as_str()] {
        if let Ok(value) = serde_json::from_str::<Value>(candidate) {
            return Some(value);
        }
    }
    None
}

/// 取某一档 m3u8 地址：直链数组按 4K → 360P 降序排列，固定取第 4 档（≈720P）；
/// 档位不足 4 个时退回首档（画质最高），避免直接抛错。
fn pick_m3u8(info: &Value) -> Option<String> {
    let current = info.get("currentVideoInfo")?;
    // ksPlayJson 正常是字符串（要再解析一次），个别版本直接给对象，两种都兜住
    let ks_play = match current.get("ksPlayJson") {
        Some(v) if v.is_object() => v.clone(),
        _ => serde_json::from_str::<Value>(&str_of(current, "ksPlayJson")).ok()?,
    };
    let representations = ks_play
        .get("adaptationSet")?
        .as_array()?
        .first()?
        .get("representation")?
        .as_array()?;
    let urls: Vec<String> = representations
        .iter()
        .map(|r| str_of(r, "url"))
        .filter(|u| !u.is_empty())
        .collect();
    urls.get(3).or_else(|| urls.first()).cloned()
}

/// `createTime` 一般是 `2024-12-1`（宽松解析）；万一变成毫秒/秒时间戳也能兜住。
fn parse_create_time(value: &str) -> i64 {
    if value.is_empty() {
        return 0;
    }
    if value.chars().all(|c| c.is_ascii_digit()) {
        let Ok(number) = value.parse::<i64>() else { return 0 };
        return if number > 1_000_000_000_000 { number / 1000 } else { number };
    }
    let tz = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .and_then(|t| t.and_local_timezone(tz).single())
        .map(|d| d.timestamp())
        .unwrap_or(0)
}

fn media_headers(cookie: &str) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), UA_CHROME.to_string());
    headers.insert("Referer".to_string(), REFERER.to_string());
    if !cookie.is_empty() {
        headers.insert("Cookie".to_string(), cookie.to_string());
    }
    headers
}

/// 文件名主干：清洗非法字符并截断；标题为空时兜底为「平台_id」。
fn file_base(title: &str, id: &str) -> String {
    let cleaned: String = crate::download::sanitize_name(title).chars().take(80).collect();
    if cleaned.is_empty() {
        format!("AcFun_{id}")
    } else {
        cleaned
    }
}

fn str_of(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && *s != "null")
        .unwrap_or("")
        .to_string()
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_m3u8_fourth_or_first() {
        let urls: Vec<String> = (0..5).map(|i| format!("https://hls/{i}.m3u8")).collect();
        let info = serde_json::json!({
            "currentVideoInfo": {
                "ksPlayJson": serde_json::to_string(&serde_json::json!({
                    "adaptationSet": [{
                        "representation": urls.iter().map(|u| serde_json::json!({"url": u})).collect::<Vec<_>>()
                    }]
                })).unwrap()
            }
        });
        // 4K→360P 降序：第 4 档（下标 3）≈720P
        assert_eq!(pick_m3u8(&info).as_deref(), Some("https://hls/3.m3u8"));
        // 档位不足 4 个：退回首档
        let short = serde_json::json!({
            "currentVideoInfo": {
                "ksPlayJson": serde_json::to_string(&serde_json::json!({
                    "adaptationSet": [{
                        "representation": [{"url": "https://hls/top.m3u8"}, {"url": "https://hls/2.m3u8"}]
                    }]
                })).unwrap()
            }
        });
        assert_eq!(pick_m3u8(&short).as_deref(), Some("https://hls/top.m3u8"));
        assert!(pick_m3u8(&serde_json::json!({})).is_none());
    }

    #[test]
    fn pick_m3u8_accepts_object_ksplay() {
        let info = serde_json::json!({
            "currentVideoInfo": {
                "ksPlayJson": {
                    "adaptationSet": [{"representation": [{"url": "https://hls/obj.m3u8"}]}]
                }
            }
        });
        assert_eq!(pick_m3u8(&info).as_deref(), Some("https://hls/obj.m3u8"));
    }

    #[test]
    fn create_time_parsing() {
        assert_eq!(parse_create_time("2024-12-1"), 1732982400);
        assert_eq!(parse_create_time("1732982400"), 1732982400);
        assert_eq!(parse_create_time("1732982400000"), 1732982400);
        assert_eq!(parse_create_time(""), 0);
        assert_eq!(parse_create_time("垃圾"), 0);
    }

    #[test]
    fn video_info_json_parses_all_escape_layers() {
        let inner = serde_json::to_string(&serde_json::json!({"k": 1})).unwrap();
        // 0 层转义：ksPlayJson 是含转义引号的字符串值（serde 负责正确转义）
        let plain = serde_json::json!({
            "title": "外层",
            "currentVideoInfo": {"ksPlayJson": inner}
        })
        .to_string();
        let info = parse_video_info_json(&plain).unwrap();
        assert_eq!(info["title"], "外层");
        assert!(info["currentVideoInfo"]["ksPlayJson"].is_string());

        // 两层转义：值里每个引号前有一层反斜杠，serde 序列化再叠一层 → JSON 文本 `\\\"`；
        // 还原 `\\"`→`\"` 后才是合法 JSON（Kotlin 原路径）
        let double = inner.replace('"', "\\\"");
        let raw = serde_json::json!({
            "title": "外层",
            "currentVideoInfo": {"ksPlayJson": double}
        })
        .to_string();
        let info = parse_video_info_json(&raw).unwrap();
        assert_eq!(info["title"], "外层");
        assert!(info["currentVideoInfo"]["ksPlayJson"].is_string());
        assert!(parse_video_info_json("not json").is_none());
    }
}
