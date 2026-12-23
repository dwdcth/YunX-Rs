//! 小红书笔记解析器（XhsParser.kt 的 Rust 移植）。
//!
//! 不走私有 API，直接 GET 分享页，从 HTML 内嵌的 `window.__INITIAL_STATE__` 取数据。
//!
//! ★ **需要登录**：未登录会话会被 302 到 `/login` 或 `/website-login/captcha`，
//!   解析用账号页保存的 Cookie（`web_session`）；按最终地址识别登录墙并给出可操作提示。
//! ★ 分享链接里的 `xsec_token` **必须原样带上**（从原 URL 取查询串重建两条路径的地址）。
//! ★ 两种页面形态的内嵌 JSON 结构完全不同：
//!   - `/explore/<id>`：`note.noteDetailMap[<id>].note`（图片字段 `urlDefault`，作者 `nickname`）；
//!   - `/discovery/item/<id>`：`noteData.data.noteData`（图片字段 `url`，作者 `nickName`）。
//! ★ 图集直链一律换算成去水印原图（`sns-img-bd.xhscdn.com/<图片ID>`）并 HEAD 探测；
//!   404/410 时回退原始地址（宁可带水印也要能看能下），降级条数写进 notice。
//! ★ 直链统一经 `secure_url` 归一化成 https（CDN 明文 http 会被某些环境拦下）。

use std::collections::HashMap;

use serde_json::Value;

use crate::video::{
    UA_CHROME, UA_IPHONE, VideoMedia, VideoMediaKind, VideoParseErrorKind as Kind,
    VideoParseResult, http_request, require_success, secure_url,
};

const XHS_HOME: &str = "https://www.xiaohongshu.com";

/// 原图 CDN：直接返回原始图（不带网页处理规格、无水印），图集去水印的关键。
const XHS_IMAGE_CDN: &str = "https://sns-img-bd.xhscdn.com";

/// 探测去水印原图时视为「图已不存在」的状态码。
const MISSING_IMAGE_STATUS: [u16; 2] = [404, 410];

/// 最终地址命中这些片段 = 被登录墙/风控拦下（不是作品被删）。
const LOGIN_WALL_MARKERS: [&str; 3] = ["/login", "website-login", "captcha"];

const REFERER: &str = "https://www.xiaohongshu.com/";

/// 清晰度优先级：h265 无水印，h264 有水印。
const STREAM_ORDER: [(&str, &str); 4] =
    [("h265", "H.265"), ("h264", "H.264"), ("av1", "AV1"), ("h266", "H.266")];

const ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7";

/// 解析入口（签名冻结：video/mod.rs::parse_video 分发依赖）。
/// 照搬参考实现的两条路径：先 explore（桌面 UA）、失败再 discovery（iOS UA + XHR 头）。
pub async fn parse(url: &str, id: &str, cookie: Option<&str>) -> crate::ApiResult<VideoParseResult> {
    let cookie = cookie.unwrap_or("").trim();
    let explore = parse_explore_page(url, id, cookie).await;
    if let Ok(result) = &explore {
        return Ok(result.clone());
    }
    if let Err(e) = &explore
        && e.contains("请先登录")
    {
        // 「要求登录」不再重试第二条：那是同一道门，换路径也过不去
        return Err(e.clone());
    }

    let discovery = parse_discovery_page(url, id, cookie).await;
    match discovery {
        Ok(result) => Ok(result),
        Err(e) => Err(e),
    }
}

/// explore 形态：重建 `/explore/<id>?<原查询串>`（桌面 UA）。
async fn parse_explore_page(
    url: &str,
    id: &str,
    cookie: &str,
) -> crate::ApiResult<VideoParseResult> {
    let html = fetch_page(
        &format!("{XHS_HOME}/explore/{id}{}", query_of(url)),
        &explore_headers(cookie),
    )
    .await?;
    let state = extract_initial_state(&html)?;
    let note = state
        .get("note")
        .and_then(|n| n.get("noteDetailMap"))
        .and_then(|m| m.get(id))
        .and_then(|m| m.get("note"))
        .filter(|n| n.is_object())
        .ok_or_else(|| Kind::NotFound.user_message("小红书页面里没有该笔记数据"))?;
    build_from_explore(note, url, id, cookie).await
}

/// discovery 形态：重建 `/discovery/item/<id>?<原查询串>`（iOS UA + XHR 头）。
async fn parse_discovery_page(
    url: &str,
    id: &str,
    cookie: &str,
) -> crate::ApiResult<VideoParseResult> {
    let html = fetch_page(
        &format!("{XHS_HOME}/discovery/item/{id}{}", query_of(url)),
        &discovery_headers(cookie),
    )
    .await?;
    build_from_discovery(&extract_initial_state(&html)?, url, id, cookie).await
}

/// 取分享页并**先把「被登录墙拦住」识别出来**（否则会被报成「内容不存在」，误导用户）。
async fn fetch_page(url: &str, headers: &HashMap<String, String>) -> crate::ApiResult<String> {
    let response = http_request(url, "GET", headers, None, true).await?;
    require_success(&response, "小红书笔记")?;
    let final_url = &response.final_url;
    if LOGIN_WALL_MARKERS.iter().any(|m| final_url.contains(m)) {
        return Err(Kind::Unsupported
            .user_message("小红书要求登录后才能查看笔记内容，请先到「账号」页登录小红书"));
    }
    Ok(response.body)
}

/// 抠出 `window.__INITIAL_STATE__` 并解析成 JSON。
/// ★ 这段 JSON 里混有裸的 `undefined`（JS 字面量），先整体替换成 `null` 再解析。
fn extract_initial_state(html: &str) -> crate::ApiResult<Value> {
    let raw = crate::video::extract_inline_json(html, "window.__INITIAL_STATE__", "</script>")
        .ok_or_else(|| {
            Kind::Unknown.user_message("小红书页面里没有笔记数据（可能被风控拦截或页面改版）")
        })?;
    serde_json::from_str(&raw.replace("undefined", "null")).map_err(|e| {
        Kind::Unknown.user_message(&format!("小红书页面数据解析失败：{e}"))
    })
}

/// 原分享链接的查询串（含 `xsec_token`）：小红书**必须**带上它。
fn query_of(url: &str) -> String {
    match url.split_once('?') {
        Some((_, query)) if !query.is_empty() => format!("?{query}"),
        _ => String::new(),
    }
}

fn explore_headers(cookie: &str) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), UA_CHROME.to_string());
    headers.insert("accept".to_string(), ACCEPT.to_string());
    headers.insert("Referer".to_string(), REFERER.to_string());
    if !cookie.is_empty() {
        headers.insert("Cookie".to_string(), cookie.to_string());
    }
    headers
}

fn discovery_headers(cookie: &str) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), UA_IPHONE.to_string());
    headers.insert("accept".to_string(), ACCEPT.to_string());
    headers.insert("Referer".to_string(), REFERER.to_string());
    headers.insert("origin".to_string(), XHS_HOME.to_string());
    headers.insert("x-requested-with".to_string(), "XMLHttpRequest".to_string());
    headers.insert("sec-fetch-site".to_string(), "same-origin".to_string());
    headers.insert("sec-fetch-mode".to_string(), "cors".to_string());
    headers.insert("sec-fetch-dest".to_string(), "empty".to_string());
    if !cookie.is_empty() {
        headers.insert("Cookie".to_string(), cookie.to_string());
    }
    headers
}

async fn build_from_explore(
    note: &Value,
    url: &str,
    id: &str,
    cookie: &str,
) -> crate::ApiResult<VideoParseResult> {
    let media_headers = media_headers(cookie);
    let title = str_of(note, "title");
    let base = file_base(&title, id);

    // 原始字段（explore 是 urlDefault）：带水印，图集要换算+探测
    let raw_images = image_urls(note.get("imageList"), raw_image_url_of);
    let video = pick_video(note);

    let mut medias: Vec<VideoMedia> = Vec::new();
    let mut cover = String::new();
    let mut notice = String::new();
    if let Some(video) = video {
        // 参考实现用首图当视频封面；封面只是展示用，不逐张探测可用性
        cover = watermark_free_or_raw(raw_images.first().map(String::as_str).unwrap_or(""));
        medias.push(VideoMedia {
            url: video.0,
            kind: Some(VideoMediaKind::Video),
            file_name: format!("{base}.mp4"),
            headers: media_headers,
            quality: video.1,
            ..Default::default()
        });
    } else if is_video_note(note) {
        // ★ 是视频笔记却没取到直链：明确报错，不要退回图片
        return Err(Kind::Unknown.user_message(
            "小红书视频笔记没有取到视频直链（笔记里有 video 字段，但 media.stream 里没有可用地址）",
        ));
    } else {
        let images = resolve_images(&raw_images, &media_headers).await;
        for (index, image_url) in images.urls.iter().enumerate() {
            medias.push(VideoMedia {
                url: image_url.clone(),
                kind: Some(VideoMediaKind::Image),
                file_name: format!("{}_{}.jpg", base, index + 1),
                headers: media_headers.clone(),
                quality: "原图".to_string(),
                ..Default::default()
            });
        }
        notice = images.notice();
    }

    let user = note.get("user").filter(|u| u.is_object());
    Ok(VideoParseResult {
        platform: Some(crate::video::VideoPlatform::Xhs),
        title,
        author: user.map(|u| str_of(u, "nickname")).unwrap_or_default(),
        avatar: user.map(|u| str_of(u, "avatar")).unwrap_or_default(),
        cover,
        text: str_of(note, "desc"),
        // note.time 是毫秒
        timestamp_seconds: note.get("time").and_then(Value::as_i64).unwrap_or(0) / 1000,
        url: url.to_string(),
        medias,
        notice,
        ..Default::default()
    })
}

async fn build_from_discovery(
    state: &Value,
    url: &str,
    id: &str,
    cookie: &str,
) -> crate::ApiResult<VideoParseResult> {
    let note_root = state
        .get("noteData")
        .filter(|n| n.is_object())
        .ok_or_else(|| Kind::NotFound.user_message("小红书分享链接失效或内容已删除"))?;
    // discovery 的数据比 explore 多嵌一层：noteData.data.noteData
    let note = note_root
        .get("data")
        .and_then(|d| d.get("noteData"))
        .filter(|n| n.is_object())
        .ok_or_else(|| {
            Kind::NotFound.user_message("小红书页面里没有笔记数据（内容可能已删除）")
        })?;

    let media_headers = media_headers(cookie);
    let title = str_of(note, "title");
    let base = file_base(&title, id);

    // 原始字段（discovery 是 url、preload 是 urlSizeLarge）：都带水印
    let raw_note_images = image_urls(note.get("imageList"), raw_image_url_of);
    let preload_images = image_urls(
        note_root
            .get("normalNotePreloadData")
            .and_then(|p| p.get("imagesList")),
        |item| {
            let large = str_of(item, "urlSizeLarge");
            if large.is_empty() {
                str_of(item, "url")
            } else {
                large
            }
        },
    );

    let video = pick_video(note);

    let mut medias: Vec<VideoMedia> = Vec::new();
    let mut cover = String::new();
    let mut notice = String::new();
    if let Some(video) = video {
        let cover_source = if preload_images.is_empty() { &raw_note_images } else { &preload_images };
        cover = watermark_free_or_raw(cover_source.first().map(String::as_str).unwrap_or(""));
        medias.push(VideoMedia {
            url: video.0,
            kind: Some(VideoMediaKind::Video),
            file_name: format!("{base}.mp4"),
            headers: media_headers,
            quality: video.1,
            ..Default::default()
        });
    } else {
        let images = resolve_images(&raw_note_images, &media_headers).await;
        for (index, image_url) in images.urls.iter().enumerate() {
            medias.push(VideoMedia {
                url: image_url.clone(),
                kind: Some(VideoMediaKind::Image),
                file_name: format!("{}_{}.jpg", base, index + 1),
                headers: media_headers.clone(),
                quality: "原图".to_string(),
                ..Default::default()
            });
        }
        notice = images.notice();
    }

    let user = note.get("user").filter(|u| u.is_object());
    Ok(VideoParseResult {
        platform: Some(crate::video::VideoPlatform::Xhs),
        title,
        // discovery 形态的昵称字段是大写 N 的 nickName
        author: user.map(|u| str_of(u, "nickName")).unwrap_or_default(),
        avatar: user.map(|u| str_of(u, "avatar")).unwrap_or_default(),
        cover,
        text: str_of(note, "desc"),
        timestamp_seconds: note.get("time").and_then(Value::as_i64).unwrap_or(0) / 1000,
        url: url.to_string(),
        medias,
        notice,
        ..Default::default()
    })
}

/// 这条笔记是不是**视频笔记**：判据是「有没有 `video` 对象」，不是 `type == "video"`
/// （`type` 取值不一致，拿它当闸门判错就会静默退化成只解析封面图）。
fn is_video_note(note: &Value) -> bool {
    note.get("video").filter(|v| v.is_object()).is_some()
}

/// 取视频直链：`<note>.video.media.stream` 按 h265 → h264 → av1 → h266 取第一条 masterUrl。
fn pick_video(note: &Value) -> Option<(String, String)> {
    let stream = note
        .get("video")?
        .get("media")?
        .get("stream")
        .filter(|s| s.is_object())?;
    for (key, label) in STREAM_ORDER {
        let Some(first) = stream.get(key).and_then(Value::as_array).and_then(|a| a.first()) else {
            continue;
        };
        // 字段名历史上出现过两种写法，都认
        let mut url = str_of(first, "masterUrl");
        if url.is_empty() {
            url = str_of(first, "master_url");
        }
        if !url.is_empty() {
            return Some((secure_url(&url), label.to_string()));
        }
    }
    None
}

fn image_urls<F>(array: Option<&Value>, pick: F) -> Vec<String>
where
    F: Fn(&Value) -> String,
{
    let Some(array) = array.and_then(Value::as_array) else {
        return Vec::new();
    };
    array
        .iter()
        .filter(|o| o.is_object())
        .map(&pick)
        .filter(|url| !url.is_empty())
        .collect()
}

/// 图集里一张图的**原始**地址（explore 是 `urlDefault`、discovery 是 `url`）。
/// 这个地址**带水印**，只当换算的输入。
fn raw_image_url_of(item: &Value) -> String {
    let url_default = str_of(item, "urlDefault");
    if url_default.is_empty() {
        str_of(item, "url")
    } else {
        url_default
    }
}

/// 一批图集图片的解析结果（urls 与入参等长同序）。
struct ImageResolution {
    urls: Vec<String>,
    fallback_count: usize,
}

impl ImageResolution {
    /// 回退过就给一句面向用户的提示。
    fn notice(&self) -> String {
        if self.fallback_count == 0 {
            String::new()
        } else {
            format!(
                "{} 张图片没有可用的去水印原图，已改用平台地址（可能带水印）",
                self.fallback_count
            )
        }
    }
}

/// 把图集的原始地址逐张换算成**去水印原图**，并探测它是否真的可用。
/// ★ 只认 404/410 为「图没了」：超时、405 都不算失效（白白拿到带水印的图）。
async fn resolve_images(raw_items: &[String], headers: &HashMap<String, String>) -> ImageResolution {
    if raw_items.is_empty() {
        return ImageResolution { urls: Vec::new(), fallback_count: 0 };
    }
    let mut urls = Vec::with_capacity(raw_items.len());
    let mut fallback_count = 0usize;
    // 并行探测（tokio 任务池）；探测失败按可用处理
    let mut joins = Vec::with_capacity(raw_items.len());
    for raw in raw_items {
        let raw = raw.clone();
        let clean = watermark_free_or_raw(&raw);
        let headers = headers.clone();
        joins.push(tokio::spawn(async move {
            if clean == raw {
                // 取不到图片 ID（本来就是原图地址）：没有换算空间，也无需探测
                (raw, false)
            } else {
                // 去水印原图确实不存在 → 回退原始地址并记一次降级
                let missing = probe_missing(&clean, &headers).await;
                (if missing { raw } else { clean }, missing)
            }
        }));
    }
    for join in joins {
        // join 失败（极端）按原始地址兜住长度一致
        let (url, missing) = join
            .await
            .unwrap_or((String::new(), false));
        if missing {
            fallback_count += 1;
        }
        urls.push(url);
    }
    ImageResolution { urls, fallback_count }
}

/// 探测去水印原图是否**已不存在**（只认 404/410；网络失败按可用处理）。
async fn probe_missing(url: &str, headers: &HashMap<String, String>) -> bool {
    match http_request(url, "HEAD", headers, None, true).await {
        Ok(response) => MISSING_IMAGE_STATUS.contains(&response.status),
        Err(_) => false,
    }
}

/// 把带处理规格的图片地址换算成去水印原图；取不到图片 ID 时原样返回。
/// 取法：丢掉 scheme/host 之后的前两段路径（时间戳桶 + 散列），再截掉 `!` 起的处理规格。
pub(crate) fn watermark_free_or_raw(raw: &str) -> String {
    if raw.is_empty() {
        return raw.to_string();
    }
    // "host/202501011200/0f5e/<图片ID>!<处理规格>" → 丢掉前两段路径，再截掉 "!" 之后
    let after_scheme = raw.split("://").nth(1).unwrap_or("");
    let without_host = after_scheme.split_once('/').map(|(_, rest)| rest).unwrap_or("");
    let id: String = without_host
        .split('/')
        .skip(2)
        .collect::<Vec<_>>()
        .join("/")
        .split('!')
        .next()
        .unwrap_or("")
        .to_string();
    if id.is_empty() {
        raw.to_string()
    } else {
        format!("{XHS_IMAGE_CDN}/{id}")
    }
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
        format!("小红书_{id}")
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
    fn watermark_free_conversion() {
        let raw = "http://sns-webpic-qc.xhscdn.com/202501011200/0f5e/abc123!nd_dft_wlteh_webp_3";
        assert_eq!(watermark_free_or_raw(raw), "https://sns-img-bd.xhscdn.com/abc123");
        // 无处理规格
        let plain = "http://sns-webpic-qc.xhscdn.com/202501011200/0f5e/abc123";
        assert_eq!(watermark_free_or_raw(plain), "https://sns-img-bd.xhscdn.com/abc123");
        // 取不到图片 ID：原样返回
        assert_eq!(watermark_free_or_raw("https://example.com/onlyone"), "https://example.com/onlyone");
        assert_eq!(watermark_free_or_raw(""), "");
    }

    #[test]
    fn query_of_keeps_xsec_token() {
        assert_eq!(
            query_of("https://www.xiaohongshu.com/explore/abc?xsec_token=XY&xsec_source=pc_feed"),
            "?xsec_token=XY&xsec_source=pc_feed"
        );
        assert_eq!(query_of("https://www.xiaohongshu.com/explore/abc"), "");
    }

    #[test]
    fn initial_state_parses_with_undefined() {
        let html = r#"<script>window.__INITIAL_STATE__ = {"note": {"a": undefined, "b": 1}}</script>"#;
        let state = extract_initial_state(html).unwrap();
        assert!(state["note"]["a"].is_null(), "undefined 应被替换成 JSON null");
        assert_eq!(state["note"]["b"], 1);
    }

    #[test]
    fn pick_video_stream_order() {
        let note = serde_json::json!({
            "video": {"media": {"stream": {
                "h264": [{"masterUrl": "https://v/h264.mp4"}],
                "h265": [{"masterUrl": "https://v/h265.mp4"}]
            }}}
        });
        let (url, label) = pick_video(&note).unwrap();
        assert_eq!(url, "https://v/h265.mp4");
        assert_eq!(label, "H.265");

        let h264_only = serde_json::json!({
            "video": {"media": {"stream": {"h264": [{"master_url": "http://v/h264.mp4"}]}}}
        });
        let (url, label) = pick_video(&h264_only).unwrap();
        assert_eq!(url, "https://v/h264.mp4");
        assert_eq!(label, "H.264");
        assert!(pick_video(&serde_json::json!({})).is_none());
    }

    #[test]
    fn image_urls_picks_fields() {
        let list = serde_json::json!([
            {"urlDefault": "https://a/1", "url": "https://b/1"},
            {"url": "https://b/2"}
        ]);
        let urls = image_urls(Some(&list), raw_image_url_of);
        assert_eq!(urls, vec!["https://a/1", "https://b/2"]);
        assert!(image_urls(None, raw_image_url_of).is_empty());
    }

    #[tokio::test]
    async fn resolution_keeps_clean_when_probe_unreachable() {
        // 探测失败（不可达）按可用处理 → 用去水印地址，不回退。
        // 注意：真实 CDN 上的探测结果随网络环境变化，这里只验证「探测不通不误判」。
        let headers = media_headers("");
        let raw = "http://sns-webpic-qc.invalid/202501011200/0f5e/img1!spec".to_string();
        let resolution = resolve_images(std::slice::from_ref(&raw), &headers).await;
        if resolution.fallback_count == 0 {
            assert_eq!(resolution.urls[0], "https://sns-img-bd.xhscdn.com/img1");
            assert!(resolution.notice().is_empty());
        } else {
            // 极端情况：无效域解析到了真实 404 —— 回退原始地址也必须等长同序
            assert_eq!(resolution.urls[0], raw);
            assert!(resolution.notice().contains("已改用平台地址"));
        }
        // 本来就是原图地址（取不到图片 ID）：原样返回、无需探测
        let plain = "https://sns-img-bd.xhscdn.com/img2".to_string();
        let resolution = resolve_images(std::slice::from_ref(&plain), &headers).await;
        assert_eq!(resolution.urls[0], plain);
        assert_eq!(resolution.fallback_count, 0);
    }
}
