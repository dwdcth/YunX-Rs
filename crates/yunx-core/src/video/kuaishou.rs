//! 快手解析器（KuaishouParser.kt 的 Rust 移植；视频 + 图集）。
//!
//! 请求作品页 SSR，从 HTML 里抠出 `window.INIT_STATE`（「作品 id → 作品数据」映射）。
//! 不需要登录；带上账号 Cookie 更稳。
//!
//! ★ UA 与 Referer 必须与参考实现一致（iOS UA + v.kuaishou.com）：桌面 UA 拿到的是
//!   桌面 SPA 页面，里面根本没有 window.INIT_STATE。
//! ★ `www.kuaishou.com/short-video|f/<码>` 都是入口页，先跟随一次重定向再请求
//!   移动端作品页（v.m.chenzhongtech.com/fw/photo/…）才是带 SSR 数据的那一页；
//!   长视频页（/fw/long-video/）统一改按 /fw/photo/ 请求。

use std::collections::HashMap;

use serde_json::Value;

use crate::video::{
    UA_IPHONE, VideoMedia, VideoMediaKind, VideoParseErrorKind as Kind, VideoParseResult,
    expand_redirect, extract_inline_json, http_request, require_success,
};

const DEFAULT_REFERER: &str = "https://v.kuaishou.com/";

/// 解析入口（签名冻结：video/mod.rs::parse_video 分发依赖）。
pub async fn parse(url: &str, cookie: Option<&str>) -> crate::ApiResult<VideoParseResult> {
    let cookie = cookie.unwrap_or("").trim();
    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), UA_IPHONE.to_string());
    headers.insert("Referer".to_string(), DEFAULT_REFERER.to_string());
    if !cookie.is_empty() {
        headers.insert("Cookie".to_string(), cookie.to_string());
    }
    // ★ 先跟随一次重定向再请求真实作品页；长视频页统一改按 /fw/photo/ 请求
    let page_url = resolve_page_url(url, &headers)
        .await
        .replace("/fw/long-video/", "/fw/photo/");

    let response = http_request(&page_url, "GET", &headers, None, true).await?;
    require_success(&response, "快手作品页")?;
    let init_json = extract_inline_json(&response.body, "window.INIT_STATE", "</script>")
        .ok_or_else(|| {
            Kind::Unknown.user_message("快手页面里没有 window.INIT_STATE（作品可能已删除或页面改版）")
        })?;
    let photo = find_photo(&init_json)?;

    let title = json_string(&photo, "caption");
    let video_url = photo
        .get("mainMvUrls")
        .and_then(Value::as_array)
        .and_then(|a| first_url(a));
    let cover_url = photo
        .get("coverUrls")
        .and_then(Value::as_array)
        .and_then(|a| first_url(a))
        .unwrap_or_default();
    let image_urls = atlas_image_urls(photo.get("ext_params").and_then(|e| e.get("atlas")));

    let mut medias: Vec<VideoMedia> = Vec::new();
    let fallback = fallback_name(url);
    if let Some(video_url) = video_url {
        medias.push(VideoMedia {
            url: video_url,
            kind: Some(VideoMediaKind::Video),
            file_name: format!("{}.mp4", safe_title(&title, &fallback)),
            headers: headers.clone(),
            ..Default::default()
        });
    }
    for (index, image_url) in image_urls.iter().enumerate() {
        medias.push(VideoMedia {
            url: image_url.clone(),
            kind: Some(VideoMediaKind::Image),
            file_name: format!("{}_{}.jpg", safe_title(&title, &fallback), index + 1),
            headers: headers.clone(),
            ..Default::default()
        });
    }

    // 昵称里常见的 U+3164 是占位空白字符，先剥掉
    let author = json_string(&photo, "userName").replace('\u{3164}', "").trim().to_string();
    Ok(VideoParseResult {
        platform: Some(crate::video::VideoPlatform::Kuaishou),
        title,
        author,
        avatar: json_string(&photo, "headUrl"),
        cover: cover_url,
        timestamp_seconds: photo.get("timestamp").and_then(Value::as_i64).unwrap_or(0) / 1000,
        url: url.to_string(),
        medias,
        ..Default::default()
    })
}

/// 取作品页的真实地址：跟随一次重定向（拿不到 Location 就退回原地址）。
async fn resolve_page_url(url: &str, headers: &HashMap<String, String>) -> String {
    let normalized = if url.starts_with("http") {
        url.to_string()
    } else {
        format!("https://{url}")
    };
    match expand_redirect(&normalized, headers).await {
        Some(expanded) if !expanded.is_empty() => expanded,
        _ => normalized,
    }
}

/// 从 `window.INIT_STATE` 里取出第一个含作品数据的 value（遍历所有 key，
/// 返回第一个 `photo` 非空的对象 —— value 的 key 并不总是链接里那个 id）。
fn find_photo(init_json: &str) -> crate::ApiResult<Value> {
    let init_state: Value = serde_json::from_str(init_json)
        .map_err(|e| Kind::Unknown.user_message(&format!("window.INIT_STATE 不是合法 JSON: {e}")))?;
    let Some(map) = init_state.as_object() else {
        return Err(Kind::Unknown.user_message("window.INIT_STATE 里没有作品数据"));
    };
    for value in map.values() {
        if let Some(photo) = value.get("photo").filter(|p| p.is_object()) {
            return Ok(photo.clone());
        }
    }
    Err(Kind::Unknown.user_message("window.INIT_STATE 里没有作品数据"))
}

/// 图集直链：由 CDN 域名 + 路由拼出（固定取第一条 CDN，结果可复现）。
fn atlas_image_urls(atlas: Option<&Value>) -> Vec<String> {
    let atlas = match atlas.filter(|a| a.is_object()) {
        Some(a) => a,
        None => return Vec::new(),
    };
    let cdn = atlas
        .get("cdnList")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .map(|c| json_string(c, "cdn"))
        .unwrap_or_default();
    if cdn.is_empty() {
        return Vec::new();
    }
    let Some(routes) = atlas.get("list").and_then(Value::as_array) else {
        return Vec::new();
    };
    routes
        .iter()
        .filter_map(Value::as_str)
        .filter(|r| !r.is_empty())
        .map(|route| format!("https://{cdn}/{route}"))
        .collect()
}

/// 从 CdnUrl 数组里取第一条有 url 的。
fn first_url(nodes: &[Value]) -> Option<String> {
    for node in nodes {
        let url = json_string(node, "url");
        if !url.is_empty() {
            return Some(url);
        }
    }
    None
}

/// 兜底名里的 id：短链一路跳过来时链接里可能没有 id，用时间戳避免重名。
fn fallback_name(url: &str) -> String {
    // 取路径里最后一段非空片段（短链跳转后的 tail；容忍尾随斜杠与查询串）
    let id = url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('/')
        .map(str::trim)
        .find(|segment| !segment.is_empty())
        .unwrap_or("");
    if id.is_empty() {
        format!("kuaishou_{}", radix36_now())
    } else {
        format!("kuaishou_{id}")
    }
}

fn radix36_now() -> String {
    let millis = chrono::Utc::now().timestamp_millis();
    format!("{millis:x}")
}

fn safe_title(title: &str, fallback: &str) -> String {
    let cleaned: String = crate::download::sanitize_name(title).chars().take(80).collect();
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

/// 缺失或 JSON `null` 一律当成空串。
fn json_string(node: &Value, key: &str) -> String {
    node.get(key)
        .and_then(Value::as_str)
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
    fn find_photo_first_with_data() {
        let init = r#"{
            "router": {},
            "photo:3xabc": { "photo": { "caption": "标题", "userName": "作者ㅤ名" } }
        }"#;
        let photo = find_photo(init).unwrap();
        assert_eq!(json_string(&photo, "caption"), "标题");
        // U+3164 占位符被剥掉
        let author = json_string(&photo, "userName").replace('\u{3164}', "").trim().to_string();
        assert_eq!(author, "作者名");
    }

    #[test]
    fn find_photo_rejects_empty() {
        assert!(find_photo("{}").is_err());
        assert!(find_photo("not json").is_err());
        assert!(find_photo(r#"{"a": {"other": 1}}"#).is_err());
    }

    #[test]
    fn atlas_urls_assembled() {
        let atlas = serde_json::json!({
            "cdnList": [{"cdn": "p1.aicdn.com"}, {"cdn": "p2.aicdn.com"}],
            "list": [" Atlas1.jpg ", "Atlas2.jpg", "", "not-url"]
        });
        let urls = atlas_image_urls(Some(&atlas));
        assert_eq!(
            urls,
            vec![
                "https://p1.aicdn.com/ Atlas1.jpg ".to_string(),
                "https://p1.aicdn.com/Atlas2.jpg".to_string(),
                "https://p1.aicdn.com/not-url".to_string()
            ]
        );
        assert!(atlas_image_urls(None).is_empty());
        let no_cdn = serde_json::json!({"list": ["a"]});
        assert!(atlas_image_urls(Some(&no_cdn)).is_empty());
    }

    #[test]
    fn first_url_picks_nonblank() {
        let nodes = serde_json::json!([{"url": ""}, {"url": "https://cdn/v.mp4"}]);
        assert_eq!(
            first_url(nodes.as_array().unwrap()).as_deref(),
            Some("https://cdn/v.mp4")
        );
        let empty = serde_json::json!([{"url": ""}]);
        assert!(first_url(empty.as_array().unwrap()).is_none());
    }

    #[test]
    fn fallback_name_uses_url_tail() {
        assert_eq!(fallback_name("https://v.kuaishou.com/3xAbC/"), "kuaishou_3xAbC");
        let generated = fallback_name("https://v.kuaishou.com/");
        assert!(generated.starts_with("kuaishou_"), "实际：{generated}");
    }
}
