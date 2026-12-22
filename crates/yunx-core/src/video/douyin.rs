//! 抖音解析器（DouyinParser.kt 的 Rust 移植；视频 + 图文/图集）。
//!
//! - **主路线**：无头网页（CDP `--headless=new`）真跑一遍 `www.douyin.com/{note|video}/{id}`：
//!   纯 HTTP 拿不到数据 —— 先要过 `byted_acrawler` 挑战，而真页面的数据只渲染在
//!   `<script id="RENDER_DATA">` 与页面自己发的 `aweme/v1/web/aweme/detail` 响应里。
//!   通过 `call_headless_web` 完成（文档开始前注入 XHR 钩子）。
//! - **回退**：老的 HTTP + 分享页 SSR 路线（`window._ROUTER_DATA`）+ 匿名 `ttwid`，
//!   2026-10 起基本必然拿不到数据，保留只为抖音万一回退回去；缓存 ttwid 被风控标记时
//!   自动重注册一枚再试（不需要重启进程）。
//! - 图集的 `images[].video.playAddr` 是 Live Photo 的动图资源（motion_url），
//!   下载时由 MotionPhotoWriter 合成动态照片。

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::video::{
    UA_CHROME, UA_IPHONE, VideoMedia, VideoMediaKind, VideoParseErrorKind as Kind,
    VideoParseResult, call_headless_web, extract_inline_json, get_text, http_request,
};

const TTWID_REGISTER_URL: &str = "https://ttwid.bytedance.com/ttwid/union/register/";
const IESDOUYIN_REFERER: &str = "https://www.iesdouyin.com/";

/// 探测无水印直链时依次尝试的清晰度（顺序与参考实现一致，最终取体积最大的一路）。
const PLAY_RATIOS: [&str; 4] = ["1080p", "720p", "540p", "360p"];

fn type_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"/(?:share/)?(video|note|slides)/").unwrap())
}

fn video_id_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[?&]video_id=([^&\s]+)").unwrap())
}

fn content_range_total_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"/(\d+)\s*$").unwrap())
}

fn ttwid_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"ttwid=([^;]+)").unwrap())
}

/// 进程内缓存的匿名 ttwid（有效期较长，重复注册是白白多挨一次风控）。
fn cached_ttwid() -> &'static Mutex<Option<String>> {
    static CACHE: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

/// 解析入口（签名冻结：video/mod.rs::parse_video 分发依赖）。
pub async fn parse(url: &str, id: &str, cookie: Option<&str>) -> crate::ApiResult<VideoParseResult> {
    let cookie = cookie.unwrap_or("").trim();
    // ★ 主路线：隐藏 WebView 真跑一遍页面
    if let Some(payload) = fetch_via_webview(url, id).await {
        return Ok(build_from_webview(url, id, payload));
    }

    // 回退：老的 HTTP + SSR 路线
    let share_url = build_share_url(url, id);
    let data = fetch_work_data(id, &share_url, cookie).await?;
    let media_headers = build_media_headers(&share_url);

    let title = str_any(&data, &["desc"]);
    let mut medias: Vec<VideoMedia> = Vec::new();
    let mut cover = String::new();

    let images = data.get("images").and_then(Value::as_array);
    let video = data.get("video").filter(|v| v.is_object());
    if let Some(images) = images.filter(|a| !a.is_empty()) {
        // 图文：固定取每张图 url_list 的第一条（结果可复现）
        for (i, image) in images.iter().enumerate() {
            let Some(url_one) = first_url(image) else { continue };
            if cover.is_empty() {
                cover = url_one.clone();
            }
            medias.push(VideoMedia {
                url: url_one,
                kind: Some(VideoMediaKind::Image),
                file_name: image_file_name(id, &title, i + 1),
                quality: "原图".to_string(),
                headers: media_headers.clone(),
                ..Default::default()
            });
        }
    } else if let Some(video) = video {
        if let Some(resolved) = resolve_video(video, &media_headers).await {
            cover = video.get("cover").and_then(|c| first_url(c)).unwrap_or_default();
            medias.push(VideoMedia {
                url: resolved.0,
                kind: Some(VideoMediaKind::Video),
                file_name: video_file_name(id, &title),
                size: resolved.1,
                headers: resolved.2,
                ..Default::default()
            });
        }
    }

    let author = data.get("author").filter(|a| a.is_object());
    Ok(VideoParseResult {
        platform: Some(crate::video::VideoPlatform::Douyin),
        title,
        author: author
            .and_then(|a| str_any_nonempty(a, &["nickname"]))
            .unwrap_or_default(),
        // 参考实现优先 avatar_thumb，退化到 avatar_medium
        avatar: author
            .and_then(|a| {
                obj_any(a, &["avatar_thumb"]).and_then(|t| first_url(&t)).or_else(|| {
                    obj_any(a, &["avatar_medium"]).and_then(|t| first_url(&t))
                })
            })
            .unwrap_or_default(),
        cover,
        timestamp_seconds: long_any(&data, &["create_time", "createTime"]),
        url: url.to_string(),
        medias,
        ..Default::default()
    })
}

// ------------------------------------------------------------------ 分享页（回退路线）

/// 拉分享页并取出作品对象；**服务端没给作品数据时，换一枚新的匿名 ttwid 再试一次**。
async fn fetch_work_data(id: &str, share_url: &str, cookie: &str) -> crate::ApiResult<Value> {
    let mut last_err: Option<String> = None;
    for attempt in 0..2 {
        let ttwid = if attempt == 0 {
            ensure_ttwid().await
        } else {
            renew_ttwid().await
        };
        // 抖音无需登录，cookie 正常为空；带上只是兼容万一上层塞了账号 Cookie 的情况
        let cookie_header = if cookie.is_empty() {
            ttwid.clone()
        } else {
            format!("{ttwid}; {cookie}")
        };
        let mut headers = HashMap::new();
        headers.insert("User-Agent".to_string(), UA_IPHONE.to_string());
        headers.insert("Referer".to_string(), IESDOUYIN_REFERER.to_string());
        headers.insert("Cookie".to_string(), cookie_header);
        let result: crate::ApiResult<Value> = async {
            let html = get_text(share_url, &headers, "抖音分享页").await?;
            let router_json = extract_inline_json(&html, "window._ROUTER_DATA", "</script>")
                .ok_or_else(|| {
                    Kind::Unknown.user_message(
                        "抖音分享页里没有 window._ROUTER_DATA（作品可能已删除或页面改版）",
                    )
                })?;
            extract_video_data(&router_json, id)
        }
        .await;
        match result {
            Ok(data) => return Ok(data),
            Err(e) => {
                // 只有「页面/数据不对」这一类值得换 ttwid 重试；第二次仍失败就抛出去
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| Kind::Unknown.user_message("抖音解析失败")))
}

/// 从 `window._ROUTER_DATA` 里取出作品对象。
fn extract_video_data(router_json: &str, expected_id: &str) -> crate::ApiResult<Value> {
    let router: Value = serde_json::from_str(router_json)
        .map_err(|e| Kind::Unknown.user_message(&format!("window._ROUTER_DATA 不是合法 JSON: {e}")))?;
    let loader_data = router
        .get("loaderData")
        .filter(|v| v.is_object())
        .ok_or_else(|| Kind::Unknown.user_message("window._ROUTER_DATA 里没有 loaderData"))?;
    let page = obj_any(loader_data, &["video_(id)/page"])
        .or_else(|| obj_any(loader_data, &["note_(id)/page"]))
        .ok_or_else(|| {
            Kind::Unknown.user_message(
                "window._ROUTER_DATA 里既没有 video_(id)/page 也没有 note_(id)/page",
            )
        })?;
    let video_info_res = obj_any(page, &["videoInfoRes", "video_info_res"]);
    let item_list = video_info_res
        .as_ref()
        .and_then(|v| v.get("item_list").or_else(|| v.get("itemList")))
        .and_then(Value::as_array);
    if let Some(item) = item_list.and_then(|a| a.first()) {
        return Ok(item.clone());
    }
    // 走到这里说明服务端没给作品数据：把实测到的事实带进报错里
    let echoed_id = str_any(page, &["itemId", "item_id"]);
    let detail = format!(
        "videoInfoRes={}， item_list={}， itemId={}， 请求id={}， isSpider={}",
        if video_info_res.is_some() { "存在" } else { "缺失" },
        match &item_list {
            None => "缺失".to_string(),
            Some(a) => format!("长度 {}", a.len()),
        },
        if echoed_id.is_empty() { "缺失".to_string() } else { echoed_id },
        expected_id,
        page.get("isSpider").and_then(Value::as_bool).unwrap_or(false),
    );
    Err(Kind::Unknown.user_message(&format!(
        "抖音没有返回该作品的数据（作品可能已删除或不可见，也可能被风控拦截）[{detail}]"
    )))
}

// ------------------------------------------------------------------ 隐藏 WebView 路线

/// 隐藏 WebView 从页面自己的详情响应里取回的作品事实。
struct WebPayload {
    title: String,
    author: String,
    images: Vec<String>,
    video: String,
    cover: String,
    /// 与 images 一一对应的**动图资源**（Live Photo 的短视频）；没有动图时是等长的空串。
    motions: Vec<String>,
}

/// 用隐藏 WebView 打开作品页并取回事实；拿不到返回 None。
/// ★ 走 `www.douyin.com/{note|video}/{id}`（分享域只是 302 到这里）；
/// ★ 桌面 UA 才走 PC 详情页的渲染分支；
/// ★ 钩子必须在文档开始前挂上，才能拿到页面自己发出的详情响应。
async fn fetch_via_webview(url: &str, id: &str) -> Option<WebPayload> {
    let type_path = path_type(url);
    let target = format!("https://www.douyin.com/{type_path}/{id}");
    let json = call_headless_web(
        &target,
        UA_CHROME,
        READY_CHECK_JS,
        EXTRACT_JS,
        // 页面要跑完 acrawler 挑战 → 重载 → 挂载 → 再自己发详情请求才拿到数据，
        // 实测视频页冷启动要 25s 上下，留足余量
        40_000,
        120,
        &[XHR_DETAIL_HOOK_JS.to_string()],
    )
    .await?;
    let obj: Value = serde_json::from_str(&json).ok()?;
    let error = obj.get("error").and_then(Value::as_str).unwrap_or("");
    if !error.is_empty() && error != "null" {
        return None;
    }
    // 图片与动图资源由脚本**成对**产出（同一个数据源、下标一致）
    let images = str_array(obj.get("images"));
    let motions = str_array(obj.get("motions"));
    let video = obj.get("video").and_then(Value::as_str).unwrap_or("");
    let video = if video == "null" { "" } else { video };
    if images.is_empty() && video.is_empty() {
        return None;
    }
    let clean = |v: &str| if v == "null" { String::new() } else { v.to_string() };
    Some(WebPayload {
        title: clean(obj.get("title").and_then(Value::as_str).unwrap_or("")),
        author: clean(obj.get("author").and_then(Value::as_str).unwrap_or("")),
        images,
        video: video.to_string(),
        cover: clean(obj.get("cover").and_then(Value::as_str).unwrap_or("")),
        motions,
    })
}

fn str_array(value: Option<&Value>) -> Vec<String> {
    // ★ 保留下标对齐：图集的 motions 与 images 由脚本成对产出，无动图项是空串——
    // 若过滤空串，第 2 张的动图会错挂到第 1 张静图上。空图项在构建媒体时跳过。
    value
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| match v {
                    Value::String(s) if s != "null" => s.to_string(),
                    _ => String::new(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 把 WebView 取回的事实拼成解析结果（图文优先：详情里 images 有值就是图文）。
fn build_from_webview(url: &str, id: &str, payload: WebPayload) -> VideoParseResult {
    let media_headers = build_media_headers("https://www.douyin.com/");
    let base = safe_title(&payload.title, &format!("douyin_{id}"));
    let mut medias: Vec<VideoMedia> = Vec::new();
    if !payload.images.is_empty() {
        for (index, image_url) in payload.images.iter().enumerate() {
            if image_url.trim().is_empty() {
                continue; // 与 motions 同下标跳过，保持 1:1 对齐
            }
            let motion_url = payload.motions.get(index).cloned().unwrap_or_default();
            let is_motion = !motion_url.is_empty();
            let extension = if is_motion { ".jpg".to_string() } else { image_extension(image_url) };
            medias.push(VideoMedia {
                url: image_url.clone(),
                kind: Some(VideoMediaKind::Image),
                // 动图下载后是「动态照片」JPEG，扩展名按产物给
                file_name: format!("{}_{}{}", base, index + 1, extension),
                headers: media_headers.clone(),
                // 动图（Live Photo）：带上「会动的那一半」，下载时合成动态照片
                quality: if is_motion { "动图".to_string() } else { String::new() },
                motion_url,
                ..Default::default()
            });
        }
    } else {
        medias.push(VideoMedia {
            url: payload.video.clone(),
            kind: Some(VideoMediaKind::Video),
            file_name: format!("{base}.mp4"),
            headers: media_headers.clone(),
            ..Default::default()
        });
    }
    let cover = if payload.cover.is_empty() {
        payload.images.first().cloned().unwrap_or_default()
    } else {
        payload.cover
    };
    VideoParseResult {
        platform: Some(crate::video::VideoPlatform::Douyin),
        title: payload.title,
        author: payload.author,
        cover,
        url: url.to_string(),
        medias,
        ..Default::default()
    }
}

/// 从直链里猜图片扩展名（抖音图集是 `~tplv-dy-aweme-images:q75.webp` 这类）。
fn image_extension(url: &str) -> String {
    if url.contains(".webp") {
        ".webp".to_string()
    } else if url.contains(".png") {
        ".png".to_string()
    } else if url.contains(".jpeg") || url.contains(".jpg") {
        ".jpg".to_string()
    } else {
        ".jpg".to_string()
    }
}

/// 「文档开始前」注入的 XHR 钩子：把页面**自己发出的**作品详情响应原文存到
/// `window.__yunxAwemeDetail`（与 Kotlin XHR_DETAIL_HOOK_JS 逐字一致）。
const XHR_DETAIL_HOOK_JS: &str = r#"
(function () {
  try {
    if (window.__yunxDetailHookInstalled) return;
    window.__yunxDetailHookInstalled = true;
    var rawOpen = XMLHttpRequest.prototype.open;
    var rawSend = XMLHttpRequest.prototype.send;
    XMLHttpRequest.prototype.open = function (method, url) {
      try { this.__yunxUrl = String(url || ''); } catch (e) { this.__yunxUrl = ''; }
      return rawOpen.apply(this, arguments);
    };
    XMLHttpRequest.prototype.send = function () {
      var xhr = this;
      try {
        xhr.addEventListener('load', function () {
          try {
            var url = xhr.__yunxUrl || '';
            if (url.indexOf('aweme/v1/web/aweme/detail') < 0) return;
            if (xhr.status !== 200) return;
            var text = '';
            try { text = xhr.responseText || ''; } catch (e) { text = ''; }
            if (!text) {
              try {
                var r = xhr.response;
                if (r) text = (typeof r === 'string') ? r : JSON.stringify(r);
              } catch (e) { text = ''; }
            }
            if (text) window.__yunxAwemeDetail = text;
          } catch (e) {}
        });
      } catch (e) {}
      return rawSend.apply(this, arguments);
    };
  } catch (e) {}
})()
"#;

/// 就绪判断：**两条路任一条成立即可**（XHR 钩子数据 或 真正的作品图渲染出来）。
const READY_CHECK_JS: &str = r#"
(function () {
  var raw = window.__yunxAwemeDetail;
  if (typeof raw === 'string' && raw.length > 0) return 'true';
  var imgs = document.querySelectorAll('img');
  for (var i = 0; i < imgs.length; i++) {
    if (isWorkImage(imgs[i].src || '')) return 'true';
  }
  return 'false';
  function isWorkImage(s) {
    if (!s || s.indexOf('douyinpic.com') < 0) return false;
    if (s.indexOf('WEBPC_RELATED') >= 0) return false;
    return s.indexOf('biz_tag=aweme_images') >= 0 || s.indexOf('tplv-dy-aweme-images') >= 0;
  }
})()
"#;

/// 取数：SSR（`#RENDER_DATA` 的 app.videoDetail）→ XHR 钩子 → DOM 作品图 兜底
/// （与 Kotlin EXTRACT_JS 逐字一致；图片与动图成对抽取，下标不错位）。
const EXTRACT_JS: &str = r#"
(function () {
  try {
    function firstUrl(node) {
      if (!node) return '';
      var list = node.url_list || node.urlList || null;
      if (list && list.length) return String(list[0] || '');
      return '';
    }

    function motionUrl(item) {
      if (!item) return '';
      var v = item.video;
      if (!v) return '';
      var direct = firstUrl(v.playAddr) || firstUrl(v.play_addr)
          || firstUrl(v.playApi) || firstUrl(v.play_addr_h264)
          || firstUrl(v.downloadAddr) || firstUrl(v.download_addr);
      if (direct) return direct;
      var list = v.playAddr || v.play_addr || null;
      if (list && list.length) {
        var first = list[0];
        if (first) return String(first.src || first.url || '');
      }
      return '';
    }

    function hookDetail() {
      var raw = window.__yunxAwemeDetail || '';
      if (!raw) return null;
      try {
        var root = JSON.parse(raw);
        return root.aweme_detail || root.awemeDetail || (root.data && root.data.aweme_detail) || null;
      } catch (e) { return null; }
    }

    var ssrNote = 'none';
    function readSsrDetail() {
      var node = document.querySelector('#RENDER_DATA');
      if (node && node.textContent) {
        try {
          var app = JSON.parse(decodeURIComponent(node.textContent)).app;
          if (app && app.videoDetail) { ssrNote = 'rd-ok'; return app.videoDetail; }
          ssrNote = 'rd-no-videoDetail';
        } catch (e) {
          ssrNote = 'rd-' + (e && e.name ? e.name : 'parse-fail');
        }
      } else {
        ssrNote = 'rd-missing';
      }
      try {
        var ssr = window.SSR_RENDER_DATA;
        if (ssr && ssr.app && ssr.app.videoDetail) { ssrNote += '+global-ok'; return ssr.app.videoDetail; }
        ssrNote += '+global-' + (typeof ssr);
      } catch (e) {}
      return null;
    }

    function imagesFrom(node) {
      if (!node || !node.length) return null;
      var list = [];
      var mlist = [];
      for (var i = 0; i < node.length; i++) {
        var item = node[i];
        var u = firstUrl(item);
        if (!u && item.display_image) u = firstUrl(item.display_image);
        if (!u && item.owner_watermark_image) u = firstUrl(item.owner_watermark_image);
        if (u) {
          list.push(u);
          mlist.push(motionUrl(item));
        }
      }
      if (!list.length) return null;
      return { images: list, motions: mlist };
    }

    function domWorkImages() {
      var result = [];
      var all = document.querySelectorAll('img');
      for (var i = 0; i < all.length; i++) {
        var src = all[i].src || '';
        if (src.indexOf('douyinpic') < 0) continue;
        if (src.indexOf('WEBPC_RELATED') >= 0) continue;
        var isWork = src.indexOf('biz_tag=aweme_images') >= 0 || src.indexOf('tplv-dy-aweme-images') >= 0;
        if (isWork && result.indexOf(src) < 0) result.push(src);
      }
      return result;
    }

    var hooked = hookDetail();
    var ssr = readSsrDetail();

    var images = [];
    var motions = [];
    var src = '';
    var picked = imagesFrom(ssr && ssr.images);
    if (picked) { src = 'ssr'; }
    if (!picked) {
      picked = imagesFrom(hooked && hooked.images);
      if (picked) { src = 'hook'; }
    }
    if (!picked) {
      picked = imagesFrom(hooked && hooked.image_post_info && hooked.image_post_info.images);
      if (picked) { src = 'hook'; }
    }
    if (picked) {
      images = picked.images;
      motions = picked.motions;
    } else {
      images = domWorkImages();
      src = images.length ? 'dom' : 'none';
    }

    var v = (hooked && hooked.video) || (ssr && ssr.video) || null;
    var video = '';
    if (v) {
      video = firstUrl(v.play_addr) || firstUrl(v.playAddr) || firstUrl(v.play_addr_h264);
      if (!video && v.bit_rate && v.bit_rate.length) {
        for (var i = 0; i < v.bit_rate.length; i++) {
          var candidate = firstUrl(v.bit_rate[i].play_addr);
          if (candidate) { video = candidate; break; }
        }
      }
      video = video.replace('/playwm/', '/play/');
    }

    var d = hooked || ssr;
    var author = '';
    if (d && d.author) author = d.author.nickname || d.author.unique_id || '';
    if (!author && d && d.authorInfo) author = d.authorInfo.nickname || d.authorInfo.nickName || '';

    var title = (d && d.desc) || '';
    if (!title) {
      var pageTitle = document.title || '';
      var tail = pageTitle.lastIndexOf(' - 抖音');
      if (tail > 0) pageTitle = pageTitle.substring(0, tail);
      title = pageTitle;
    }

    var motionCount = 0;
    for (var m = 0; m < motions.length; m++) {
      if (motions[m]) motionCount++;
    }

    return {
      title: title,
      author: author,
      video: video,
      images: images,
      motions: motions,
      src: src,
      motionCount: motionCount,
      ssr: ssrNote,
      cover: (v && (firstUrl(v.cover) || firstUrl(v.origin_cover))) || ''
    };
  } catch (e) {
    return { error: 'js: ' + e };
  }
})()
"#;

/// 作品页类型（`note` = 图文 / `video` = 视频）：其它形态都先按 `video` 打开 ——
/// 抖音会自己 302 到真正的作品页（图文/动图落到 `/note/<id>`）。
fn path_type(url: &str) -> &'static str {
    if type_regex()
        .captures(url)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
        == Some("note")
    {
        "note"
    } else {
        "video"
    }
}

/// 老的分享页地址（仅回退路线用）。
fn build_share_url(url: &str, id: &str) -> String {
    format!("https://www.iesdouyin.com/share/{}/{id}/", path_type(url))
}

// ------------------------------------------------------------------ 直链（回退路线）

/// (url, size, headers)
async fn resolve_video(
    video: &Value,
    media_headers: &HashMap<String, String>,
) -> Option<(String, i64, HashMap<String, String>)> {
    let play_addr = obj_any(video, &["play_addr", "playAddr"]);
    let token = extract_play_token(play_addr);
    if let Some(token) = token {
        // 优先走 play 端点：能同时拿到无水印直链与真实文件大小
        if let Some(best) = probe_play(&token, media_headers).await {
            return Some(best);
        }
    }
    // 回退：直接用 play_addr 直链，把 playwm 换成 play 去水印
    let fallback = first_url(play_addr.unwrap_or(&Value::Null))?.replace("playwm", "play");
    Some((fallback, -1, media_headers.clone()))
}

/// 有 `uri` 用 `uri`，否则遍历 play_addr 直链从 `video_id` 查询参数里取。
fn extract_play_token(play_addr: Option<&Value>) -> Option<String> {
    if let Some(uri) = play_addr.map(|p| str_any(p, &["uri"])).filter(|u| !u.is_empty()) {
        return Some(uri);
    }
    let url_list = play_addr
        .and_then(|p| p.get("url_list").or_else(|| p.get("urlList")))
        .and_then(Value::as_array)?;
    for entry in url_list {
        let entry = entry.as_str().unwrap_or("");
        if let Some(video_id) = video_id_regex().captures(entry).and_then(|c| c.get(1)) {
            let id = video_id.as_str();
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
    }
    None
}

/// 逐个清晰度探测 play 端点，取**总文件体积最大**的一路
/// （`Range: bytes=0-1` 从 Content-Range/Content-Length 拿总长；单路失败不影响其它）。
async fn probe_play(
    video_id: &str,
    media_headers: &HashMap<String, String>,
) -> Option<(String, i64, HashMap<String, String>)> {
    let mut best: Option<(String, i64, HashMap<String, String>)> = None;
    for ratio in PLAY_RATIOS {
        let url = format!("https://aweme.snssdk.com/aweme/v1/play/?video_id={video_id}&ratio={ratio}");
        let mut headers = media_headers.clone();
        headers.insert("Range".to_string(), "bytes=0-1".to_string());
        let Ok(response) = http_request(&url, "GET", &headers, None, true).await else {
            continue;
        };
        if !(200..300).contains(&response.status) {
            continue;
        }
        let size = extract_response_size(&response.headers);
        if size <= 0 {
            continue;
        }
        let candidate = (response.final_url, size, media_headers.clone());
        if best.as_ref().is_none_or(|b| candidate.1 > b.1) {
            best = Some(candidate);
        }
    }
    best
}

fn extract_response_size(headers: &HashMap<String, String>) -> i64 {
    let find = |name: &str| -> Option<String> {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    if let Some(content_range) = find("Content-Range") {
        if let Some(total) = content_range_total_regex()
            .captures(&content_range)
            .and_then(|c| c.get(1))
            .and_then(|m| m.as_str().parse::<i64>().ok())
        {
            return total;
        }
    }
    find("Content-Length")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(0)
}

/// 媒体直链请求头：只带 iOS UA + Referer（不含 Cookie，直链是 CDN 静态文件）。
fn build_media_headers(referer: &str) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), UA_IPHONE.to_string());
    headers.insert("Referer".to_string(), referer.to_string());
    headers
}

// ------------------------------------------------------------------ ttwid

async fn ensure_ttwid() -> String {
    if let Ok(guard) = cached_ttwid().lock()
        && let Some(cached) = guard.as_ref()
    {
        return cached.clone();
    }
    let fresh = register_ttwid().await;
    if let Ok(mut guard) = cached_ttwid().lock() {
        *guard = Some(fresh.clone());
    }
    fresh
}

/// 丢掉缓存里的 ttwid 并重新注册一枚（缓存那枚可能已被风控标记）。
async fn renew_ttwid() -> String {
    if let Ok(mut guard) = cached_ttwid().lock() {
        *guard = None;
    }
    let fresh = register_ttwid().await;
    if let Ok(mut guard) = cached_ttwid().lock() {
        *guard = Some(fresh.clone());
    }
    fresh
}

/// 注册匿名 ttwid。★ 这是本解析器唯一直接用底层客户端的请求：ttwid 藏在响应的
/// 多条 `Set-Cookie` 里，拍平成 Map 会取不全，必须读原始多值响应头。
async fn register_ttwid() -> String {
    let body = r#"{"region":"cn","aid":1768,"needFid":false,"service":"www.iesdouyin.com","union":true,"fid":""}"#;
    let client = crate::http::api_client().await;
    let response = match client
        .post(TTWID_REGISTER_URL)
        .header("User-Agent", UA_IPHONE)
        .header("Referer", IESDOUYIN_REFERER)
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
    {
        Ok(response) => response,
        Err(_) => return String::new(),
    };
    if !response.status().is_success() {
        return String::new();
    }
    // 多条 Set-Cookie 都要读
    let mut registered: Option<String> = None;
    for value in response.headers().get_all(reqwest::header::SET_COOKIE) {
        if let Ok(text) = value.to_str() {
            if let Some(found) = ttwid_regex().captures(text).and_then(|c| c.get(1)) {
                let ttwid = found.as_str();
                if !ttwid.is_empty() {
                    registered = Some(ttwid.to_string());
                    break;
                }
            }
        }
    }
    if registered.is_some() {
        return registered.unwrap();
    }
    // 参考实现会再请求一次 redirect_url 补全 union 注册；尽力而为
    let text = response.text().await.unwrap_or_default();
    let redirect_url = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| {
            v.get("redirect_url")
                .and_then(Value::as_str)
                .map(|s| s.to_string())
        })
        .unwrap_or_default();
    if redirect_url.is_empty() {
        return String::new();
    }
    callback_ttwid(&redirect_url).await.unwrap_or_default()
}

/// 跟随 register 返回的 `redirect_url` 再收一次 Set-Cookie（失败返回 None）。
async fn callback_ttwid(url: &str) -> Option<String> {
    let client = crate::http::no_redirect_client().await;
    let response = client
        .get(url)
        .header("User-Agent", UA_IPHONE)
        .header("Referer", IESDOUYIN_REFERER)
        .send()
        .await
        .ok()?;
    for value in response.headers().get_all(reqwest::header::SET_COOKIE) {
        if let Ok(text) = value.to_str() {
            if let Some(found) = ttwid_regex().captures(text).and_then(|c| c.get(1)) {
                let ttwid = found.as_str();
                if !ttwid.is_empty() {
                    return Some(ttwid.to_string());
                }
            }
        }
    }
    None
}

// ------------------------------------------------------------------ 工具

/// `url_list` 第一个非空 URL。
fn first_url(node: &Value) -> Option<String> {
    let url_list = node
        .get("url_list")
        .or_else(|| node.get("urlList"))
        .and_then(Value::as_array)?;
    for entry in url_list {
        if let Some(url) = entry.as_str() {
            if !url.trim().is_empty() {
                return Some(url.to_string());
            }
        }
    }
    None
}

fn video_file_name(id: &str, title: &str) -> String {
    format!("{}.mp4", safe_title(title, &format!("douyin_{id}")))
}

fn image_file_name(id: &str, title: &str, index: usize) -> String {
    format!("{}_{}.jpg", safe_title(title, &format!("douyin_{id}")), index)
}

/// 清洗标题里的非法文件名字符并截断到 80 字符。
fn safe_title(title: &str, fallback: &str) -> String {
    let cleaned = crate::download::sanitize_name(title);
    let truncated: String = cleaned.chars().take(80).collect();
    if truncated.is_empty() {
        fallback.to_string()
    } else {
        truncated
    }
}

/// 候选键取串（snake_case / camelCase 混用兜底）。
fn str_any(v: &Value, keys: &[&str]) -> String {
    for key in keys {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return s.to_string();
            }
        }
    }
    String::new()
}

fn str_any_nonempty(v: &Value, keys: &[&str]) -> Option<String> {
    let s = str_any(v, keys);
    (!s.is_empty()).then_some(s)
}

fn long_any(v: &Value, keys: &[&str]) -> i64 {
    for key in keys {
        if let Some(n) = v.get(key).and_then(Value::as_i64) {
            return n;
        }
    }
    0
}

fn obj_any<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    for key in keys {
        if let Some(obj) = v.get(key).filter(|o| o.is_object()) {
            return Some(obj);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_type_detection() {
        assert_eq!(path_type("https://www.douyin.com/video/123"), "video");
        assert_eq!(path_type("https://www.douyin.com/note/123"), "note");
        assert_eq!(path_type("https://www.iesdouyin.com/share/note/123/"), "note");
        assert_eq!(path_type("https://www.iesdouyin.com/share/slides/123/"), "video");
    }

    #[test]
    fn share_url_builds() {
        assert_eq!(
            build_share_url("https://v.douyin.com/x/?x=1", "123"),
            "https://www.iesdouyin.com/share/video/123/"
        );
    }

    #[test]
    fn image_extension_guess() {
        assert_eq!(image_extension("https://p3.douyinpic.com/a~tplv-dy-aweme-images:q75.webp"), ".webp");
        assert_eq!(image_extension("https://p3.douyinpic.com/a.png"), ".png");
        assert_eq!(image_extension("https://p3.douyinpic.com/a.jpeg"), ".jpg");
        assert_eq!(image_extension("https://p3.douyinpic.com/a"), ".jpg");
    }

    #[test]
    fn extract_router_data_item() {
        let router = serde_json::json!({
            "loaderData": {
                "video_(id)/page": {
                    "videoInfoRes": { "item_list": [ { "desc": "你好", "video": {} } ] }
                }
            }
        });
        let data = extract_video_data(&router.to_string(), "123").unwrap();
        assert_eq!(data.get("desc").and_then(Value::as_str), Some("你好"));
    }

    #[test]
    fn extract_router_data_missing_item_lists_facts() {
        let router = serde_json::json!({
            "loaderData": { "video_(id)/page": { "itemId": "456", "isSpider": true } }
        });
        let err = extract_video_data(&router.to_string(), "123").unwrap_err();
        assert!(err.contains("请求id=123"), "报错应带上请求 id：{err}");
        assert!(err.contains("isSpider=true"), "报错应带上风控标记：{err}");
    }

    #[test]
    fn play_token_from_uri_or_url() {
        let with_uri = serde_json::json!({"uri": "v0300abc"});
        assert_eq!(extract_play_token(Some(&with_uri)).as_deref(), Some("v0300abc"));
        let with_url = serde_json::json!({
            "uri": "",
            "url_list": ["https://aweme.snssdk.com/play/?video_id=v12345&ratio=720p"]
        });
        assert_eq!(extract_play_token(Some(&with_url)).as_deref(), Some("v12345"));
        assert!(extract_play_token(Some(&serde_json::json!({}))).is_none());
    }

    #[test]
    fn response_size_from_headers() {
        let mut headers = HashMap::new();
        headers.insert("Content-Range".to_string(), "bytes 0-1/12345".to_string());
        assert_eq!(extract_response_size(&headers), 12345);
        let mut headers = HashMap::new();
        headers.insert("content-length".to_string(), " 678 ".to_string());
        assert_eq!(extract_response_size(&headers), 678);
    }

    #[test]
    fn safe_title_sanitized_and_bounded() {
        assert_eq!(safe_title("a/b:c*d", "fallback"), "a_b_c_d");
        let long: String = std::iter::repeat('长').take(100).collect();
        assert_eq!(safe_title(&long, "f").chars().count(), 80);
        assert_eq!(safe_title("", "douyin_1"), "douyin_1");
    }
}
