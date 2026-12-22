//! 微博解析器（WeiboParser.kt 的 Rust 移植）。
//!
//! 三种入参分别对应三条路径：
//! - `status`：wid（如 `P5kWdcfDe`）→ 手机站 JSON 接口 `m.weibo.cn/statuses/show`；
//! - `fid`（如 `1034:5145615399845897`）→ 视频组件接口 `h5.video.weibo.com/api/component`；
//! - `tv`：链接里的 `mid`（纯数字）先 `mid2id` 转成 id，再走 `status` 那条接口。
//!
//! ★ Live Photo：`pics[].videoSrc` 是「会动的那一半」（video.weibo.com 中转链，
//!   实测可下），下载时由 MotionPhotoWriter 与静图合成「动态照片」。

use std::collections::HashMap;

use serde_json::Value;

use crate::video::{
    UA_CHROME, VideoMedia, VideoMediaKind, VideoParseErrorKind as Kind, VideoParseResult,
    http_request, post_body,
};

const REFERER: &str = "https://weibo.com/";

/// 解析入口（签名冻结：video/mod.rs::parse_video 分发依赖）。
pub async fn parse(
    url: &str,
    kind: &str,
    id: &str,
    cookie: Option<&str>,
) -> crate::ApiResult<VideoParseResult> {
    let cookie = cookie.unwrap_or("").trim();
    match kind {
        "status" => parse_weibo_status(url, id, cookie).await,
        // tv 链接的 id 是 mid：先 mid → id，再按 status 处理
        "tv" => parse_weibo_status(url, &mid2id(id), cookie).await,
        "fid" => parse_video_fid(url, id, cookie).await,
        other => Err(Kind::Unsupported.user_message(&format!("不支持的微博链接形态：{other}"))),
    }
}

/// 按 wid 拉手机站 JSON（无 Cookie + 伪装 XHR + **不跟随重定向**）。
async fn parse_weibo_status(url: &str, weibo_id: &str, cookie: &str) -> crate::ApiResult<VideoParseResult> {
    let mut headers = HashMap::new();
    headers.insert("accept".to_string(), "application/json, text/plain, */*".to_string());
    headers.insert("referer".to_string(), format!("https://m.weibo.cn/detail/{weibo_id}"));
    headers.insert("origin".to_string(), "https://m.weibo.cn".to_string());
    headers.insert("x-requested-with".to_string(), "XMLHttpRequest".to_string());
    headers.insert("mweibo-pwa".to_string(), "1".to_string());
    headers.insert("sec-fetch-site".to_string(), "same-origin".to_string());
    headers.insert("sec-fetch-mode".to_string(), "cors".to_string());
    headers.insert("sec-fetch-dest".to_string(), "empty".to_string());
    headers.insert("User-Agent".to_string(), UA_CHROME.to_string());
    if !cookie.is_empty() {
        headers.insert("Cookie".to_string(), cookie.to_string());
    }
    // 加一个时间戳参数，减少被缓存/规则命中的概率（参考实现同款）
    let request_url =
        format!("https://m.weibo.cn/statuses/show?id={weibo_id}&={}", now_millis());

    // ★ 不跟随重定向：跟随的话会被 302 到登录/验证页；不跟随才能稳定拿到接口响应。
    let response = http_request(&request_url, "GET", &headers, None, false).await?;
    match response.status {
        403 | 418 | 429 => {
            return Err(Kind::Blocked.user_message(&format!(
                "微博被风控拦截（HTTP {}），可更换 UA/Referer 或稍后重试",
                response.status
            )));
        }
        404 | 410 => {
            return Err(Kind::NotFound.user_message(&format!(
                "微博内容不存在或已删除（HTTP {}）",
                response.status
            )));
        }
        status if status != 200 => {
            return Err(Kind::Unknown.user_message(&format!(
                "微博数据获取失败（HTTP {status}）"
            )));
        }
        _ => {}
    }
    let content_type = response
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    // 状态 200 但 content-type 不是 JSON，说明被风控换成了验证页/网关页
    if !content_type.contains("application/json") {
        return Err(Kind::Blocked.user_message(&format!(
            "微博接口返回的不是 JSON（content-type: {content_type}），多半被风控拦截"
        )));
    }
    let json: Value = serde_json::from_str(&response.body)
        .map_err(|e| Kind::Unknown.user_message(&format!("微博返回数据解析失败：{e}")))?;
    let data = json
        .get("data")
        .filter(|d| d.is_object())
        .ok_or_else(|| Kind::NotFound.user_message("微博内容不存在或已删除"))?;
    build_weibo_data(url, data, cookie, true)
}

/// 按 fid 拉视频组件接口。
async fn parse_video_fid(url: &str, id: &str, cookie: &str) -> crate::ApiResult<VideoParseResult> {
    let req_url = format!("https://h5.video.weibo.com/api/component?page=/show/{id}");
    let mut headers = HashMap::new();
    headers.insert("Referer".to_string(), format!("https://h5.video.weibo.com/show/{id}"));
    headers.insert("User-Agent".to_string(), UA_CHROME.to_string());
    if !cookie.is_empty() {
        headers.insert("Cookie".to_string(), cookie.to_string());
    }
    // 参考实现把整段 JSON 塞在名为 data 的表单字段里
    let form = format!(r#"data={{"Component_Play_Playinfo":{{"oid":"{id}"}}}}"#);
    headers.insert("Content-Type".to_string(), "application/x-www-form-urlencoded".to_string());
    let text = post_body(&req_url, &form, &headers, "微博视频").await?;

    let json: Value = serde_json::from_str(&text)
        .map_err(|e| Kind::Unknown.user_message(&format!("微博视频接口返回数据解析失败：{e}")))?;
    let data = json
        .get("data")
        .and_then(|d| d.get("Component_Play_Playinfo"))
        .filter(|d| d.is_object())
        .ok_or_else(|| Kind::NotFound.user_message("微博视频数据为空（作品可能已删除）"))?;

    let media_headers = media_headers(cookie);
    let title = str_of(data, "title");
    let base = file_base(&title, id);
    let cover = https_url(&str_of(data, "cover_image"));

    let mut medias: Vec<VideoMedia> = Vec::new();
    // urls 是「码率 → 直链」的字典，第一条码率最高（stream_url 才是最低码率兜底）
    let urls = data.get("urls").filter(|u| u.is_object());
    let video_url = urls
        .and_then(|u| u.as_object().and_then(|m| m.values().find_map(|v| v.as_str())))
        .map(https_url)
        .unwrap_or_else(|| https_url(&str_of(data, "stream_url")));
    if !video_url.is_empty() {
        medias.push(VideoMedia {
            url: video_url,
            kind: Some(VideoMediaKind::Video),
            file_name: format!("{base}.mp4"),
            headers: media_headers,
            ..Default::default()
        });
    }

    let user = data.get("reward").and_then(|r| r.get("user")).filter(|u| u.is_object());
    Ok(VideoParseResult {
        platform: Some(crate::video::VideoPlatform::Weibo),
        title,
        author: user.map(|u| str_of(u, "name")).unwrap_or_default(),
        avatar: user.map(|u| str_of(u, "profile_image_url")).unwrap_or_default(),
        cover,
        text: clean_fid_text(&str_of(data, "text")),
        timestamp_seconds: parse_real_date(&str_of(data, "real_date")),
        url: url.to_string(),
        medias,
        ..Default::default()
    })
}

/// 按参考实现 `build_weibo_data` 组装结果。
/// 转发微博：外层**没有任何媒体**时，直接用一层被转发内容作为结果（只取一层避免无限递归）。
fn build_weibo_data(
    url: &str,
    data: &Value,
    cookie: &str,
    allow_retweet: bool,
) -> crate::ApiResult<VideoParseResult> {
    let media_headers = media_headers(cookie);
    let page_info = data.get("page_info").filter(|p| p.is_object());
    let title = page_info.map(|p| str_of(p, "title")).unwrap_or_default();
    let base = file_base(&title, &url_weibo_id(url));

    let mut medias: Vec<VideoMedia> = Vec::new();
    let video_url = weibo_video_url(page_info);
    if !video_url.is_empty() {
        medias.push(VideoMedia {
            url: video_url,
            kind: Some(VideoMediaKind::Video),
            file_name: format!("{base}.mp4"),
            headers: media_headers.clone(),
            ..Default::default()
        });
    }
    // 图片取九宫格原图：pics[].large.url
    // ★ 动图（Live Photo）：`type == "livephoto"` 的条目另有 `videoSrc` —— 那是「会动的
    //   那一半」（video.weibo.com 中转链，直连 livephoto.us.sinaimg.cn 反而 403，必须原样用）。
    if let Some(pics) = data.get("pics").and_then(Value::as_array) {
        let mut image_index = 0usize;
        for pic in pics {
            let url_one = pic
                .get("large")
                .and_then(|l| l.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if url_one.is_empty() {
                continue;
            }
            let motion_url = str_of(pic, "videoSrc");
            image_index += 1;
            medias.push(VideoMedia {
                url: url_one,
                kind: Some(VideoMediaKind::Image),
                file_name: format!("{base}_{image_index}.jpg"),
                headers: media_headers.clone(),
                quality: if motion_url.is_empty() { "原图".to_string() } else { "动图".to_string() },
                motion_url,
                ..Default::default()
            });
        }
    }

    if medias.is_empty() && allow_retweet
        && let Some(retweeted) = data.get("retweeted_status").filter(|r| r.is_object())
    {
        return build_weibo_data(url, retweeted, cookie, false);
    }

    let user = data.get("user").filter(|u| u.is_object());
    let user_id = user.and_then(|u| u.get("id")).and_then(Value::as_i64).unwrap_or(0);
    let bid = str_of(data, "bid");

    Ok(VideoParseResult {
        platform: Some(crate::video::VideoPlatform::Weibo),
        title,
        author: user.map(|u| str_of(u, "screen_name")).unwrap_or_default(),
        avatar: user.map(|u| str_of(u, "profile_image_url")).unwrap_or_default(),
        cover: page_info
            .and_then(|p| p.get("page_pic"))
            .and_then(|p| p.get("url"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        text: clean_status_text(&str_of(data, "text")),
        timestamp_seconds: parse_weibo_time(&str_of(data, "created_at")),
        url: if user_id > 0 && !bid.is_empty() {
            format!("https://weibo.com/{user_id}/{bid}")
        } else {
            url.to_string()
        },
        medias,
        ..Default::default()
    })
}

/// `page_info.urls` 里 mp4_720p → mp4_hd → mp4_ld 取第一个非空（单文件 mp4 直链）。
fn weibo_video_url(page_info: Option<&Value>) -> String {
    let Some(urls) = page_info.and_then(|p| p.get("urls")) else {
        return String::new();
    };
    let candidates = [str_of(urls, "mp4_720p_mp4"), str_of(urls, "mp4_hd_mp4"), str_of(urls, "mp4_ld_mp4")];
    let value = candidates.iter().find(|c| !c.is_empty()).cloned().unwrap_or_default();
    https_url(&value)
}

/// 微博正文里的 `&lt;br /&gt;` 换成换行，再去掉其余 HTML 标签。
fn clean_status_text(raw: &str) -> String {
    let tag = regex::Regex::new("<[^>]*>").unwrap();
    tag.replace_all(&raw.replace("<br />", "\n"), "").to_string()
}

/// fid 接口的正文：先去标签，再去掉多余空行。
fn clean_fid_text(raw: &str) -> String {
    let tag = regex::Regex::new("<[^>]*>").unwrap();
    tag.replace_all(raw, "").replace("\n\n", "").trim().to_string()
}

/// `Thu Oct 02 14:39:33 +0800 2025` → 秒级时间戳。
fn parse_weibo_time(created_at: &str) -> i64 {
    if created_at.is_empty() {
        return 0;
    }
    chrono::DateTime::parse_from_str(created_at, "%a %b %d %H:%M:%S %z %Y")
        .map(|dt| dt.timestamp())
        .unwrap_or(0)
}

/// fid 接口的 `real_date`：能是毫秒/秒时间戳，也可能是 `yyyy-MM-dd HH:mm:ss` 字符串。
/// （Java 按本地时区解析；这里按东八区对齐中文部署环境。）
fn parse_real_date(value: &str) -> i64 {
    if value.is_empty() {
        return 0;
    }
    if value.chars().all(|c| c.is_ascii_digit()) {
        let Ok(number) = value.parse::<i64>() else { return 0 };
        // 13 位毫秒 → 秒；10 位已经是秒
        return if number > 1_000_000_000_000 { number / 1000 } else { number };
    }
    let tz = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S") {
        return dt.and_local_timezone(tz).single().map(|d| d.timestamp()).unwrap_or(0);
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return date
            .and_hms_opt(0, 0, 0)
            .and_then(|t| t.and_local_timezone(tz).single())
            .map(|d| d.timestamp())
            .unwrap_or(0);
    }
    0
}

/// 微博直链常写成 `//f.video.weibocdn.com/...`，补上协议。
fn https_url(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    if value.starts_with("http") {
        value.to_string()
    } else if value.starts_with("//") {
        format!("https:{value}")
    } else {
        format!("https:{value}")
    }
}

/// base62 编码（字母表与参考实现一致：0-9 a-z A-Z）。
fn base62_encode(mut number: i64) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    if number == 0 {
        return "0".to_string();
    }
    let mut out = Vec::new();
    while number > 0 {
        out.push(ALPHABET[(number % 62) as usize]);
        number /= 62;
    }
    out.reverse();
    String::from_utf8(out).unwrap()
}

/// 微博 mid → id：先整体反转，每 7 位切一段、段内再反转，每段按 base62 编码，
/// 非尾段不足 4 位左侧补零，最后把段序反转后拼接。
pub(crate) fn mid2id(mid: &str) -> String {
    let reversed: String = mid.chars().rev().collect();
    if reversed.is_empty() {
        return String::new();
    }
    let size = (reversed.len() + 6) / 7; // ceil(len / 7)
    let mut chunks: Vec<String> = Vec::new();
    for i in 0..size {
        let end = ((i + 1) * 7).min(reversed.len());
        let piece: String = reversed[i * 7..end].chars().rev().collect();
        let Ok(number) = piece.parse::<i64>() else {
            return String::new();
        };
        let mut encoded = base62_encode(number);
        if i < size - 1 && encoded.len() < 4 {
            let padding = "0".repeat(4 - encoded.len());
            encoded = format!("{padding}{encoded}");
        }
        chunks.push(encoded);
    }
    chunks.reverse();
    chunks.join("")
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

/// 兜底名里的 id：从链接里兜（kind 分流后可能拿不到原 id）。
fn url_weibo_id(url: &str) -> String {
    url.rsplit('/').next().unwrap_or("").split(['?', '#']).next().unwrap_or("").to_string()
}

/// 文件名主干：清洗非法字符并截断；标题为空时兜底为「平台_id」。
fn file_base(title: &str, id: &str) -> String {
    let cleaned: String = crate::download::sanitize_name(title).chars().take(80).collect();
    if cleaned.is_empty() {
        format!("微博_{id}")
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

fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mid2id_known_vector() {
        // 经典样例：mid=4567890123456789 → id=P5kWdcfDe 一类的换算形状
        // 手工核算：反转后分段，每段 base62。
        assert_eq!(mid2id(""), "");
        // 简单可验证向量：mid = "1000" → 反转 "0001"，一段 → 0001 → base62("1000")
        // base62(1000)：1000 = 16*62 + 8 → "g8"？ 计算：1000 % 62 = 1000 - 16*62 = 8；quotient 16
        // 16 % 62 = 16 → 'g'，所以 base62(1000) = "g8"；段内再反转后的数是 0001 = 1 → "1"？
        // 注意：反转后段 "0001" 再反转回 "1000" → 1000。
        assert_eq!(mid2id("1000"), "g8");
    }

    #[test]
    fn base62_alphabet_order() {
        assert_eq!(base62_encode(0), "0");
        assert_eq!(base62_encode(9), "9");
        assert_eq!(base62_encode(10), "a");
        assert_eq!(base62_encode(35), "z");
        assert_eq!(base62_encode(36), "A");
        assert_eq!(base62_encode(61), "Z");
        assert_eq!(base62_encode(62), "10");
        assert_eq!(base62_encode(3843), "ZZ"); // 62*62-1 = 3843
    }

    #[test]
    fn weibo_time_parsing() {
        assert_eq!(parse_weibo_time("Thu Oct 02 14:39:33 +0800 2025"), 1759387173);
        assert_eq!(parse_weibo_time(""), 0);
        assert_eq!(parse_weibo_time("not a date"), 0);
    }

    #[test]
    fn real_date_parsing() {
        // 秒 / 毫秒时间戳
        assert_eq!(parse_real_date("1759387173"), 1759387173);
        assert_eq!(parse_real_date("1759387173000"), 1759387173);
        // 字符串（按东八区）
        assert_eq!(parse_real_date("2025-10-02 14:39:33"), 1759387173);
        assert_eq!(parse_real_date("2024-12-01"), 1732982400);
        assert_eq!(parse_real_date(""), 0);
    }

    #[test]
    fn https_url_forms() {
        assert_eq!(https_url("//f.video.weibocdn.com/a.mp4"), "https://f.video.weibocdn.com/a.mp4");
        assert_eq!(https_url("https://a/b"), "https://a/b");
        assert_eq!(https_url("example.com/x"), "https:example.com/x");
        assert_eq!(https_url(""), "");
    }

    #[test]
    fn video_url_from_page_info() {
        let with_720 = serde_json::json!({"urls": {"mp4_720p_mp4": "//x/720.mp4", "mp4_hd_mp4": "//x/hd.mp4"}});
        assert_eq!(weibo_video_url(Some(&with_720)), "https://x/720.mp4");
        let hd_only = serde_json::json!({"urls": {"mp4_hd_mp4": "//x/hd.mp4", "mp4_ld_mp4": "//x/ld.mp4"}});
        assert_eq!(weibo_video_url(Some(&hd_only)), "https://x/hd.mp4");
        let ld_only = serde_json::json!({"urls": {"mp4_ld_mp4": "//x/ld.mp4"}});
        assert_eq!(weibo_video_url(Some(&ld_only)), "https://x/ld.mp4");
        assert_eq!(weibo_video_url(Some(&serde_json::json!({}))), "");
        assert_eq!(weibo_video_url(None), "");
    }

    #[test]
    fn clean_texts() {
        assert_eq!(clean_status_text("a<br />b<span>x</span>"), "a\nbx");
        assert_eq!(clean_fid_text("<b>hi</b>\n\n\ntail"), "hi\ntail");
    }

    #[tokio::test]
    async fn unsupported_kind_rejected() {
        let err = parse("https://weibo.com/x", "weird", "123", None).await.unwrap_err();
        assert!(err.contains("不支持的微博链接形态"), "实际：{err}");
    }

    #[test]
    fn build_weibo_data_livephoto_and_fallback() {
        let data = serde_json::json!({
            "page_info": {"title": "看视频", "urls": {"mp4_hd_mp4": "//v/hd.mp4"}, "page_pic": {"url": "//p/cover.jpg"}},
            "pics": [
                {"large": {"url": "//p/1.jpg"}, "videoSrc": "//video.weibo.com/livephoto"},
                {"large": {"url": "//p/2.jpg"}}
            ],
            "user": {"id": 1192515960, "screen_name": "作者", "profile_image_url": "//p/avatar.jpg"},
            "text": "正文<br />第二行",
            "bid": "P5kWdcfDe",
            "created_at": "Thu Oct 02 14:39:33 +0800 2025"
        });
        let result = build_build_result(&data);
        assert_eq!(result.medias.len(), 3);
        assert_eq!(result.medias[0].url, "https://v/hd.mp4");
        assert!(result.medias[0].file_name.ends_with(".mp4"));
        // 对齐 Kotlin：videoSrc 原样透传（不做 https 归一化）
        assert_eq!(result.medias[1].motion_url, "//video.weibo.com/livephoto");
        assert_eq!(result.medias[1].quality, "动图");
        assert_eq!(result.medias[2].motion_url, "");
        assert_eq!(result.medias[2].quality, "原图");
        assert_eq!(result.url, "https://weibo.com/1192515960/P5kWdcfDe");
        assert_eq!(result.title, "看视频");
        assert_eq!(result.text, "正文\n第二行");
        assert_eq!(result.timestamp_seconds, 1759387173);
    }

    fn build_build_result(data: &Value) -> crate::video::VideoParseResult {
        build_weibo_data("https://weibo.cn/status/xyz", data, "", true).unwrap()
    }

    #[test]
    fn retweeted_status_used_when_no_media() {
        let data = serde_json::json!({
            "text": "转发",
            "retweeted_status": {
                "page_info": {"title": "原帖", "urls": {"mp4_hd_mp4": "//v/orig.mp4"}},
                "user": {"id": 1, "screen_name": "原作者"},
                "text": "原始内容",
                "created_at": "Thu Oct 02 14:39:33 +0800 2025"
            }
        });
        let result = build_build_result(&data);
        assert_eq!(result.title, "原帖");
        assert_eq!(result.medias.len(), 1);
        assert_eq!(result.medias[0].url, "https://v/orig.mp4");
    }
}
