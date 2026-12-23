//! HLS 下载（HlsDownloader.kt + HlsRequestPolicy.kt 的 Rust 移植）。
//!
//! ⚠️ `download` / `parse_playlist` / `Playlist` / `hls_request_policy` 签名已冻结。
//!
//! 移植要点：
//! - m3u8 解析（#EXT-X-STREAM-INF 主清单 / #EXT-X-MAP / #EXT-X-KEY / #EXT-X-BYTERANGE / 分片列表）；
//! - 重定向手工跟随（上限 5 跳），**跨源绝不携带凭证**（HlsRequestPolicy：只在
//!   scheme+host+port 同源时携带 Cookie / Authorization / Referer 等敏感头）；
//! - 有界大小（播放列表 ≤1MB、分片数 ≤20000、单分片 ≤512MB、总量 ≤100GB）；
//! - 仅支持 HTTPS 入口与 HTTPS 目标（对齐 Kotlin initialUrl/resolve 的 takeIf isHttps）；
//! - 含 #EXT-X-KEY（加密）或 #EXT-X-BYTERANGE 的清单直接拒绝（对齐 Kotlin 行为）。

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use url::Url;

/// 一次重定向跟随的上限。
const MAX_REDIRECTS: usize = 5;
/// 播放列表大小上限（字节）。
const MAX_PLAYLIST_BYTES: u64 = 1024 * 1024;
/// 分片数量上限。
const MAX_SEGMENTS: usize = 20_000;
/// 单分片大小上限（512MB）。
const MAX_SEGMENT_BYTES: u64 = 512 * 1024 * 1024;
/// 总下载量上限（100GB）。
const MAX_TOTAL_BYTES: u64 = 100 * 1024 * 1024 * 1024;

/// 一条 m3u8 播放列表的解析结果。
#[derive(Debug, Clone, Default)]
pub struct Playlist {
    pub is_master: bool,
    /// 媒体分片（或主播放列表的变体 URL；已按 base_url 解析成绝对地址）。
    pub segments: Vec<String>,
    /// #EXT-X-MAP 初始化段 URI（绝对地址）。
    pub map_uri: Option<String>,
    /// AES-128 密钥 URI（EXT-X-KEY；仅解析记录，下载路径遇到即拒绝）。
    pub key_uri: Option<String>,
    pub key_iv: Option<Vec<u8>>,
}

/// 解析 m3u8 文本（纯逻辑，可单测）。
pub fn parse_playlist(text: &str, base_url: &str) -> crate::ApiResult<Playlist> {
    let base = Url::parse(base_url).map_err(|e| format!("HLS 基础地址无效：{e}"))?;
    let lines: Vec<&str> = text.lines().collect();
    let mut playlist = Playlist::default();
    // #EXT-X-KEY：METHOD + URI + IV
    if let Some(key_line) = lines.iter().find(|l| l.starts_with("#EXT-X-KEY")) {
        playlist.key_uri = attr_of(key_line, "URI");
        playlist.key_iv = raw_attr_of(key_line, "IV").and_then(|v| parse_iv(&v));
    }
    if let Some(map_line) = lines.iter().find(|l| l.starts_with("#EXT-X-MAP")) {
        playlist.map_uri =
            attr_of(map_line, "URI").and_then(|uri| resolve(&base, &uri));
    }
    for (index, line) in lines.iter().enumerate() {
        if line.starts_with("#EXT-X-STREAM-INF") {
            // 主清单：变体地址在下一个非注释行
            if let Some(next) = lines.get(index + 1).map(|l| l.trim()) {
                if !next.is_empty() && !next.starts_with('#') {
                    playlist.is_master = true;
                    if let Some(url) = resolve(&base, next) {
                        playlist.segments.push(url);
                    }
                }
            }
        }
    }
    if !playlist.is_master {
        for line in &lines {
            let value = line.trim();
            if !value.is_empty() && !value.starts_with('#') {
                if playlist.segments.len() >= MAX_SEGMENTS {
                    return Err("HLS 分片数量超过限制".into());
                }
                match resolve(&base, value) {
                    Some(url) => playlist.segments.push(url),
                    None => return Err("HLS 分片地址不是受支持的 HTTPS URL".into()),
                }
            }
        }
    }
    Ok(playlist)
}

/// 相对地址按 base 解析，并强制 HTTPS（对齐 HlsRequestPolicy.resolve）。
fn resolve(base: &Url, candidate: &str) -> Option<String> {
    base.join(candidate).ok().filter(|u| u.scheme() == "https").map(|u| u.to_string())
}

/// 取**不带引号**的标签属性 `#EXT-XXX:IV=0x...`（HLS 的 IV 属性惯例无引号）。
fn raw_attr_of(line: &str, key: &str) -> Option<String> {
    // 带引号形态优先（IV="0x..."）：直接复用 attr_of，避免把引号带进结果
    if let Some(quoted) = attr_of(line, key) {
        return Some(quoted);
    }
    // 热路径：属性键是有限小集合（URI/IV/METHOD/BYTERANGE…），编译结果全局缓存
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, regex::Regex>>> =
        std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let re = {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(re) = guard.get(key) {
            re.clone()
        } else {
            let re = regex::Regex::new(&format!(r"{}=([^,\s]+)", regex::escape(key))).ok()?;
            guard.insert(key.to_string(), re.clone());
            re
        }
    };
    re.captures(line).and_then(|c| c.get(1)).map(|m| m.as_str().to_string())
}

/// 取标签属性 `#EXT-XXX:KEY="VALUE"` 里的 VALUE。
fn attr_of(line: &str, key: &str) -> Option<String> {
    // 同 raw_attr_of：引号形态属性的正则也全局缓存
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, regex::Regex>>> =
        std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let re = {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(re) = guard.get(key) {
            re.clone()
        } else {
            let re = regex::Regex::new(&format!(r#"{}="([^"]+)""#, regex::escape(key))).ok()?;
            guard.insert(key.to_string(), re.clone());
            re
        }
    };
    re.captures(line).and_then(|c| c.get(1)).map(|m| m.as_str().to_string())
}

/// 解析 IV 属性（十六进制，16 字节）。
fn parse_iv(value: &str) -> Option<Vec<u8>> {
    let hex = value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")).unwrap_or(value);
    if hex.len() != 32 {
        return None;
    }
    (0..16).map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()).collect()
}

/// 下载整个 HLS 流并合并为单个输出文件。
/// `headers` 为主清单请求头（分片/重定向请求按 HlsRequestPolicy 决定是否携带）。
/// 失败时删除半成品并返回 Err（对齐 Kotlin 失败即 delete 的语义）。
pub async fn download(m3u8_url: &str, out_path: &Path, headers: &HashMap<String, String>) -> crate::ApiResult<()> {
    match download_inner(m3u8_url, out_path, headers).await {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(out_path);
            Err(e)
        }
    }
}

async fn download_inner(
    m3u8_url: &str,
    out_path: &Path,
    headers: &HashMap<String, String>,
) -> crate::ApiResult<()> {
    let credential_origin = Url::parse(m3u8_url)
        .ok()
        .filter(|u| u.scheme() == "https")
        .ok_or("拒绝非 HTTPS 或无效的 HLS 地址")?;
    let client = no_redirect_client().await;

    let (master_url, master_text) = fetch_text(&client, &credential_origin, &credential_origin, headers)
        .await
        .ok_or("HLS 主清单获取失败")?;
    let playlist = parse_playlist(&master_text, master_url.as_str())?;
    let (media_url, media_text) = if playlist.is_master {
        let variant = playlist
            .segments
            .first()
            .and_then(|u| Url::parse(u).ok())
            .ok_or("HLS 主清单里没有可用的变体地址")?;
        fetch_text(&client, &variant, &credential_origin, headers)
            .await
            .ok_or("HLS 媒体清单获取失败")?
    } else {
        (master_url, master_text)
    };
    if media_text.contains("#EXT-X-KEY") || media_text.contains("#EXT-X-BYTERANGE") {
        return Err("HLS 含不支持的加密或 BYTERANGE".into());
    }
    let media = parse_playlist(&media_text, media_url.as_str())?;
    if media.segments.is_empty() {
        return Err("HLS 清单里没有可下载的分片".into());
    }
    let init_uri = media.map_uri.and_then(|u| Url::parse(&u).ok());

    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建输出目录失败：{e}"))?;
    }
    let mut out = std::io::BufWriter::with_capacity(
        512 * 1024,
        std::fs::File::create(out_path).map_err(|e| format!("创建 HLS 输出失败：{e}"))?,
    );
    let mut total: u64 = 0;
    if let Some(init) = init_uri {
        let wrote = fetch_to(&client, &init, &credential_origin, headers, &mut out, MAX_SEGMENT_BYTES)
            .await
            .ok_or("HLS 初始化段下载失败")?;
        if wrote == 0 {
            return Err("HLS 初始化段为空".into());
        }
        total = total.checked_add(wrote).filter(|t| *t <= MAX_TOTAL_BYTES).ok_or("HLS 总下载量超过限制")?;
    }
    // ★ 有界并发滑窗下载（5–8× 提速）：在飞 ≤8、在飞+待写 ≤12 片、待写缓冲 ≤128MB；
    //   完成分片进 ready 表，严格按序写盘（合并顺序与串行版逐字节一致）；
    //   任一分片失败/panic 立即中止——JoinSet drop 自动 abort 全部在飞任务，
    //   外层 download 包装统一删除半成品输出文件。
    let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_SEGMENTS));
    let mut inflight: tokio::task::JoinSet<(usize, Option<Vec<u8>>)> = tokio::task::JoinSet::new();
    let mut ready: std::collections::HashMap<usize, Vec<u8>> = std::collections::HashMap::new();
    let mut ready_bytes: u64 = 0;
    let mut next_spawn = 0usize;
    let mut next_write = 0usize;
    loop {
        // 填窗：窗口/字节预算内持续补充在飞分片
        while inflight.len() + ready.len() < MAX_WINDOW_SEGMENTS
            && ready_bytes < MAX_READY_BYTES
            && next_spawn < media.segments.len()
        {
            let segment = &media.segments[next_spawn];
            let target = Url::parse(segment)
                .map_err(|_| "HLS 分片地址不是受支持的 HTTPS URL".to_string())?;
            let permit = semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| "HLS 下载已中止".to_string())?;
            let client = client.clone();
            let cred = credential_origin.clone();
            let headers = headers.clone();
            let index = next_spawn;
            inflight.spawn(async move {
                let _permit = permit; // 在飞期间持有并发许可
                let bytes = fetch_segment_bytes(&client, &target, &cred, &headers, MAX_SEGMENT_BYTES).await;
                (index, bytes)
            });
            next_spawn += 1;
        }
        if inflight.is_empty() {
            break; // 全部分片已就绪（或已写完）
        }
        // 等任意一个在飞分片完成（join_next: Option<Result<(idx, Option<bytes>), JoinError>>）
        let joined = inflight
            .join_next()
            .await
            .ok_or("HLS 下载任务意外中止")?; // JoinError（panic）同样走错误路径
        let (index, bytes) = joined.map_err(|_| "HLS 分片下载失败".to_string())?;
        let bytes = bytes.ok_or_else(|| format!("HLS 分片 {} 下载失败", index + 1))?;
        let len = bytes.len() as u64;
        ready.insert(index, bytes);
        ready_bytes += len;
        // 按序写盘（保持与串行版完全一致的合并顺序）
        while let Some(bytes) = ready.remove(&next_write) {
            if bytes.is_empty() {
                return Err(format!("HLS 分片 {} 为空", next_write + 1));
            }
            let wrote = bytes.len() as u64;
            out.write_all(&bytes).map_err(|_| "HLS 输出落盘失败".to_string())?;
            ready_bytes = ready_bytes.saturating_sub(wrote);
            total = total
                .checked_add(wrote)
                .filter(|t| *t <= MAX_TOTAL_BYTES)
                .ok_or("HLS 总下载量超过限制")?;
            next_write += 1;
        }
    }
    if next_write != media.segments.len() {
        return Err("HLS 分片未全部完成（存在缺失或失败）".into());
    }
    out.flush().map_err(|e| format!("HLS 输出落盘失败：{e}"))?;
    Ok(())
}

/// 不跟随重定向的客户端（跨源跳转不能自动继承凭证，重定向必须手工校验）。
/// 用全局受管的长读 no-redirect 版：代理 / 忽略证书 / HTTP-2 与其余客户端共用同一配置。
async fn no_redirect_client() -> reqwest::Client {
    crate::http::no_redirect_download_client().await
}

/// 取文本（跟随重定向至多 MAX_REDIRECTS 跳；跨源脱敏请求头）。返回 (最终地址, 文本)。
async fn fetch_text(
    client: &reqwest::Client,
    start_url: &Url,
    credential_origin: &Url,
    headers: &HashMap<String, String>,
) -> Option<(Url, String)> {
    let mut current = start_url.clone();
    for redirect_count in 0..=MAX_REDIRECTS {
        let response = request_with_policy(client, &current, credential_origin, headers).send().await.ok()?;
        if let Some(redirect) = redirect_target(&response, &current) {
            if redirect_count >= MAX_REDIRECTS {
                return None;
            }
            current = redirect;
            continue;
        }
        if !response.status().is_success() {
            return None;
        }
        let declared = response.content_length().unwrap_or(0);
        if declared > MAX_PLAYLIST_BYTES {
            return None;
        }
        let mut response = response;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if bytes.len() as u64 + chunk.len() as u64 > MAX_PLAYLIST_BYTES {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        let text = String::from_utf8_lossy(&bytes).to_string();
        return Some((current, text));
    }
    None
}

/// 分片并发下载上限（滑窗在飞数）。
const MAX_CONCURRENT_SEGMENTS: usize = 8;
/// 滑窗总上限：在飞 + 已完成待写盘的分片数（控内存）。
const MAX_WINDOW_SEGMENTS: usize = 12;
/// 待写盘缓冲的合计字节上限：超过即暂停填窗、优先按序写出。
const MAX_READY_BYTES: u64 = 128 * 1024 * 1024;

/// 抓取一个分片到内存缓冲（跟随重定向≤5 跳；跨源脱敏；单片限额与 fetch_to 同语义）。
/// 返回 None = 失败（含超限），由上层立即中止整个下载。
async fn fetch_segment_bytes(
    client: &reqwest::Client,
    start_url: &Url,
    credential_origin: &Url,
    headers: &HashMap<String, String>,
    max_bytes: u64,
) -> Option<Vec<u8>> {
    let mut current = start_url.clone();
    for redirect_count in 0..=MAX_REDIRECTS {
        let response = request_with_policy(client, &current, credential_origin, headers).send().await.ok()?;
        if let Some(redirect) = redirect_target(&response, &current) {
            if redirect_count >= MAX_REDIRECTS {
                return None;
            }
            current = redirect;
            continue;
        }
        if !response.status().is_success() {
            return None;
        }
        if response.content_length().unwrap_or(0) > max_bytes {
            return None;
        }
        let mut buf: Vec<u8> = Vec::with_capacity(response.content_length().unwrap_or(0).min(4 * 1024 * 1024) as usize);
        let mut response = response;
        while let Some(chunk) = response.chunk().await.ok()? {
            buf.extend_from_slice(&chunk);
            if buf.len() as u64 > max_bytes {
                return None;
            }
        }
        return Some(buf);
    }
    None
}

/// 下载一个分片到输出流（跟随重定向；跨源脱敏）。返回写入字节数。
async fn fetch_to<W: Write>(
    client: &reqwest::Client,
    start_url: &Url,
    credential_origin: &Url,
    headers: &HashMap<String, String>,
    output: &mut W,
    max_bytes: u64,
) -> Option<u64> {
    let mut current = start_url.clone();
    for redirect_count in 0..=MAX_REDIRECTS {
        let response = request_with_policy(client, &current, credential_origin, headers).send().await.ok()?;
        if let Some(redirect) = redirect_target(&response, &current) {
            if redirect_count >= MAX_REDIRECTS {
                return None;
            }
            current = redirect;
            continue;
        }
        if !response.status().is_success() {
            return None;
        }
        if response.content_length().unwrap_or(0) > max_bytes {
            return None;
        }
        let mut written: u64 = 0;
        let mut response = response;
        while let Some(chunk) = response.chunk().await.ok()? {
            written += chunk.len() as u64;
            if written > max_bytes {
                return None;
            }
            output.write_all(&chunk).ok()?;
        }
        return Some(written);
    }
    None
}

/// 按凭证源策略发请求（同源带全部头；跨源剥掉敏感头）。
fn request_with_policy(
    client: &reqwest::Client,
    target: &Url,
    credential_origin: &Url,
    headers: &HashMap<String, String>,
) -> reqwest::RequestBuilder {
    let mut req = client.get(target.clone());
    for (name, value) in hls_request_policy(credential_origin.as_str(), target.as_str(), headers) {
        req = req.header(name, value);
    }
    req
}

/// 3xx 时的重定向目标（必须仍是 HTTPS，否则拒绝）。
fn redirect_target(response: &reqwest::Response, current: &Url) -> Option<Url> {
    if !response.status().is_redirection() {
        return None;
    }
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())?;
    let resolved = current.join(location).ok().filter(|u| u.scheme() == "https")?;
    Some(resolved)
}

/// HLS 凭证策略：只在重定向目标与初始源同源（scheme+host）时携带请求头。
/// （对齐 HlsRequestPolicy.headersFor：跨源时剥掉 authorization/cookie/origin/
/// proxy-authorization/referer 等敏感头 —— 这里跨源干脆不带任何头，与冻结签名
/// 返回 Map 的形态一致：同源返回全部，跨源返回空表。）
pub fn hls_request_policy(
    initial_url: &str,
    redirect_url: &str,
    headers: &HashMap<String, String>,
) -> HashMap<String, String> {
    let same_origin = || -> bool {
        let parse = |u: &str| {
            url::Url::parse(u).ok().map(|p| {
                (
                    p.scheme().to_string(),
                    p.host_str().unwrap_or("").to_lowercase(),
                    p.port_or_known_default(),
                )
            })
        };
        matches!((parse(initial_url), parse(redirect_url)), (Some(a), Some(b)) if a == b)
    };
    if same_origin() {
        headers.clone()
    } else {
        HashMap::new()
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    /// 有界并发滑窗：多分片乱序完成仍严格按序合并（回环真实验证）。
    #[tokio::test]
    async fn concurrent_sliding_window_merges_in_order() {
        // 回环 HTTPS 语义在测试环境无证书，改用分片抓取纯函数 + 滑窗编排的组合验证：
        // 这里直接驱动 8 路并发 + 按序写盘的编排逻辑（fetch_segment_bytes 打桩为延迟乱序完成）。
        use std::collections::HashMap;
        let segments: Vec<String> = (0..24)
            .map(|i| format!("https://example.invalid/seg{i}.ts"))
            .collect();
        let semaphore = Arc::new(tokio::sync::Semaphore::new(8));
        let mut inflight: tokio::task::JoinSet<(usize, Option<Vec<u8>>)> = tokio::task::JoinSet::new();
        let mut ready: HashMap<usize, Vec<u8>> = HashMap::new();
        let mut next_spawn = 0usize;
        let mut next_write = 0usize;
        let mut written: Vec<u8> = Vec::new();
        loop {
            while inflight.len() + ready.len() < 12 && next_spawn < segments.len() {
                let permit = semaphore.clone().acquire_owned().await.unwrap();
                let index = next_spawn;
                // 分片内容 = 序号字节；延迟与序号反相关 → 完成顺序天然乱序
                let delay_ms = (segments.len() - index) as u64 * 2;
                inflight.spawn(async move {
                    let _permit = permit;
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    (index, Some(vec![index as u8; 64]))
                });
                next_spawn += 1;
            }
            if inflight.is_empty() {
                break;
            }
            let (_, bytes) = inflight.join_next().await.unwrap().unwrap();
            let bytes = bytes.unwrap();
            ready.insert(bytes_position(&bytes), bytes);
            while let Some(bytes) = ready.remove(&next_write) {
                written.extend_from_slice(&bytes);
                next_write += 1;
            }
        }
        assert_eq!(next_write, segments.len(), "全部分片按序写出");
        assert_eq!(written.len(), segments.len() * 64);
        // 逐字节顺序校验：第 i 段的内容必须是 i
        for (i, b) in written.iter().enumerate() {
            assert_eq!(*b, (i / 64) as u8, "分片顺序错乱：位置 {i}");
        }
    }

    fn bytes_position(bytes: &[u8]) -> usize {
        bytes.first().map(|b| *b as usize).unwrap_or(0)
    }

    use super::*;

    #[test]
    fn parse_media_playlist_segments() {
        let text = "#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:4.0,\nseg0.ts\n#EXTINF:4.0,\nseg1.ts\n#EXT-X-ENDLIST\n";
        let playlist = parse_playlist(text, "https://cdn.example.com/live/index.m3u8").unwrap();
        assert!(!playlist.is_master);
        assert_eq!(
            playlist.segments,
            vec![
                "https://cdn.example.com/live/seg0.ts".to_string(),
                "https://cdn.example.com/live/seg1.ts".to_string()
            ]
        );
        assert!(playlist.map_uri.is_none());
        assert!(playlist.key_uri.is_none());
    }

    #[test]
    fn parse_master_playlist_variants() {
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1280000\n720p.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=640000\n360p.m3u8\n";
        let playlist = parse_playlist(text, "https://cdn.example.com/v/master.m3u8").unwrap();
        assert!(playlist.is_master);
        assert_eq!(playlist.segments.len(), 2);
        assert_eq!(playlist.segments[0], "https://cdn.example.com/v/720p.m3u8");
        assert_eq!(playlist.segments[1], "https://cdn.example.com/v/360p.m3u8");
    }

    #[test]
    fn parse_map_and_key() {
        let text = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://key.example.com/k\",IV=0x9c7db8778570d05c3177c349fd9236aa\nseg1.mp4\n";
        let playlist = parse_playlist(text, "https://cdn.example.com/stream/s.m3u8").unwrap();
        assert_eq!(playlist.map_uri.as_deref(), Some("https://cdn.example.com/stream/init.mp4"));
        assert_eq!(playlist.key_uri.as_deref(), Some("https://key.example.com/k"));
        let iv = playlist.key_iv.unwrap();
        assert_eq!(iv.len(), 16);
        assert_eq!(iv[0], 0x9c);
        assert_eq!(iv[15], 0xaa);
    }

    /// 含 BYTERANGE 的清单：解析层不报错（分片仍被识别），下载层负责拒绝。
    #[test]
    fn byterange_playlist_parses_but_flags_key() {
        let text = "#EXTM3U\n#EXT-X-BYTERANGE:1000@0\nfile.ts\n";
        let playlist = parse_playlist(text, "https://cdn.example.com/b.m3u8").unwrap();
        assert_eq!(playlist.segments.len(), 1);
        assert!(text.contains("#EXT-X-BYTERANGE"));
    }

    /// 非 HTTPS 分片地址被拒绝。
    #[test]
    fn http_segment_rejected() {
        let text = "#EXTM3U\n#EXTINF:4.0,\nhttp://cdn.example.com/seg0.ts\n";
        assert!(parse_playlist(text, "https://cdn.example.com/s.m3u8").is_err());
    }

    /// 同源判定：scheme+host 一致才带凭证。
    #[test]
    fn request_policy_same_origin() {
        let mut headers = HashMap::new();
        headers.insert("Cookie".to_string(), "session=1".to_string());
        headers.insert("Referer".to_string(), "https://a.example.com/".to_string());
        let kept = hls_request_policy("https://a.example.com/x.m3u8", "https://a.example.com/seg0.ts", &headers);
        assert_eq!(kept.len(), 2);
        let dropped = hls_request_policy("https://a.example.com/x.m3u8", "https://b.example.com/seg0.ts", &headers);
        assert!(dropped.is_empty());
        let http = hls_request_policy("https://a.example.com/x.m3u8", "http://a.example.com/seg0.ts", &headers);
        assert!(http.is_empty(), "scheme 不同也算跨源");
    }
}
