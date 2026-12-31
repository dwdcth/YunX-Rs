//! GitHub（GitHubLinkParser.kt + GitHubApi.kt + GitHubMirror.kt + GitHubModels.kt +
//! GitHubTokenStore.kt 的 Rust 移植）。
//!
//! ⚠️ 解析器 / API / 镜像的公开签名已冻结（engine.rs 依赖）；内部实现可自由组织。
//! `github_token_store` 已完整实现（backup.rs 依赖），**不要改动其签名**。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use serde_json::Value;

// ---------------------------------------------------------------------------
// GitHubTokenStore（Token 加密存储 —— 已实现，勿改签名）
// ---------------------------------------------------------------------------

pub mod github_token_store {
    const KEY_TOKEN: &str = "github_token_encrypted";
    const PURPOSE: &str = "github_token";

    /// 读取已加密 Token 并解密；未配置或**当前解不开**返回 None。
    /// 解密失败不删（对齐上游 #179：密钥一时读不到就删等于永久丢掉 Token）。
    pub fn get_token() -> Option<String> {
        let stored = crate::kv::named("misc").get(KEY_TOKEN)?;
        let plain = crate::security::FileCredentialCipher::new()
            .decrypt(&stored, PURPOSE)
            .ok()?;
        (!plain.trim().is_empty()).then(|| plain)
    }

    /// 设置/更新 Token；传 None 或空串则清除。无论增删改均清空缓存防跨账号串号。
    /// 返回是否确实写入成功。
    pub fn set_token(token: Option<&str>) -> bool {
        let prefs = crate::kv::named("misc");
        let trimmed = token.unwrap_or("").trim().to_string();
        if trimmed.is_empty() {
            prefs.remove(KEY_TOKEN);
            super::response_cache::clear();
            return true;
        }
        match crate::security::FileCredentialCipher::new().encrypt(&trimmed, PURPOSE) {
            Ok(enc) => {
                prefs.put(KEY_TOKEN, &enc);
                super::response_cache::clear();
                true
            }
            // 加密失败（密钥暂时不可用）：保留原值，不要覆盖成空
            Err(_) => false,
        }
    }

    /// 是否「已配置且当前能读出来」（刻意解密一次：密文读不出来时界面不该显示已登录）。
    pub fn has_token() -> bool {
        get_token().is_some()
    }
}

// ---------------------------------------------------------------------------
// GitHubLinkParser（链接识别）
// ---------------------------------------------------------------------------

/// GitHub 链接形态。
#[derive(Debug, Clone)]
pub enum GitHubLink {
    /// 仓库主页 / Release 页（owner/repo）
    Repository { owner: String, repo: String },
}

/// 识别 GitHub 链接（github.com/owner/repo 及其子路径）；识别不到返回 None。
pub fn parse_github_link(url: &str) -> Option<GitHubLink> {
    let lower_prefix = "github.com/";
    let idx = url.find(lower_prefix)?;
    let rest = &url[idx + lower_prefix.len()..];
    let path = rest.split(['?', '#']).next().unwrap_or("");
    let mut parts = path.split('/').filter(|p| !p.is_empty());
    let owner = parts.next()?.to_string();
    let repo = parts.next()?.trim_end_matches(".git").to_string();
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some(GitHubLink::Repository { owner, repo })
}

// ---------------------------------------------------------------------------
// GitHubResponseCache（进程内 TTL 缓存；成功 10 分钟 / 失败 1 分钟 / 上限 256 条）
// ---------------------------------------------------------------------------

mod response_cache {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;

    struct Entry {
        value: Option<String>,
        fetched_at: std::time::Instant,
        success: bool,
    }

    const SUCCESS_TTL: Duration = Duration::from_secs(10 * 60);
    const FAIL_TTL: Duration = Duration::from_secs(60);
    const MAX_ENTRIES: usize = 256;

    fn cache() -> &'static Mutex<HashMap<String, Entry>> {
        static CACHE: OnceLock<Mutex<HashMap<String, Entry>>> = OnceLock::new();
        CACHE.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// 命中有效缓存直接返回；否则执行 fetch 并写缓存（失败也缓存短 TTL，避免对限流路径反复打 API）。
    pub async fn get_or_fetch(key: &str, fetch: impl std::future::Future<Output = Option<String>>) -> Option<String> {
        {
            let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get(key) {
                let ttl = if entry.success { SUCCESS_TTL } else { FAIL_TTL };
                if entry.fetched_at.elapsed() <= ttl {
                    return entry.value.clone();
                }
                guard.remove(key);
            }
        }
        let result = fetch.await;
        let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            key.to_string(),
            Entry {
                success: result.is_some(),
                value: result.clone(),
                fetched_at: std::time::Instant::now(),
            },
        );
        // 容量超限按写入时间淘汰（BTreeMap 无序此处简化为弹出任意超额条目）
        while guard.len() > MAX_ENTRIES {
            let victim = guard.keys().next().cloned();
            match victim {
                Some(k) => {
                    guard.remove(&k);
                }
                None => break,
            }
        }
        result
    }

    /// 清空全部条目（Token 失效时失败条目会污染所有 key，需整体作废）。
    pub fn clear() {
        cache().lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

// ---------------------------------------------------------------------------
// GitHubApi（Release 查询）
// ---------------------------------------------------------------------------

/// 一个 Release 附件。
#[derive(Debug, Clone)]
pub struct GitHubAsset {
    pub name: String,
    pub size: i64,
    pub download_url: String,
    /// GitHub API 资产端点（私有仓库直连下载用，不走镜像）。
    pub api_url: String,
}

/// 一个 Release。
#[derive(Debug, Clone, Default)]
pub struct GitHubRelease {
    pub tag_name: String,
    pub name: String,
    pub prerelease: bool,
    pub draft: bool,
    pub assets: Vec<GitHubAsset>,
}

fn jstr(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn parse_release(o: &Value) -> GitHubRelease {
    let assets = o
        .get("assets")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|a| GitHubAsset {
                    name: jstr(a, "name"),
                    size: a.get("size").and_then(Value::as_i64).unwrap_or(0),
                    download_url: jstr(a, "browser_download_url"),
                    api_url: jstr(a, "url"),
                })
                .collect()
        })
        .unwrap_or_default();
    GitHubRelease {
        tag_name: jstr(o, "tag_name"),
        name: jstr(o, "name"),
        prerelease: o.get("prerelease").and_then(Value::as_bool).unwrap_or(false),
        draft: o.get("draft").and_then(Value::as_bool).unwrap_or(false),
        assets,
    }
}

/// Token SHA-256 指纹：拼入缓存 key，换/清 Token 后旧缓存绝不串号。
pub fn token_fingerprint() -> String {
    match github_token_store::get_token() {
        Some(token) if !token.trim().is_empty() => {
            use sha2::Digest;
            hex::encode(sha2::Sha256::digest(token.as_bytes()))
        }
        _ => "anon".to_string(),
    }
}

/// 仅对 `https://api.github.com/repos/...`（443 端口）的下载请求返回运行时鉴权头。
/// 凭证在请求期注入，不落盘到数据库或 URL；其余域（包括镜像站/CDN）一律返回空列表。
pub fn github_download_auth_headers(url: &str, token: Option<&str>) -> Vec<(&'static str, String)> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Vec::new();
    };
    if parsed.scheme() != "https"
        || parsed.host_str() != Some("api.github.com")
        || parsed.port_or_known_default() != Some(443)
        || !parsed.path().starts_with("/repos/")
    {
        return Vec::new();
    }
    let seg4 = parsed.path_segments().and_then(|mut s| s.nth(3));
    let accept = match seg4 {
        Some("contents") => "application/vnd.github.raw+json",
        Some("releases") => "application/octet-stream",
        _ => "application/vnd.github+json",
    };
    let mut headers = vec![
        ("Accept", accept.to_string()),
        ("User-Agent", "YunX".to_string()),
    ];
    if let Some(t) = token.map(str::trim).filter(|s| !s.is_empty()) {
        headers.push(("Authorization", format!("Bearer {t}")));
    }
    headers
}

/// 判断仓库是否为私有（无 Token 时直接返回 false 避免无谓请求；结果按 Token 指纹隔离缓存）。
pub async fn is_private_repo(owner: &str, repo: &str) -> bool {
    let Some(token) = github_token_store::get_token().filter(|s| !s.trim().is_empty()) else {
        return false;
    };
    let fp = token_fingerprint();
    let url = format!("https://api.github.com/repos/{owner}/{repo}");
    let key = format!("repo:{owner}/{repo}:{fp}");
    let raw = response_cache::get_or_fetch(&key, async {
        let client = crate::http::api_client().await;
        let resp = client
            .get(&url)
            .header("User-Agent", "YunX")
            .header("Accept", "application/vnd.github+json")
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .ok()?;
        match resp.status().as_u16() {
            401 => {
                // 不静默抹掉用户 Token（P2-4）：仅清缓存，保留 Token 供 UI 提示与手动重登
                response_cache::clear();
                None
            }
            code if !(200..300).contains(&code) => None,
            _ => resp.text().await.ok(),
        }
    })
    .await;
    raw.and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| v.get("private").and_then(Value::as_bool))
        .unwrap_or(false)
}

/// 取仓库 Release 列表（带 Token 时限流 5000/h；镜像前缀只作用于下载直链，API 始终直连）。
/// 网络失败 / HTTP 非 2xx / 仓库无 Release 均返回 Ok(None)（对齐 Kotlin 的 null 语义）。
pub async fn get_releases(owner: &str, repo: &str) -> crate::ApiResult<Option<Vec<GitHubRelease>>> {
    let url = format!("https://api.github.com/repos/{owner}/{repo}/releases?per_page=100&page=1");
    let key = format!("releases:{owner}/{repo}:1:{}", token_fingerprint());
    let unauthorized = std::sync::atomic::AtomicBool::new(false);
    let raw = response_cache::get_or_fetch(&key, async {
        let client = crate::http::api_client().await;
        let mut req = client
            .get(&url)
            // Token 仅用于提升限额，不用于登录态；严禁打印
            .header("User-Agent", "YunX")
            .header("Accept", "application/vnd.github+json");
        if let Some(token) = github_token_store::get_token() {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        let resp = req.send().await.ok()?;
        match resp.status().as_u16() {
            // 404 = 仓库无 Release（非错误）
            404 => None,
            // 401 = Token 失效：仅清缓存并标记错误，不静默抹掉用户已保存的 Token（P2-4）
            401 => {
                response_cache::clear();
                unauthorized.store(true, std::sync::atomic::Ordering::Relaxed);
                None
            }
            // 限流（403）/ 5xx 等其余非 2xx：按失败缓存（短 TTL）
            code if !(200..300).contains(&code) => None,
            _ => resp.text().await.ok(),
        }
    })
    .await;
    if unauthorized.load(std::sync::atomic::Ordering::Relaxed) {
        return Err("GitHub Token 已失效（HTTP 401），请重新配置或清除后重试".into());
    }
    let Some(raw) = raw else {
        return Ok(None);
    };
    let arr: Vec<Value> = serde_json::from_str(&raw)
        .map_err(|e| format!("GitHub 响应解析失败：{e}"))?;
    Ok(Some(arr.iter().map(parse_release).collect()))
}

/// 最新 Release（优先正式版，没有再取最新一个）。
pub async fn latest_release(owner: &str, repo: &str) -> crate::ApiResult<Option<GitHubRelease>> {
    let releases = get_releases(owner, repo).await?;
    Ok(releases.and_then(|rs| {
        rs.iter()
            .find(|r| !r.prerelease && !r.draft)
            .or_else(|| rs.first())
            .cloned()
    }))
}

// ---------------------------------------------------------------------------
// GitHubMirror（下载镜像优选）
// ---------------------------------------------------------------------------

pub mod github_mirror {
    use super::*;
    use std::time::Duration;

    /// 内置预选镜像前缀池（顺序即设置页展示顺序）。
    pub const PRESETS: [&str; 5] = [
        "https://v4.gh-proxy.org/",
        "https://v6.gh-proxy.org/",
        "https://gh-proxy.org/",
        "https://cdn.gh-proxy.org/",
        "https://axisnow.gh-proxy.org/",
    ];

    /// 测速样本：GyanD/codexffmpeg 的固定版本 Release 资产（约 88MB，支持 Range）。
    const PROBE_URL: &str = "https://github.com/GyanD/codexffmpeg/releases/download/7.1/ffmpeg-7.1-essentials_build.zip";
    const PROBE_UA: &str = "YunX-Desktop";
    /// 测速分片大小（256KB）：太小测不准，太大拖慢刷新。
    const PROBE_BYTES: usize = 256 * 1024;
    /// 单个镜像的测速硬超时：慢镜像不能拖死整体刷新。
    const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
    /// 自动测速结果的有效期：过期后下次启动重新测一次。
    const TTL_MS: i64 = 6 * 60 * 60 * 1000;

    /// 同一时刻只允许一轮测速在跑。
    fn refreshing() -> &'static Mutex<bool> {
        static CELL: OnceLock<Mutex<bool>> = OnceLock::new();
        CELL.get_or_init(|| Mutex::new(false))
    }

    /// 单个镜像探测：返回实测下载速度（字节/秒）；失败返回 None。
    async fn probe(prefix: &str) -> Option<u64> {
        let client = crate::http::api_client().await;
        let resp = client
            .get(format!("{prefix}{PROBE_URL}"))
            .header("User-Agent", PROBE_UA)
            .header("Range", format!("bytes=0-{}", PROBE_BYTES - 1))
            .timeout(PROBE_TIMEOUT)
            .send()
            .await
            .ok()?;
        if resp.status().as_u16() != 206 {
            return None;
        }
        let headers_at = Instant::now();
        let mut read: usize = 0;
        let mut body = resp;
        while read < PROBE_BYTES {
            match body.chunk().await {
                Ok(Some(chunk)) => {
                    read += chunk.len();
                }
                _ => break,
            }
        }
        let elapsed = headers_at.elapsed();
        let millis = elapsed.as_millis().max(1) as u64;
        (read > 0).then(|| read as u64 * 1000 / millis)
    }

    /// 触发一次镜像测速（并发探测全部预置镜像；结果写进设置的
    /// github_mirror_fastest / github_mirror_probed_at）。已在测速中则直接返回。
    pub async fn refresh() {
        {
            let mut guard = refreshing().lock().unwrap_or_else(|e| e.into_inner());
            if *guard {
                return;
            }
            *guard = true;
        }
        // 并发探测全部预置镜像（tokio::spawn + join；结果只保留最快的写设置）
        let mut handles = Vec::new();
        for prefix in PRESETS {
            handles.push(tokio::spawn(async move { (prefix, probe(prefix).await) }));
        }
        let mut fastest: Option<(&'static str, u64)> = None;
        for handle in handles {
            if let Ok((prefix, speed)) = handle.await
                && let Some(bps) = speed
                && fastest.map(|(_, b)| bps > b).unwrap_or(true)
            {
                fastest = Some((prefix, bps));
            }
        }
        let settings = crate::settings::SettingsRepository::new();
        settings.set_github_mirror_fastest(fastest.map(|(p, _)| p));
        crate::kv::named("settings").put_long("github_mirror_probed_at", crate::db::now_millis());
        if let Ok(mut guard) = refreshing().lock() {
            *guard = false;
        }
    }

    /// 当前生效镜像前缀：固定配置（github_mirror_prefix）优先，其次最近测速结果，
    /// 都没有则预选池第一个（对齐 GitHubMirror.activePrefix，恒有前缀）。
    pub async fn current_prefix() -> Option<String> {
        let settings = crate::settings::SettingsRepository::new();
        if let Some(fixed) = settings.github_mirror_prefix() {
            return Some(fixed);
        }
        if let Some(fastest) = settings.github_mirror_fastest() {
            return Some(fastest);
        }
        Some(PRESETS[0].to_string())
    }

    /// 启动时调用：仅在测速结果过期（或从未测过）时刷新一次。
    pub async fn ensure_fresh() {
        let settings = crate::settings::SettingsRepository::new();
        let age = crate::db::now_millis() - settings.github_mirror_probed_at();
        if age > TTL_MS {
            refresh().await;
        }
    }
}

/// 把 GitHub 直链按当前镜像前缀改写（`api.github.com` 私有/API 端点始终直连不走镜像）。
pub async fn apply_mirror_prefix(url: &str) -> String {
    if url.starts_with("https://api.github.com/") {
        return url.to_string();
    }
    match github_mirror::current_prefix().await {
        Some(prefix) => format!("{prefix}{url}"),
        None => url.to_string(),
    }
}

#[allow(dead_code)]
fn _unused(_: HashMap<String, String>) {}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_parser_recognition() {
        // 基本仓库链接
        let GitHubLink::Repository { owner, repo } = parse_github_link("https://github.com/tidain/YunX-Desktop").unwrap();
        assert_eq!((owner.as_str(), repo.as_str()), ("tidain", "YunX-Desktop"));
        // 子路径（release 页）
        let GitHubLink::Repository { owner, repo } =
            parse_github_link("https://github.com/GyanD/codexffmpeg/releases/tag/7.1").unwrap();
        assert_eq!((owner.as_str(), repo.as_str()), ("GyanD", "codexffmpeg"));
        // .git 后缀剥离
        let GitHubLink::Repository { owner, repo } = parse_github_link("https://github.com/a/b.git").unwrap();
        assert_eq!((owner.as_str(), repo.as_str()), ("a", "b"));
        // 文案夹杂 / 带查询串
        let GitHubLink::Repository { owner, repo } =
            parse_github_link("去这里下载 https://github.com/x/y/releases/download/1.0/a.zip 谢谢").unwrap();
        assert_eq!((owner.as_str(), repo.as_str()), ("x", "y"));
        // 只有 owner（无 repo）→ None；非 GitHub 域 → None；空串 → None
        assert!(parse_github_link("https://github.com/onlyowner").is_none());
        assert!(parse_github_link("https://gitlab.com/a/b").is_none());
        assert!(parse_github_link("").is_none());
    }

    #[test]
    fn release_parsing() {
        let json: Value = serde_json::from_str(
            r#"{
                "tag_name": "v1.2.0",
                "name": "版本 1.2.0",
                "prerelease": false,
                "draft": false,
                "assets": [
                    { "name": "app.zip", "size": 12345, "browser_download_url": "https://github.com/a/b/releases/download/v1.2.0/app.zip", "url": "https://api.github.com/repos/a/b/releases/assets/42" },
                    { "name": "app.exe", "size": 99, "browser_download_url": "https://github.com/a/b/releases/download/v1.2.0/app.exe" }
                ]
            }"#,
        )
        .unwrap();
        let release = parse_release(&json);
        assert_eq!(release.tag_name, "v1.2.0");
        assert_eq!(release.name, "版本 1.2.0");
        assert!(!release.prerelease && !release.draft);
        assert_eq!(release.assets.len(), 2);
        assert_eq!(release.assets[0].name, "app.zip");
        assert_eq!(release.assets[0].size, 12345);
        assert_eq!(release.assets[0].api_url, "https://api.github.com/repos/a/b/releases/assets/42");
        assert!(release.assets[1].download_url.ends_with("app.exe"));
        assert_eq!(release.assets[1].api_url, "");
        // 空对象兜底
        let release = parse_release(&serde_json::json!({}));
        assert!(release.assets.is_empty());
        assert_eq!(release.tag_name, "");
    }

    #[test]
    fn mirror_presets_shape() {
        // 5 个预置镜像、均为 https 前缀且以 / 结尾（拼接直链时的形态约定）
        assert_eq!(github_mirror::PRESETS.len(), 5);
        for p in github_mirror::PRESETS {
            assert!(p.starts_with("https://"), "prefix={p}");
            assert!(p.ends_with('/'), "prefix={p}");
        }
        assert_eq!(github_mirror::PRESETS[0], "https://v4.gh-proxy.org/");
    }

    #[test]
    fn download_auth_headers_strictly_scoped_to_github_api_repos() {
        let h_rel = github_download_auth_headers(
            "https://api.github.com/repos/o/r/releases/assets/1",
            Some("ghp_secret"),
        );
        assert!(h_rel.contains(&("Accept", "application/octet-stream".to_string())));
        assert!(h_rel.contains(&("Authorization", "Bearer ghp_secret".to_string())));

        let h_contents = github_download_auth_headers(
            "https://api.github.com/repos/o/r/contents/a/b.txt",
            Some("ghp_secret"),
        );
        assert!(h_contents.contains(&("Accept", "application/vnd.github.raw+json".to_string())));

        let h_zip = github_download_auth_headers(
            "https://api.github.com/repos/o/r/zipball/main",
            Some("ghp_secret"),
        );
        assert!(h_zip.contains(&("Accept", "application/vnd.github+json".to_string())));

        // 无 Token 时不附加 Authorization
        let h_anon = github_download_auth_headers(
            "https://api.github.com/repos/o/r/releases/assets/1",
            None,
        );
        assert!(!h_anon.iter().any(|(k, _)| *k == "Authorization"));

        // 拒绝 http、非 443 端口、非 /repos/、镜像域名
        assert!(github_download_auth_headers("http://api.github.com/repos/o/r/zipball/main", Some("t")).is_empty());
        assert!(github_download_auth_headers("https://api.github.com:8443/repos/o/r/zipball/main", Some("t")).is_empty());
        assert!(github_download_auth_headers("https://api.github.com/user/repos", Some("t")).is_empty());
        assert!(github_download_auth_headers("https://gh-proxy.org/https://api.github.com/repos/o/r/zipball/main", Some("t")).is_empty());
    }
}
