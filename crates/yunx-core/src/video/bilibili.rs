//! 哔哩哔哩视频解析（BilibiliParser.kt 的 Rust 移植 + WBI 签名）。
//!
//! 数据来源（都是公开的 web 接口）：
//! 1. `x/web-interface/view` 取 bvid/aid/cid/标题/作者/封面/时长（含 `?p=` 分 P）；
//! 2. 已登录：`x/player/playurl?fnval=4048` 取 **DASH 分轨**（视频轨 + 音轨，优先 AVC），
//!    下载后由 DashMuxer/ffmpeg 合轨；同时再取一次 `fnval=1&platform=html5` 的单文件 mp4
//!    只用于在线预览；
//! 3. 未登录 / DASH 不可用：`fnval=1&platform=html5&high_quality=1` 取单文件 `durl[0]`。
//!
//! ★ WBI 签名（Kotlin 版当时还没做，TODO 项）：B 站 `playurl` 已要求 WBI 签名 ——
//!   从 `x/web-interface/nav` 拿 `wbi_img.img_url/sub_url` 推导 mixinKey（打乱表），
//!   参数排序 + `w_rid=md5(query + mixinKey)`。签名失败时退回未签名请求（老接口偶尔还放行）。
//!
//! ★ buvid：匿名请求缺 `buvid3` Cookie 容易被 -352 风控；未登录时自动生成并缓存一枚。
//!
//! ★ DASH 直链首选**非 PCDN** 的官方镜像（`*.mcdn.bilivideo.cn` 单连接限速严重）。

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::video::{
    UA_CHROME, VideoMedia, VideoMediaKind, VideoParseErrorKind as Kind, VideoParseResult,
    VideoQuality, get_json,
};

const VIEW_URL: &str = "https://api.bilibili.com/x/web-interface/view";
const PLAY_URL: &str = "https://api.bilibili.com/x/player/playurl";
const NAV_URL: &str = "https://api.bilibili.com/x/web-interface/nav";

/// DASH 视频流的编码编号：7 = AVC(H.264)，12 = HEVC，13 = AV1。
const CODEC_AVC: i64 = 7;

/// WBI mixinKey 打乱表（bilibili-API-collect / wbi.ts 的 mixinKeyEncTab）。
const MIXIN_TAB: [u8; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19,
    29, 28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4,
    22, 25, 54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
];

fn page_param() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)[?&]p=(\d+)").unwrap())
}

/// 链接里请求的分P编号；没带 `p` 或值非法时按第一P处理。
fn requested_page(url: &str) -> i64 {
    page_param()
        .captures(url)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok())
        .filter(|p| *p > 0)
        .unwrap_or(1)
}

/// 从 `pages[]` 里取请求的分P（以每项 `page` 字段为准；缺字段退回 1-based 下标；
/// 越界回到第一P）。
fn resolve_page<'a>(data: &'a Value, requested_page: i64) -> Option<&'a Value> {
    let pages = data.get("pages")?.as_array()?;
    if pages.is_empty() {
        return None;
    }
    let requested = requested_page.max(1);
    for page in pages {
        if page.get("page").and_then(Value::as_i64).unwrap_or(-1) == requested {
            return Some(page);
        }
    }
    let index = requested as usize - 1;
    pages.get(index).or_else(|| pages.first())
}

/// 页面/接口请求头：Referer 必须是 bilibili.com，否则会被风控挡。
fn api_headers(cookie: &str, buvid: &str) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), UA_CHROME.to_string());
    headers.insert("Referer".to_string(), "https://www.bilibili.com/".to_string());
    let mut cookie_header = String::new();
    if !cookie.trim().is_empty() {
        cookie_header.push_str(cookie.trim());
    }
    if !buvid.is_empty() {
        if !cookie_header.is_empty() {
            cookie_header.push_str("; ");
        }
        cookie_header.push_str("buvid3=");
        cookie_header.push_str(buvid);
    }
    if !cookie_header.is_empty() {
        headers.insert("Cookie".to_string(), cookie_header);
    }
    headers
}

/// 下载直链的请求头：★ 必须带 Referer（B 站 CDN 会校验来源，缺了 403）。
fn media_headers(cookie: &str) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), UA_CHROME.to_string());
    headers.insert("Referer".to_string(), "https://www.bilibili.com/".to_string());
    if !cookie.trim().is_empty() {
        headers.insert("Cookie".to_string(), cookie.trim().to_string());
    }
    headers
}

/// 进程内缓存的匿名 buvid3（未登录时带上，降低 -352 风控概率）。
fn cached_buvid3() -> String {
    let store = crate::kv::named("misc");
    if let Some(existing) = store.get("bilibili_buvid3") {
        if !existing.is_empty() {
            return existing;
        }
    }
    let fresh = format!("{}infoc", crate::security::random_bytes(16).iter().map(|b| format!("{b:02x}")).collect::<String>());
    store.put("bilibili_buvid3", &fresh);
    fresh
}

/// WBI 签名密钥缓存（img_key/sub_key 一起换，进程内缓存 + TTL）。
/// B 站每日轮换密钥：长期驻留的 yunx-web 若永久缓存，跨天后签名全 -352。
fn wbi_keys_cache() -> &'static std::sync::RwLock<Option<((String, String), i64)>> {
    static CACHE: OnceLock<std::sync::RwLock<Option<((String, String), i64)>>> = OnceLock::new();
    CACHE.get_or_init(|| std::sync::RwLock::new(None))
}

/// WBI 密钥缓存有效期（2 小时：远小于每日轮换周期，多一次 nav 请求可忽略）。
const WBI_KEYS_TTL_MS: i64 = 2 * 60 * 60 * 1000;

async fn fetch_wbi_keys(headers: &HashMap<String, String>) -> Option<(String, String)> {
    let now = crate::db::now_millis();
    if let Ok(guard) = wbi_keys_cache().read()
        && let Some((keys, at)) = guard.as_ref()
        && now - at < WBI_KEYS_TTL_MS
    {
        return Some(keys.clone());
    }
    let json = get_json(NAV_URL, headers, "B站登录态信息").await.ok()?;
    let wbi = json.get("data")?.get("wbi_img")?;
    let filename = |url: &str| -> String {
        url.rsplit('/').next().unwrap_or("").split('.').next().unwrap_or("").to_string()
    };
    let img_key = wbi.get("img_url").and_then(Value::as_str).map(|u| filename(u))?;
    let sub_key = wbi.get("sub_url").and_then(Value::as_str).map(|u| filename(u))?;
    if img_key.is_empty() || sub_key.is_empty() {
        return None;
    }
    let keys = (img_key, sub_key);
    if let Ok(mut guard) = wbi_keys_cache().write() {
        *guard = Some((keys.clone(), now));
    }
    Some(keys)
}

/// mixinKey 推导：img_key + sub_key 拼成 64 字符，按打乱表取前 32 个位置。
pub(crate) fn mix_key(img_key: &str, sub_key: &str) -> String {
    let raw: Vec<char> = format!("{img_key}{sub_key}").chars().collect();
    MIXIN_TAB
        .iter()
        .filter_map(|i| raw.get(*i as usize).copied())
        .take(32)
        .collect()
}

/// 引用编码（对齐 Python urlencode 的 quote_plus：非保留字符原样、空格 → `+`）。
fn quote_plus(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(*byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// WBI 参数签名（对齐 bilibili-API-collect 的 enc_wbi）：
/// 补 `wts`、值过滤 `!'()*`、按 key 排序、`w_rid = md5(query + mixinKey)`。
pub(crate) fn enc_wbi(params: &[(String, String)], img_key: &str, sub_key: &str, wts: i64) -> String {
    let mixin = mix_key(img_key, sub_key);
    let mut map: std::collections::BTreeMap<&str, String> = std::collections::BTreeMap::new();
    for (k, v) in params {
        let filtered: String = v.chars().filter(|c| !"!'()*".contains(*c)).collect();
        map.insert(k.as_str(), filtered);
    }
    map.insert("wts", wts.to_string());
    let query: String =
        map.iter().map(|(k, v)| format!("{k}={}", quote_plus(v))).collect::<Vec<_>>().join("&");
    let rid = crate::security::md5_hex(format!("{query}{mixin}").as_bytes());
    format!("{query}&w_rid={rid}")
}

/// 组带 WBI 签名的 playurl 地址；拿不到密钥时退回未签名（老接口偶尔放行）。
async fn signed_play_url(params: &[(String, String)], headers: &HashMap<String, String>) -> String {
    let mut pairs: Vec<(String, String)> = params.to_vec();
    if let Some((img, sub)) = fetch_wbi_keys(headers).await {
        let wts = chrono::Utc::now().timestamp();
        return format!("{PLAY_URL}?{}", enc_wbi(&pairs, &img, &sub, wts));
    }
    pairs.push(("fnver".to_string(), "0".to_string()));
    let query: String =
        pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
    format!("{PLAY_URL}?{query}")
}

/// 解析入口（签名冻结：video/mod.rs::parse_video 分发依赖）。
pub async fn parse(
    url: &str,
    id: &str,
    cookie: Option<&str>,
    quality_qn: Option<i64>,
) -> crate::ApiResult<VideoParseResult> {
    let cookie = cookie.unwrap_or("").trim();
    let buvid = if cookie.is_empty() { cached_buvid3() } else { String::new() };
    let headers = api_headers(cookie, &buvid);

    let view_url = if id.len() >= 2 && id[..2].eq_ignore_ascii_case("bv") {
        format!("{VIEW_URL}?bvid={id}")
    } else {
        format!("{VIEW_URL}?aid={}", id.strip_prefix("av").unwrap_or(id))
    };
    let view = get_json(&view_url, &headers, "B站视频信息").await?;
    let code = view.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        let message = view.get("message").and_then(Value::as_str).unwrap_or("");
        return Err(Kind::NotFound
            .user_message(&format!("B站视频信息接口返回 code={code} msg={message}")));
    }
    let data = view
        .get("data")
        .filter(|d| d.is_object())
        .ok_or_else(|| Kind::Unknown.user_message("B站视频信息缺少 data 字段"))?;

    let bvid = str_of(data, "bvid");
    let requested = requested_page(url);
    let page = resolve_page(data, requested);
    let cid = page
        .and_then(|p| p.get("cid").and_then(Value::as_i64))
        .filter(|c| *c > 0)
        .or_else(|| data.get("cid").and_then(Value::as_i64))
        .unwrap_or(0);
    if bvid.is_empty() || cid <= 0 {
        return Err(Kind::Unknown.user_message("B站视频信息缺少 bvid/cid"));
    }

    let title = str_of(data, "title");
    let page_number = page
        .and_then(|p| p.get("page").and_then(Value::as_i64))
        .filter(|p| *p > 0)
        .unwrap_or(requested);
    let mut file_base = crate::download::sanitize_name(&title);
    file_base.truncate_chars(80);
    let file_base = if file_base.is_empty() {
        format!("bilibili_{bvid}")
    } else if page_number > 1 {
        format!("{file_base}_P{page_number}")
    } else {
        file_base
    };
    // ① 已登录才试 DASH 高清：音视频分离的两路流，下载时合轨。
    //    ★ 未登录不试：匿名拿到的 DASH 往往也是最低清，不值得引入更长、更易失败的合轨链路。
    if !cookie.is_empty() {
        if let Some(dash) = dash_quality(&bvid, cid, quality_qn, &headers).await {
            let media = VideoMedia {
                url: dash.video_url.clone(),
                kind: Some(VideoMediaKind::Video),
                file_name: format!("{file_base}.mp4"),
                headers: media_headers(cookie),
                // quality 会拼进下载文件名（`标题_1080P.mp4`），别带额外说明文字
                quality: quality_label(dash.quality),
                audio_url: dash.audio_url.clone(),
                audio_headers: media_headers(cookie),
                // 分轨流不能直接预览（.m4s + 两路），另取一份单文件直链给预览用
                preview_url: merged_preview_url(&bvid, cid, &headers).await,
                ..Default::default()
            };
            return Ok(build_result(
                data,
                &bvid,
                media,
                dash.qualities,
                dash.quality,
                page_number,
            ));
        }
    }

    // ② 退回单文件 durl（未登录 / DASH 不可用）：能直接下载播放，代价是清晰度偏低
    let play_params: Vec<(String, String)> = vec![
        ("bvid".into(), bvid.clone()),
        ("cid".into(), cid.to_string()),
        ("qn".into(), quality_qn.filter(|q| *q > 0).unwrap_or(80).to_string()),
        ("fnval".into(), "1".into()),
        ("fnver".into(), "0".into()),
        ("fourk".into(), "1".into()),
        ("platform".into(), "html5".into()),
        ("high_quality".into(), "1".into()),
    ];
    let play_url = signed_play_url(&play_params, &headers).await;
    let play = get_json(&play_url, &headers, "B站取直链").await?;
    let play_data = play.get("data");
    let durl = play_data.and_then(|d| d.get("durl")).and_then(Value::as_array);
    if durl.is_none_or(|a| a.is_empty()) {
        let code = play.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let message = play.get("message").and_then(Value::as_str).unwrap_or("");
        return Err(Kind::Unsupported.user_message(&format!(
            "B站既未返回单文件直链、也未返回可合轨的分轨流（code={code} msg={message}）：该视频可能是番剧/付费内容"
        )));
    }
    let first = &durl.unwrap()[0];
    let url_str = first.get("url").and_then(Value::as_str).unwrap_or("");
    if url_str.is_empty() {
        return Err(Kind::Blocked.user_message("B站直链为空（可能需要登录或已被风控）"));
    }
    let selected_qn = play_data
        .and_then(|d| d.get("quality"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let media = VideoMedia {
        url: https_url(url_str),
        kind: Some(VideoMediaKind::Video),
        file_name: format!("{file_base}.mp4"),
        size: first.get("size").and_then(Value::as_i64).unwrap_or(-1),
        headers: media_headers(cookie),
        quality: quality_label(selected_qn),
        ..Default::default()
    };
    let qualities = play_data.map(quality_options).unwrap_or_default();
    Ok(build_result(data, &bvid, media, qualities, selected_qn, page_number))
}

/// 组装解析结果（DASH 与单文件两条路径共用）。
fn build_result(
    data: &Value,
    bvid: &str,
    media: VideoMedia,
    qualities: Vec<VideoQuality>,
    selected_qn: i64,
    page_number: i64,
) -> VideoParseResult {
    let owner = data.get("owner");
    VideoParseResult {
        platform: Some(crate::video::VideoPlatform::Bilibili),
        title: str_of(data, "title"),
        author: owner.map(|o| str_of(o, "name")).unwrap_or_default(),
        avatar: owner.map(|o| str_of(o, "face")).unwrap_or_default(),
        cover: https_url(&str_of(data, "pic")),
        text: str_of(data, "desc"),
        timestamp_seconds: data.get("pubdate").and_then(Value::as_i64).unwrap_or(0),
        url: if page_number > 1 {
            format!("https://www.bilibili.com/video/{bvid}?p={page_number}")
        } else {
            format!("https://www.bilibili.com/video/{bvid}")
        },
        medias: vec![media],
        notice: String::new(),
        qualities,
        selected_qn,
    }
}

/// DASH 分轨直链（视频轨 + 音轨 + 清晰度编号 + 可选档位）。
struct DashStream {
    video_url: String,
    audio_url: String,
    quality: i64,
    qualities: Vec<VideoQuality>,
}

/// 取 DASH 分轨直链：视频轨取目标清晰度（qn 为空则取最高）、音轨取码率最高的一路。
/// 任何一步不对都返回 None，由调用方退回单文件路径 —— 宁可低清可用，也不要在这里抛错。
async fn dash_quality(
    bvid: &str,
    cid: i64,
    qn: Option<i64>,
    headers: &HashMap<String, String>,
) -> Option<DashStream> {
    let params: Vec<(String, String)> = vec![
        ("bvid".into(), bvid.to_string()),
        ("cid".into(), cid.to_string()),
        ("qn".into(), qn.filter(|q| *q > 0).unwrap_or(120).to_string()),
        ("fnval".into(), "4048".into()),
        ("fnver".into(), "0".into()),
        ("fourk".into(), "1".into()),
    ];
    let url = signed_play_url(&params, headers).await;
    let json = get_json(&url, headers, "B站取 DASH 直链").await.ok()?;
    let data = json.get("data")?;
    let dash = data.get("dash")?;
    let videos = dash.get("video")?.as_array()?;
    let audios = dash.get("audio")?.as_array()?;

    let best_video = pick_video_track(videos, qn)?;
    let best_audio = audios
        .iter()
        .max_by_key(|a| a.get("id").and_then(Value::as_i64).unwrap_or(0))?;

    // 直链字段名有两种（baseUrl / base_url），且可能被下发成 JSON null
    let video_url = dash_preferred_url(best_video)?;
    let audio_url = dash_preferred_url(best_audio)?;
    Some(DashStream {
        video_url,
        audio_url,
        quality: best_video.get("id").and_then(Value::as_i64).unwrap_or(0),
        qualities: quality_options(data),
    })
}

/// 从 `dash.video` 里挑一路视频轨：优先 AVC（codecid=7，兼容性最好）；
/// 指定 qn 时优先取该档；该档缺失则取不高于它的最高档；全都高于 qn 时退回最高档。
fn pick_video_track(videos: &[Value], qn: Option<i64>) -> Option<&Value> {
    if videos.is_empty() {
        return None;
    }
    let id_of = |v: &Value| v.get("id").and_then(Value::as_i64).unwrap_or(0);
    let pool: Vec<&Value> = {
        let avc: Vec<&Value> = videos
            .iter()
            .filter(|v| v.get("codecid").and_then(Value::as_i64).unwrap_or(0) == CODEC_AVC)
            .collect();
        if avc.is_empty() { videos.iter().collect() } else { avc }
    };
    if let Some(qn) = qn.filter(|q| *q > 0) {
        return pool
            .iter()
            .copied()
            .find(|v| id_of(v) == qn)
            .or_else(|| pool.iter().copied().filter(|v| id_of(v) <= qn).max_by_key(|v| id_of(v)))
            .or_else(|| pool.iter().copied().max_by_key(|v| id_of(v)));
    }
    pool.iter().copied().max_by_key(|v| id_of(v))
}

/// 解析可选清晰度档位：优先 `support_formats[]`（new_description 最准），
/// 老接口只给 `accept_quality[]` / `accept_description[]` 时兜底；按 qn 从高到低排序。
fn quality_options(data: &Value) -> Vec<VideoQuality> {
    let mut out: Vec<(i64, String)> = Vec::new();
    let push = |out: &mut Vec<(i64, String)>, qn: i64, label: String| {
        if qn > 0 && !out.iter().any(|(q, _)| *q == qn) {
            out.push((qn, label));
        }
    };
    if let Some(formats) = data.get("support_formats").and_then(Value::as_array) {
        for o in formats {
            let q = o.get("quality").and_then(Value::as_i64).unwrap_or(-1);
            if q <= 0 {
                continue;
            }
            let label = {
                let new_desc = str_of(o, "new_description");
                if !new_desc.is_empty() {
                    new_desc
                } else {
                    let display = str_of(o, "display_desc");
                    if !display.is_empty() { display } else { quality_label(q) }
                }
            };
            push(&mut out, q, label);
        }
    }
    if out.is_empty()
        && let Some(qs) = data.get("accept_quality").and_then(Value::as_array)
    {
        let ds = data.get("accept_description").and_then(Value::as_array);
        for (i, qv) in qs.iter().enumerate() {
            let q = qv.as_i64().unwrap_or(-1);
            if q <= 0 {
                continue;
            }
            let label = ds
                .and_then(|d| d.get(i))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && *s != "null")
                .map(|s| s.to_string())
                .unwrap_or_else(|| quality_label(q));
            push(&mut out, q, label);
        }
    }
    out.sort_by(|a, b| b.0.cmp(&a.0));
    out.into_iter().map(|(qn, label)| VideoQuality { qn, label }).collect()
}

/// 该 DASH 流的首选直链：baseUrl 在前，backupUrl 随后（去重、规范化 https），
/// 优先非 PCDN 的官方 CDN，全为 PCDN 时退回 baseUrl。
fn dash_preferred_url(track: &Value) -> Option<String> {
    let mut urls: Vec<String> = Vec::new();
    let mut push = |u: String| {
        if !u.is_empty() && u != "null" && !urls.contains(&u) {
            urls.push(u);
        }
    };
    let base = str_of(track, "baseUrl");
    if base.is_empty() {
        push(str_of(track, "base_url"));
    } else {
        push(base);
    }
    for key in ["backupUrl", "backup_url"] {
        if let Some(arr) = track.get(key).and_then(Value::as_array) {
            for raw in arr {
                if let Some(s) = raw.as_str() {
                    let secured = https_url(s);
                    push(secured);
                }
            }
        }
    }
    urls.iter().find(|u| !is_pcdn(u)).cloned().or_else(|| urls.first().cloned())
}

/// PCDN 节点（去中心化分发，单连接限速严重）：主机名里带 mcdn。
fn is_pcdn(url: &str) -> bool {
    let host = url.split("://").nth(1).unwrap_or("").split('/').next().unwrap_or("");
    host.to_lowercase().contains("mcdn")
}

/// 取「单文件 mp4」直链专供**在线预览**（fnval=1&platform=html5）。
/// 失败返回空串（预览端会退回主直链）。
async fn merged_preview_url(bvid: &str, cid: i64, headers: &HashMap<String, String>) -> String {
    let params: Vec<(String, String)> = vec![
        ("bvid".into(), bvid.to_string()),
        ("cid".into(), cid.to_string()),
        ("qn".into(), "80".into()),
        ("fnval".into(), "1".into()),
        ("fnver".into(), "0".into()),
        ("fourk".into(), "1".into()),
        ("platform".into(), "html5".into()),
        ("high_quality".into(), "1".into()),
    ];
    let url = signed_play_url(&params, headers).await;
    let Ok(json) = get_json(&url, headers, "B站取预览直链").await else {
        return String::new();
    };
    let raw = json
        .get("data")
        .and_then(|d| d.get("durl"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|o| o.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("");
    https_url(raw)
}

/// B站清晰度编号 → 展示文案（只列常见的几档，其余原样显示编号）。
fn quality_label(qn: i64) -> String {
    match qn {
        6 | 7 => "240P".to_string(),
        16 => "360P".to_string(),
        32 => "480P".to_string(),
        64 => "720P".to_string(),
        74 => "720P60".to_string(),
        80 => "1080P".to_string(),
        112 => "1080P+".to_string(),
        116 => "1080P60".to_string(),
        120 => "4K".to_string(),
        _ if qn > 0 => format!("画质 {qn}"),
        _ => String::new(),
    }
}

/// 接口偶尔给 `//` 开头的协议相对地址。
fn https_url(url: &str) -> String {
    if url.is_empty() {
        return String::new();
    }
    if let Some(rest) = url.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        url.to_string()
    }
}

/// serde JSON 字段取串（缺字段 / JSON null / "null" 一律空串）。
fn str_of(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && *s != "null")
        .unwrap_or("")
        .to_string()
}

/// 截断辅助：按字符数截断（对齐 Kotlin String.take）。
trait TruncateChars {
    fn truncate_chars(&mut self, max: usize);
}

impl TruncateChars for String {
    fn truncate_chars(&mut self, max: usize) {
        if self.chars().count() > max {
            *self = self.chars().take(max).collect();
        }
    }
}

// ---------------------------------------------------------------------------
// 测试（BilibiliParserTest.kt 的可移植用例 + WBI 固定向量）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// BilibiliParserTest.extractsPageNumberFromBilibiliUrl
    #[test]
    fn extracts_page_number_from_bilibili_url() {
        assert_eq!(
            requested_page("https://www.bilibili.com/video/BV1xx411c7mD?spm_id_from=333.999&p=2"),
            2
        );
        assert_eq!(requested_page("https://www.bilibili.com/video/BV1xx411c7mD?p=3"), 3);
    }

    /// BilibiliParserTest.defaultsToFirstPageWhenPageIsMissingOrInvalid
    #[test]
    fn defaults_to_first_page_when_page_is_missing_or_invalid() {
        assert_eq!(requested_page("https://www.bilibili.com/video/BV1xx411c7mD"), 1);
        assert_eq!(requested_page("https://www.bilibili.com/video/BV1xx411c7mD?p=abc"), 1);
        assert_eq!(requested_page("https://www.bilibili.com/video/BV1xx411c7mD?p=0"), 1);
    }

    fn pages(entries: &[(i64, i64)]) -> Value {
        let arr: Vec<Value> = entries
            .iter()
            .map(|(page, cid)| serde_json::json!({"page": page, "cid": cid, "part": format!("P{page}")}))
            .collect();
        serde_json::json!({ "pages": arr })
    }

    /// BilibiliParserTest.selectsRequestedPageByPageNumber
    #[test]
    fn selects_requested_page_by_page_number() {
        let data = pages(&[(1, 111), (2, 222), (3, 333)]);
        assert_eq!(
            resolve_page(&data, 2).and_then(|p| p.get("cid")).and_then(Value::as_i64),
            Some(222)
        );
        assert_eq!(
            resolve_page(&data, 3).and_then(|p| p.get("cid")).and_then(Value::as_i64),
            Some(333)
        );
    }

    /// BilibiliParserTest.fallsBackToFirstPageWhenRequestedPageIsOutOfRange
    #[test]
    fn falls_back_to_first_page_when_requested_page_is_out_of_range() {
        let data = pages(&[(1, 111), (2, 222)]);
        assert_eq!(
            resolve_page(&data, 9).and_then(|p| p.get("page")).and_then(Value::as_i64),
            Some(1)
        );
        assert!(resolve_page(&serde_json::json!({}), 2).is_none());
    }

    /// BilibiliParserTest.usesIndexWhenPagesHaveNoPageNumber
    #[test]
    fn uses_index_when_pages_have_no_page_number() {
        let legacy = serde_json::json!({
            "pages": [{"cid": 111}, {"cid": 222}]
        });
        assert_eq!(
            resolve_page(&legacy, 2).and_then(|p| p.get("cid")).and_then(Value::as_i64),
            Some(222)
        );
    }

    /// WBI 固定向量（bilibili-API-collect 文档样例）：
    /// img_key + sub_key → mixinKey = "ea1db124af3c7062474693fa704f4ff8"
    #[test]
    fn wbi_mix_key_vector() {
        let img_key = "7cd084941338484aae1ad9425b84077c";
        let sub_key = "4932caff0ff746eab6f01bf08b70ac45";
        assert_eq!(mix_key(img_key, sub_key), "ea1db124af3c7062474693fa704f4ff8");
    }

    /// WBI 签名固定向量：params{foo=114,bar=514,baz=1919810} + wts=1702204800
    /// → query 按字典序，w_rid = md5(query+mixinKey)。
    #[test]
    fn wbi_enc_wbi_vector() {
        let img_key = "7cd084941338484aae1ad9425b84077c";
        let sub_key = "4932caff0ff746eab6f01bf08b70ac45";
        let params = vec![
            ("foo".to_string(), "114".to_string()),
            ("bar".to_string(), "514".to_string()),
            ("baz".to_string(), "1919810".to_string()),
        ];
        let signed = enc_wbi(&params, img_key, sub_key, 1702204800);
        // 参数按 key 排序：bar < baz < foo < wts
        assert!(signed.starts_with("bar=514&baz=1919810&foo=114&wts=1702204800&w_rid="));
        // md5("bar=514&baz=1919810&foo=114&wts=1702204800" + mixin) —— 用独立工具核算的固定值
        let w_rid = signed.rsplit("w_rid=").next().unwrap();
        assert_eq!(w_rid, "f1534ef4266290fe9661773c80e69b34");
        assert_eq!(w_rid.len(), 32);
    }

    /// 值里需要 URL 编码 / 过滤 `!'()*` 的字符。
    #[test]
    fn wbi_quote_and_filter() {
        assert_eq!(quote_plus("a b+c&d=e"), "a+b%2Bc%26d%3De");
        let img = "7cd084941338484aae1ad9425b84077c";
        let sub = "4932caff0ff746eab6f01bf08b70ac45";
        let signed = enc_wbi(&[("k".to_string(), "a!b'c".to_string())], img, sub, 1);
        assert!(signed.starts_with("k=abc&wts=1&"), "!'()* 应被过滤：{signed}");
    }

    #[test]
    fn pcdn_preferred() {
        // mcdn 才是 PCDN（单连接限速严重）；官方镜像不是
        assert!(is_pcdn("https://xy111.mcdn.bilivideo.cn:8082/y"));
        assert!(!is_pcdn("https://upos-sz-mirror08c.bilivideo.com/x"));
        assert!(is_pcdn("https://MCDN.bilivideo.com/z"), "主机名匹配不区分大小写");
    }

    #[test]
    fn quality_label_map() {
        assert_eq!(quality_label(80), "1080P");
        assert_eq!(quality_label(120), "4K");
        assert_eq!(quality_label(0), "");
        assert_eq!(quality_label(125), "画质 125");
    }

    #[test]
    fn quality_options_from_support_formats() {
        let data = serde_json::json!({
            "support_formats": [
                {"quality": 80, "new_description": "1080P 高清", "display_desc": "1080P"},
                {"quality": 64, "new_description": "", "display_desc": "720P"},
                {"quality": 32, "new_description": "", "display_desc": ""}
            ]
        });
        let options = quality_options(&data);
        assert_eq!(options.len(), 3);
        assert_eq!(options[0].qn, 80);
        assert_eq!(options[0].label, "1080P 高清");
        assert_eq!(options[1].label, "720P");
        assert_eq!(options[2].label, "480P"); // 兜底文案
    }
}
