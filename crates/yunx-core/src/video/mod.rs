//! 视频解析（VideoPlatform/VideoModels/VideoHttp/VideoLinkParser 的 Rust 移植 + 解析分发）。

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::ApiResult;

pub mod acfun;
pub mod bilibili;
pub mod douyin;
pub mod kuaishou;
pub mod pixiv;
pub mod weibo;
pub mod xhs;

// ---------------------------------------------------------------------------
// 平台
// ---------------------------------------------------------------------------

/// 视频解析支持的平台。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoPlatform {
    Douyin,
    Xhs,
    Kuaishou,
    Weibo,
    Acfun,
    Bilibili,
    Pixiv,
}

impl VideoPlatform {
    /// 枚举名（数据库 platform 字段存的值）。
    pub fn name(&self) -> &'static str {
        match self {
            Self::Douyin => "DOUYIN",
            Self::Xhs => "XHS",
            Self::Kuaishou => "KUAISHOU",
            Self::Weibo => "WEIBO",
            Self::Acfun => "ACFUN",
            Self::Bilibili => "BILIBILI",
            Self::Pixiv => "PIXIV",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Douyin => "抖音",
            Self::Xhs => "小红书",
            Self::Kuaishou => "快手",
            Self::Weibo => "微博",
            Self::Acfun => "AcFun",
            Self::Bilibili => "哔哩哔哩",
            Self::Pixiv => "Pixiv",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name.trim().to_uppercase().as_str() {
            "DOUYIN" => Self::Douyin,
            "XHS" => Self::Xhs,
            "KUAISHOU" => Self::Kuaishou,
            "WEIBO" => Self::Weibo,
            "ACFUN" => Self::Acfun,
            "BILIBILI" => Self::Bilibili,
            "PIXIV" => Self::Pixiv,
            _ => return None,
        })
    }

    pub fn all() -> [Self; 7] {
        [Self::Douyin, Self::Xhs, Self::Kuaishou, Self::Weibo, Self::Acfun, Self::Bilibili, Self::Pixiv]
    }

    /// 登录页地址；空 = 无需登录。
    pub fn login_url(&self) -> &'static str {
        match self {
            Self::Xhs => "https://www.xiaohongshu.com/login",
            Self::Bilibili => "https://passport.bilibili.com/login",
            Self::Pixiv => "https://accounts.pixiv.net/login",
            _ => "",
        }
    }

    /// 读取登录态用的 Cookie 域。
    pub fn cookie_domain(&self) -> &'static str {
        match self {
            Self::Xhs => "xiaohongshu.com",
            Self::Bilibili => "bilibili.com",
            Self::Pixiv => "pixiv.net",
            _ => "",
        }
    }

    pub fn needs_login(&self) -> bool {
        !self.login_url().is_empty()
    }

    /// 下载线程数设置用的平台标识（DownloadPlatform.forVideoPlatform）。
    pub fn download_platform_id(&self) -> &'static str {
        match self {
            Self::Bilibili => "video_bilibili",
            Self::Douyin => "video_douyin",
            Self::Kuaishou => "video_kuaishou",
            Self::Weibo => "video_weibo",
            Self::Xhs => "video_xhs",
            Self::Acfun => "video_acfun",
            Self::Pixiv => "video_pixiv",
        }
    }
}

// ---------------------------------------------------------------------------
// 模型
// ---------------------------------------------------------------------------

/// 媒体类型：视频（mp4/flv/m3u8）、图片（图集/九宫格）、音频。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoMediaKind {
    Video,
    Image,
    Audio,
}

impl VideoMediaKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Image => "image",
            Self::Audio => "audio",
        }
    }
}

/// 一档可选清晰度：qn 是平台内部编号（B 站 qn），label 是展示文案。
#[derive(Debug, Clone)]
pub struct VideoQuality {
    pub qn: i64,
    pub label: String,
}

/// 一条可下载的媒体（自带请求头：各平台直链往往要求特定 Referer/UA/Cookie）。
#[derive(Debug, Clone, Default)]
pub struct VideoMedia {
    pub url: String,
    pub kind: Option<VideoMediaKind>,
    pub file_name: String,
    pub size: i64,
    /// m3u8 流：交给 HLS 下载路径（AcFun 用）。
    pub is_hls: bool,
    pub headers: HashMap<String, String>,
    /// 清晰度/规格标签，仅用于界面展示。
    pub quality: String,
    /// 需要合轨的音轨地址（B 站 DASH：高清音视频分离）。
    pub audio_url: String,
    /// 音轨的请求头。
    pub audio_headers: HashMap<String, String>,
    /// 动图（Live Photo）资源直链（微博 pics[].videoSrc、抖音 images[].video.playAddr）。
    pub motion_url: String,
    /// 在线预览专用的直链（B 站 DASH 时为合好的单文件 mp4）。
    pub preview_url: String,
}

/// 一次解析的结果：**一个作品**（视频/图文/图集）。不落库。
#[derive(Debug, Clone, Default)]
pub struct VideoParseResult {
    pub platform: Option<VideoPlatform>,
    pub title: String,
    pub author: String,
    pub avatar: String,
    pub cover: String,
    /// 正文/描述（小红书笔记、微博正文那类）。
    pub text: String,
    /// 发布时间戳（秒），0 表示未知。
    pub timestamp_seconds: i64,
    /// 作品原始网页地址。
    pub url: String,
    pub medias: Vec<VideoMedia>,
    /// 非致命提示（解析成功但部分内容降级）。
    pub notice: String,
    /// 可选清晰度档位（目前只有 B 站会填）。
    pub qualities: Vec<VideoQuality>,
    /// 本次解析实际采用的清晰度编号。
    pub selected_qn: i64,
}

/// 解析失败的原因分类 —— 决定给用户看什么话。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoParseErrorKind {
    /// 被平台风控拦截（403/418/验证码页）
    Blocked,
    /// 内容不存在/已删除/私密
    NotFound,
    /// 网络请求失败（超时、DNS、连接被拒）
    Network,
    /// 链接形态不支持，或该平台必须登录但当前没有登录态
    Unsupported,
    /// 其他（响应格式变了、平台改版等）
    Unknown,
}

impl VideoParseErrorKind {
    /// 面向用户的一句话提示。
    pub fn user_message(&self, detail: &str) -> String {
        match self {
            Self::Blocked => "平台风控拦截了本次请求，请稍后重试".to_string(),
            Self::NotFound => "内容不存在、已删除或不可见".to_string(),
            Self::Network => "网络请求失败，请检查网络后重试".to_string(),
            Self::Unsupported => {
                if detail.is_empty() {
                    "暂不支持该链接".to_string()
                } else {
                    detail.to_string()
                }
            }
            Self::Unknown => {
                if detail.is_empty() {
                    "解析失败，请稍后重试".to_string()
                } else {
                    detail.to_string()
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// VideoHttp（共用 HTTP 小工具）
// ---------------------------------------------------------------------------

/// 桌面 Chrome UA：多数站点的分享页用桌面 UA 返回完整 SSR。
pub const UA_CHROME: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
/// iPhone UA：抖音分享页走 iOS UA（返回的 SSR 结构最稳）。
pub const UA_IPHONE: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1";

/// 一次请求的原始响应（需要读 Location / Set-Cookie 时用）。
#[derive(Debug, Clone)]
pub struct RawResponse {
    pub status: u16,
    pub body: String,
    pub headers: HashMap<String, String>,
    pub final_url: String,
}

/// 发一次请求。`follow_redirects=false` 用于「只取重定向目标」（短链展开）。
pub async fn http_request(
    url: &str,
    method: &str,
    headers: &HashMap<String, String>,
    body: Option<&str>,
    follow_redirects: bool,
) -> ApiResult<RawResponse> {
    // 不跟随时用共享的 no_redirect 客户端：代理/忽略证书/超时配置与全局一致
    let client = if follow_redirects {
        crate::http::api_client().await
    } else {
        crate::http::no_redirect_client().await
    };
    let mut req = match method.to_uppercase().as_str() {
        "POST" => client.post(url),
        "HEAD" => client.head(url),
        _ => client.get(url),
    };
    for (k, v) in headers {
        req = req.header(k, v);
    }
    if let Some(body) = body {
        req = req.body(body.to_string());
    }
    let resp = req.send().await.map_err(|e| format!("请求失败：{url} ({e})"))?;
    let status = resp.status().as_u16();
    let mut out_headers = HashMap::new();
    for (name, value) in resp.headers().iter() {
        if let Ok(v) = value.to_str() {
            out_headers.insert(name.as_str().to_string(), v.to_string());
        }
    }
    let final_url = resp.url().to_string();
    let body = resp.text().await.unwrap_or_default();
    Ok(RawResponse {
        status,
        body,
        headers: out_headers,
        final_url,
    })
}

/// 断言请求成功；失败按状态码分类成解析错误文案。
pub fn require_success(response: &RawResponse, what: &str) -> ApiResult<()> {
    if (200..300).contains(&response.status) {
        return Ok(());
    }
    Err(match response.status {
        403 | 418 | 429 => format!("{what} 被风控拦截（HTTP {}）", response.status),
        404 | 410 => format!("{what} 不存在（HTTP {}）", response.status),
        _ => format!("{what} 请求失败（HTTP {}）", response.status),
    })
}

/// GET 并断言成功，返回响应体文本。
pub async fn get_text(url: &str, headers: &HashMap<String, String>, what: &str) -> ApiResult<String> {
    let response = http_request(url, "GET", headers, None, true).await?;
    require_success(&response, what)?;
    Ok(response.body)
}

/// GET 并断言成功，解析为 JSON。
pub async fn get_json(url: &str, headers: &HashMap<String, String>, what: &str) -> ApiResult<Value> {
    let text = get_text(url, headers, what).await?;
    serde_json::from_str(&text).map_err(|e| format!("{what} 返回的不是合法 JSON: {e}"))
}

/// POST 并断言成功（body 为原始字符串，Content-Type 由调用方在 headers 里指定）。
pub async fn post_body(
    url: &str,
    body: &str,
    headers: &HashMap<String, String>,
    what: &str,
) -> ApiResult<String> {
    let response = http_request(url, "POST", headers, Some(body), true).await?;
    require_success(&response, what)?;
    Ok(response.body)
}

/// 展开短链：只知道一次重定向。拿不到 Location 时返回 None。
pub async fn expand_redirect(url: &str, headers: &HashMap<String, String>) -> Option<String> {
    let response = http_request(url, "GET", headers, None, false).await.ok()?;
    if (300..400).contains(&response.status) {
        return response
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("location"))
            .map(|(_, v)| v.clone());
    }
    if response.final_url != url {
        Some(response.final_url)
    } else {
        None
    }
}

/// 从 HTML 里抠出形如 `window.XXX = {...}</script>` 的内嵌 JSON 文本。
pub fn extract_inline_json(html: &str, key: &str, stop_at: &str) -> Option<String> {
    let pattern = format!(
        "{}\\s*=\\s*([\\s\\S]*?){}",
        regex::escape(key),
        regex::escape(stop_at)
    );
    Regex::new(&pattern)
        .ok()?
        .captures(html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string())
}

/// 把 `\"` 还原成 `"`（AcFun 的内嵌 JSON 会被转义一层）。
pub fn unescape_quotes(text: &str) -> String {
    text.replace("\\\"", "\"").replace("\\/", "/")
}

/// 把解析出的直链归一化成 https（协议相对地址 `//host/...` 也一并补全）。
pub fn secure_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("//") {
        format!("https://{rest}")
    } else if let Some(rest) = url.strip_prefix("http://") {
        format!("https://{rest}")
    } else {
        url.to_string()
    }
}

/// 调用宿主注册的无头网页提取引擎（CDP `--headless=new`）。
/// payload 与 Kotlin HeadlessWebEngine.loadAndExtract 参数一致。
pub async fn call_headless_web(
    url: &str,
    user_agent: &str,
    ready_check_js: &str,
    extract_js: &str,
    timeout_ms: i64,
    poll_interval_ms: i64,
    extra_document_start_js: &[String],
) -> Option<String> {
    let payload = json!({
        "url": url,
        "userAgent": user_agent,
        "readyCheckJs": ready_check_js,
        "extractJs": extract_js,
        "timeoutMs": timeout_ms,
        "pollIntervalMs": poll_interval_ms,
        "extraDocumentStartJs": extra_document_start_js,
    })
    .to_string();
    // 无头提取可能长达 25s：放到阻塞线程池，避免占着 async worker
    let result = tokio::task::spawn_blocking(move || crate::client::invoke_headless_web(&payload))
        .await
        .ok()
        .flatten();
    result
}

// ---------------------------------------------------------------------------
// VideoLinkParser（识别结果）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DetectedVideoLink {
    pub platform: VideoPlatform,
    pub kind: String,
    pub id: String,
    pub url: String,
    pub is_short_link: bool,
}

struct LinkRules {
    url: Regex,
    rules: Vec<(VideoPlatform, &'static str, Regex)>,
}

const TRAILING: &[char] = &['。', '，', ',', '；', ';', ')', ']', '}', '"', '\'', '、', '！', '？', '…'];

fn link_rules() -> &'static LinkRules {
    static RULES: OnceLock<LinkRules> = OnceLock::new();
    RULES.get_or_init(|| {
        let mk = |platform: VideoPlatform, kind: &'static str, pattern: &str| {
            (
                platform,
                kind,
                Regex::new(&format!("(?i){pattern}")).expect("视频链接正则合法"),
            )
        };
        LinkRules {
            url: Regex::new(r"https?://[^\s]+").unwrap(),
            rules: vec![
                // ---------- 抖音 ----------
                mk(VideoPlatform::Douyin, "short", r"v\.douyin\.com/[A-Za-z0-9_\-]+"),
                mk(VideoPlatform::Douyin, "short", r"jx\.douyin\.com/[A-Za-z0-9_\-]+"),
                mk(VideoPlatform::Douyin, "video", r"(?:www\.)?douyin\.com/(video|note)/(\d{10,})"),
                mk(VideoPlatform::Douyin, "video", r"douyin\.com/[^\s]*[?&]modal_id=(\d{10,})"),
                mk(VideoPlatform::Douyin, "video", r"iesdouyin\.com/share/(?:slides|video|note)/(\d{10,})"),
                mk(VideoPlatform::Douyin, "video", r"m\.douyin\.com/share/(?:slides|video|note)/(\d{10,})"),
                mk(VideoPlatform::Douyin, "video", r"jingxuan\.douyin\.com/m/(?:slides|video|note)/(\d{10,})"),
                // ---------- 小红书 ----------
                mk(VideoPlatform::Xhs, "short", r"xhslink\.(?:com|cn)/[A-Za-z0-9._?%&+=/#@\-]+"),
                mk(VideoPlatform::Xhs, "note", r"xiaohongshu\.com/(?:explore|discovery/item|discovery)/([0-9a-zA-Z]{10,})"),
                // ---------- 快手 ----------
                mk(VideoPlatform::Kuaishou, "short", r"v\.kuaishou\.com/[A-Za-z\d._?%&+\-=/#]+"),
                mk(VideoPlatform::Kuaishou, "photo", r"(?:www\.)?kuaishou\.com/(?:short-video|fw/photo|fw/long-video)/([A-Za-z\d]+)"),
                mk(VideoPlatform::Kuaishou, "photo", r"(?:www\.)?kuaishou\.com/f/([A-Za-z\d]+)"),
                mk(VideoPlatform::Kuaishou, "photo", r"(?:v\.m\.)?chenzhongtech\.com/fw/(?:photo|long-video)/([A-Za-z\d]+)"),
                // ---------- 微博 ----------
                mk(VideoPlatform::Weibo, "tv", r"weibo\.com/tv/show/\d{4}:\d+\?mid=(\d+)"),
                mk(VideoPlatform::Weibo, "fid", r"video\.weibo\.com/show\?fid=(\d+:\d+)"),
                mk(VideoPlatform::Weibo, "status", r"weibo\.cn/(?:status|statuses|detail)/([0-9a-zA-Z]+)"),
                mk(VideoPlatform::Weibo, "status", r"weibo\.com/\d+/([0-9a-zA-Z]{6,})"),
                // ---------- AcFun ----------
                mk(VideoPlatform::Acfun, "ac", r"acfun\.cn/.*(?:ac=|/ac)(\d+)"),
                // ---------- 哔哩哔哩 ----------
                mk(VideoPlatform::Bilibili, "short", r"b23\.tv/[A-Za-z\d]+"),
                mk(VideoPlatform::Bilibili, "short", r"bili2233\.cn/[A-Za-z\d]+"),
                // 国际版分享会在 video 前插入 zh-Hant 等语言路径（#288 / #335）
                mk(VideoPlatform::Bilibili, "video", r"bilibili\.com/(?:[a-z]{2}(?:-[a-z]{2,4})?/)?video/(BV[0-9a-zA-Z]{10}|av\d+)"),
                // ---------- Pixiv ----------
                mk(VideoPlatform::Pixiv, "artwork", r"pixiv\.net/(?:[a-z]{2}/)?artworks/(\d+)"),
                mk(VideoPlatform::Pixiv, "artwork", r"pixiv\.net/member_illust\.php\?[^\s]*illust_id=(\d+)"),
            ],
        }
    })
}

/// 识别文本里的视频链接；识别不到返回 None。
pub fn detect_video_link(text: &str) -> Option<DetectedVideoLink> {
    let rules = link_rules();
    let url = rules.url.find(text.trim())?.as_str().trim_end_matches(TRAILING).to_string();
    for (platform, kind, regex) in &rules.rules {
        let Some(caps) = regex.captures(&url) else { continue };
        // 短链没有独立 id：资源标识要等重定向之后才有
        let groups: Vec<String> = caps
            .iter()
            .skip(1)
            .filter_map(|g| g.map(|m| m.as_str().to_string()))
            .collect();
        let id = groups
            .into_iter()
            .rev()
            .find(|g| !g.is_empty())
            .unwrap_or_default();
        let is_short = *kind == "short";
        return Some(DetectedVideoLink {
            platform: *platform,
            kind: kind.to_string(),
            id: if is_short { String::new() } else { id },
            url: if url.starts_with("http") {
                url
            } else {
                format!("https://{url}")
            },
            is_short_link: is_short,
        });
    }
    None
}

pub fn looks_like_video_link(text: &str) -> bool {
    detect_video_link(text).is_some()
}

// ---------------------------------------------------------------------------
// 解析分发（分平台解析器在各子模块；短链先展开再重新识别）
// ---------------------------------------------------------------------------

/// 当前平台的登录 Cookie（视频账号表；未登录为 None）。
pub async fn active_cookie(platform: VideoPlatform) -> Option<String> {
    let db = crate::db::global();
    db.video_active(platform.name()).map(|a| a.cookie).filter(|c| !c.is_empty())
}

/// 完整解析入口：识别平台 →（短链则展开重定向再识别）→ 分发到对应解析器。
/// `quality_qn` 是 B 站 qn（其它平台忽略）。解析器内部自行取登录 Cookie。
pub async fn parse_video(url: &str, quality_qn: Option<i64>) -> ApiResult<VideoParseResult> {
    let mut detected = detect_video_link(url)
        .ok_or_else(|| "无法识别的视频链接".to_string())?;
    if detected.is_short_link {
        let expanded = expand_redirect(&detected.url, &HashMap::new()).await;
        if let Some(expanded) = expanded {
            if let Some(redetected) = detect_video_link(&expanded) {
                detected = redetected;
            } else {
                detected.url = expanded;
                detected.is_short_link = false;
            }
        }
    }
    let cookie = active_cookie(detected.platform).await;
    let cookie = cookie.as_deref();
    match detected.platform {
        VideoPlatform::Bilibili => {
            crate::video::bilibili::parse(&detected.url, &detected.id, cookie, quality_qn).await
        }
        VideoPlatform::Douyin => crate::video::douyin::parse(&detected.url, &detected.id, cookie).await,
        VideoPlatform::Xhs => crate::video::xhs::parse(&detected.url, &detected.id, cookie).await,
        VideoPlatform::Weibo => crate::video::weibo::parse(&detected.url, &detected.kind, &detected.id, cookie).await,
        VideoPlatform::Kuaishou => crate::video::kuaishou::parse(&detected.url, cookie).await,
        VideoPlatform::Acfun => crate::video::acfun::parse(&detected.url, &detected.id, cookie).await,
        VideoPlatform::Pixiv => crate::video::pixiv::parse(&detected.url, &detected.id, cookie).await,
    }
}

/// 把内部解析结果映射成 DllFacade 的 video_parse JSON（对齐 ExtraGateway.parseVideoJson）。
pub fn parse_result_to_json(result: &VideoParseResult) -> Value {
    let qualities: Vec<Value> = result
        .qualities
        .iter()
        .map(|q| {
            json!({
                "id": q.qn.to_string(),
                "label": q.label,
                "selected": q.qn == result.selected_qn,
            })
        })
        .collect();
    let medias: Vec<Value> = result
        .medias
        .iter()
        .map(|m| {
            let o = json!({
                "type": m.kind.map(|k| k.as_str()).unwrap_or("video"),
                "url": m.url,
                "label": m.quality,
                "size": if m.size > 0 { json!(m.size) } else { json!(0) },
                "isHls": m.is_hls,
                "headers": m.headers,
                "audioUrl": m.audio_url,
                "motionUrl": m.motion_url,
                "previewUrl": m.preview_url,
                // 解析模型不带图片尺寸，界面占位字段（对齐 ExtraGateway）
                "width": 0,
                "height": 0,
            });
            o
        })
        .collect();
    let publish_time = if result.timestamp_seconds > 0 {
        chrono::DateTime::from_timestamp(result.timestamp_seconds, 0)
            .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_default()
    } else {
        String::new()
    };
    json!({
        "ok": true,
        "platform": result.platform.map(|p| p.name().to_string()).unwrap_or_default(),
        "title": result.title,
        "author": result.author,
        "cover": result.cover,
        "content": result.text,
        "publishTime": publish_time,
        "qualities": qualities,
        "medias": medias,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_platform_links() {
        let cases = [
            ("https://v.douyin.com/AbCd123/", VideoPlatform::Douyin, true),
            ("https://www.douyin.com/video/1234567890123456789", VideoPlatform::Douyin, false),
            ("https://www.xiaohongshu.com/explore/64f0a1b2c3d4e5f6a7b8", VideoPlatform::Xhs, false),
            ("https://xhslink.com/a/AbCdEf", VideoPlatform::Xhs, true),
            ("https://www.kuaishou.com/short-video/3xABCdef", VideoPlatform::Kuaishou, false),
            ("https://v.kuaishou.com/AbCd12", VideoPlatform::Kuaishou, true),
            ("https://weibo.cn/status/Ab12Cd", VideoPlatform::Weibo, false),
            ("https://www.acfun.cn/v/ac123456", VideoPlatform::Acfun, false),
            ("https://b23.tv/AbCd123", VideoPlatform::Bilibili, true),
            ("https://www.bilibili.com/video/BV1Ab2Cd3Ef4", VideoPlatform::Bilibili, false),
            ("https://www.bilibili.com/zh-Hant/video/BV1Ab2Cd3Ef4", VideoPlatform::Bilibili, false),
            ("https://www.bilibili.com/en/video/av12345", VideoPlatform::Bilibili, false),
            ("https://www.pixiv.net/artworks/123456789", VideoPlatform::Pixiv, false),
        ];
        for (text, platform, is_short) in cases {
            let detected = detect_video_link(text).unwrap_or_else(|| panic!("应识别: {text}"));
            assert_eq!(detected.platform, platform, "平台不符: {text}");
            assert_eq!(detected.is_short_link, is_short, "短链判定不符: {text}");
        }
        assert!(detect_video_link("https://example.com/watch?v=1").is_none());
        assert_eq!(VideoPlatform::Pixiv.login_url(), "https://accounts.pixiv.net/login");
    }

    #[test]
    fn inline_json_extraction() {
        let html = r#"<script>window._ROUTER_DATA = {"a":1}</script>"#;
        let json = extract_inline_json(html, "window._ROUTER_DATA", "</script>").unwrap();
        assert_eq!(json, r#"{"a":1}"#);
        assert_eq!(unescape_quotes(r#"{"u":"https:\/\/x"}"#), r#"{"u":"https://x"}"#);
        assert_eq!(secure_url("http://cdn.example.com/a.jpg"), "https://cdn.example.com/a.jpg");
        assert_eq!(secure_url("//cdn.example.com/a.jpg"), "https://cdn.example.com/a.jpg");
    }
}
