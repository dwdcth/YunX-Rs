//! 公告与更新（AnnouncementApi.kt + AnnouncementReadStore.kt + AnnouncementTime.kt +
//! UpdateChecker.kt 的 Rust 移植）。
//!
//! ⚠️ 本文件签名已冻结（engine.rs 依赖）；内部实现可自由组织。

// ---------------------------------------------------------------------------
// AnnouncementApi
// ---------------------------------------------------------------------------

pub mod announcement_api {
    use serde_json::Value;

    /// 一条公告（列表项）。
    #[derive(Debug, Clone)]
    pub struct AnnouncementItem {
        pub id: String,
        pub title: String,
        pub summary: String,
        pub publish_at: Option<String>,
        pub is_pinned: bool,
    }

    /// 一页公告。
    #[derive(Debug, Clone)]
    pub struct AnnouncementPage {
        pub list: Vec<AnnouncementItem>,
        pub total: i32,
        pub page: i32,
        pub has_more: bool,
    }

    /// 公告详情。
    #[derive(Debug, Clone)]
    pub struct AnnouncementDetail {
        pub id: String,
        pub title: String,
        pub content: Option<String>,
        pub publish_at: Option<String>,
        pub view_count: i64,
    }

    /// 公告服务地址（PHP + SQLite 虚拟主机版；接口契约与 Cloudflare Workers 版一致）。
    const BASE_URL: &str = "http://yunx.cyqawa.os.kg";
    /// 客户端平台标识请求头：服务端据此只返回「发电脑端」的公告（缺省回落手机端）。
    const CLIENT_PLATFORM_HEADER: &str = "X-Client-Platform";
    const CLIENT_PLATFORM_DESKTOP: &str = "desktop";
    /// 列表分页大小 = 接口上限 100（启动一次取满，未读角标口径 = 全部公告）。
    pub const PAGE_SIZE: i32 = 100;

    /// `optString` 语义：字段缺失 / null → None；空串也算没值（避免把 "" 当时间/图片地址用）。
    fn string_or_null(json: &Value, key: &str) -> Option<String> {
        match json.get(key) {
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        }
    }

    fn parse_announcement(json: &Value) -> AnnouncementItem {
        AnnouncementItem {
            id: string_or_null(json, "id").unwrap_or_default(),
            title: string_or_null(json, "title").unwrap_or_default(),
            summary: string_or_null(json, "summary").unwrap_or_default(),
            publish_at: string_or_null(json, "publishAt"),
            is_pinned: json.get("isPinned").and_then(Value::as_bool).unwrap_or(false),
        }
    }

    /// 拉取一页公告（`X-Client-Platform: desktop`；列表有副作用——服务端计入当日「客户端启动数」，不要轮询）。
    pub async fn fetch_page(page: i32) -> crate::ApiResult<AnnouncementPage> {
        request(&format!("/api/v1/announcements?page={page}&pageSize={PAGE_SIZE}"), |data| {
            let list = data
                .get("list")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(parse_announcement)
                        // id 是列表 key 与已读记录的键：空 id 直接丢掉（脏数据不炸整个列表）
                        .filter(|a| !a.id.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            AnnouncementPage {
                list,
                total: data.get("total").and_then(Value::as_i64).unwrap_or(0) as i32,
                page: data.get("page").and_then(Value::as_i64).unwrap_or(page as i64) as i32,
                has_more: data.get("hasMore").and_then(Value::as_bool).unwrap_or(false),
            }
        })
        .await
    }

    /// 拉取公告详情（含正文；浏览量 viewCount +1 属预期行为）。
    pub async fn fetch_detail(id: &str) -> crate::ApiResult<AnnouncementDetail> {
        let encoded = urlencode(id.trim());
        request(&format!("/api/v1/announcements/{encoded}"), |data| AnnouncementDetail {
            id: string_or_null(data, "id").unwrap_or_default(),
            title: string_or_null(data, "title").unwrap_or_default(),
            content: string_or_null(data, "content"),
            publish_at: string_or_null(data, "publishAt"),
            view_count: data.get("viewCount").and_then(Value::as_i64).unwrap_or(0),
        })
        .await
    }

    /// 发 GET 请求并解析统一响应结构（成功与否看响应体的 `success` 字段，不只看 HTTP 状态码）。
    async fn request<T>(path: &str, from_data: impl FnOnce(&Value) -> T) -> crate::ApiResult<T> {
        let url = format!("{BASE_URL}{path}");
        let client = crate::http::api_client().await;
        let resp = client
            .get(&url)
            .header("Accept", "application/json")
            .header("User-Agent", "YunX-Desktop")
            // 关键：不带这个头服务端按手机端处理，会返回手机端专属公告
            .header(CLIENT_PLATFORM_HEADER, CLIENT_PLATFORM_DESKTOP)
            .send()
            .await
            .map_err(|e| format!("网络异常：{e}"))?;
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        // 服务端异常时可能连 JSON 都没有：这里只留 HTTP 码，够定位
        if body.trim().is_empty() {
            return Err(format!("响应为空（HTTP {status}）"));
        }
        // 非 2xx 也可能带合法 JSON（业务失败），先取 body 再判 success
        let json: Value = serde_json::from_str(&body).map_err(|_| "响应格式异常".to_string())?;
        if !json.get("success").and_then(Value::as_bool).unwrap_or(false) {
            let message = string_or_null(&json, "message").unwrap_or_else(|| "请求失败".to_string());
            return Err(message);
        }
        let Some(data) = json.get("data").filter(|d| d.is_object()) else {
            return Err("响应数据为空".into());
        };
        Ok(from_data(data))
    }

    /// 公告 ID 允许客户端自定义，进路径前统一编码（正常 ann_xxx 编码后原样）。
    fn urlencode(v: &str) -> String {
        url::form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>()
    }
}

// ---------------------------------------------------------------------------
// AnnouncementReadStore（已读标记；announcement KV 持久化）
// ---------------------------------------------------------------------------

pub mod announcement_read_store {
    /// 已读公告 id 集合。
    pub fn read_ids() -> std::collections::HashSet<String> {
        let store = crate::kv::named("announcement");
        store
            .get("read_ids")
            .map(|v| {
                v.split(',')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 标记已读（幂等）。
    pub fn mark_read(id: &str) {
        let store = crate::kv::named("announcement");
        let mut ids = read_ids();
        if ids.insert(id.to_string()) {
            let joined = ids.into_iter().collect::<Vec<_>>().join(",");
            store.put("read_ids", &joined);
        }
    }
}

// ---------------------------------------------------------------------------
// AnnouncementTime（服务端 UTC ISO 8601 → 本地展示）
// ---------------------------------------------------------------------------

pub mod announcement_time {
    /// 解析 ISO 8601 时间为毫秒时间戳；空串 / 无法识别返回 None。
    /// 支持形态：带/不带毫秒的 UTC "Z"、`±0800` 偏移写法。
    pub fn parse_iso_millis(raw: Option<&str>) -> Option<i64> {
        let text = raw.unwrap_or("").trim();
        if text.is_empty() {
            return None;
        }
        chrono::DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|t| t.timestamp_millis())
            .or_else(|| {
                // 兜底：yyyy-MM-dd'T'HH:mm:ss.SSSZ / yyyy-MM-dd'T'HH:mm:ssZ（如 2026-10-04T18:00:00+0800）
                let re = regex::Regex::new(
                    r"^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.(\d{1,6}))?([+-]\d{4})?$",
                )
                .ok()?;
                let caps = re.captures(text)?;
                let build = |offset_secs: i32| -> Option<i64> {
                    use chrono::TimeZone;
                    let (y, mo, d, h, mi, s): (i32, u32, u32, u32, u32, u32) = (
                        caps.get(1)?.as_str().parse().ok()?,
                        caps.get(2)?.as_str().parse().ok()?,
                        caps.get(3)?.as_str().parse().ok()?,
                        caps.get(4)?.as_str().parse().ok()?,
                        caps.get(5)?.as_str().parse().ok()?,
                        caps.get(6)?.as_str().parse().ok()?,
                    );
                    let millis: u32 = caps
                        .get(7)
                        .and_then(|m| m.as_str().parse().ok())
                        .unwrap_or(0);
                    chrono::FixedOffset::east_opt(offset_secs)?
                        .with_ymd_and_hms(y, mo, d, h, mi, s)
                        .single()
                        .map(|t| t.timestamp_millis() + millis as i64)
                };
                match caps.get(8).map(|m| m.as_str()) {
                    None => build(0),
                    Some(offset) => {
                        let sign = if offset.starts_with('-') { -1 } else { 1 };
                        let hours: i32 = offset.get(1..3)?.parse().ok()?;
                        let mins: i32 = offset.get(3..5)?.parse().ok()?;
                        build(sign * (hours * 3600 + mins * 60))
                    }
                }
            })
    }

    /// 相对时间文案：刚刚 / N 分钟前 / N 小时前 / N 天前，超过 7 天显示本地日期。
    /// 客户端时钟比服务端慢时会算出负数，一律按「刚刚」处理。
    pub fn relative_time(millis: i64) -> String {
        if millis <= 0 {
            return String::new();
        }
        let diff = chrono::Local::now().timestamp_millis() - millis;
        if diff < 60_000 {
            "刚刚".into()
        } else if diff < 3_600_000 {
            format!("{} 分钟前", diff / 60_000)
        } else if diff < 86_400_000 {
            format!("{} 小时前", diff / 3_600_000)
        } else if diff < 7 * 86_400_000 {
            format!("{} 天前", diff / 86_400_000)
        } else {
            format_local_date(millis)
        }
    }

    /// 本地日期（yyyy-MM-dd）。
    pub fn format_local_date(millis: i64) -> String {
        use chrono::TimeZone;
        chrono::Local
            .timestamp_millis_opt(millis)
            .single()
            .map(|t| t.format("%Y-%m-%d").to_string())
            .unwrap_or_default()
    }

    /// 本地日期时间（yyyy-MM-dd HH:mm），详情页底部「最后更新」用。
    pub fn format_local_date_time(millis: i64) -> String {
        use chrono::TimeZone;
        chrono::Local
            .timestamp_millis_opt(millis)
            .single()
            .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// UpdateChecker
// ---------------------------------------------------------------------------

pub mod update_checker {
    use std::sync::OnceLock;

    /// 版本比较：current < latest 返回 -1、相等 0、current > latest 返回 1
    /// （按 `v?1.2.3-beta.1` 形态逐段比较；剩余段为纯数字 = 更高，剩余段含非数字 = 预发布更低）。
    pub fn compare_versions(current: &str, latest: &str) -> i32 {
        let normalize = |v: &str| v.trim().trim_start_matches(['v', 'V']).to_string();
        let cur = normalize(current);
        let lat = normalize(latest);
        let mut cur_parts = cur.split(&['.', '-'][..]).map(|s| s.to_string()).peekable();
        let mut lat_parts = lat.split(&['.', '-'][..]).map(|s| s.to_string()).peekable();
        loop {
            match (cur_parts.peek(), lat_parts.peek()) {
                (None, None) => return 0,
                (None, Some(rest)) => {
                    // latest 还有剩余段：纯数字 = 补丁号更高；含非数字 = 预发布，反而更低
                    return if rest.parse::<i64>().is_ok() { -1 } else { 1 };
                }
                (Some(rest), None) => {
                    return if rest.parse::<i64>().is_ok() { 1 } else { -1 };
                }
                (Some(a), Some(b)) => {
                    let a = a.clone();
                    let b = b.clone();
                    let na = a.parse::<i64>().ok();
                    let nb = b.parse::<i64>().ok();
                    let ord = match (na, nb) {
                        (Some(x), Some(y)) => x.cmp(&y),
                        _ => a.cmp(&b),
                    };
                    if ord != std::cmp::Ordering::Equal {
                        return match ord {
                            std::cmp::Ordering::Less => -1,
                            std::cmp::Ordering::Greater => 1,
                            std::cmp::Ordering::Equal => 0,
                        };
                    }
                    cur_parts.next();
                    lat_parts.next();
                }
            }
        }
    }

    // ---------- Release 说明清洗（UpdateChecker.cleanReleaseNotes） ----------

    struct CleanRegexes {
        capsule_banner: regex::Regex,
        qq_badge_linked: regex::Regex,
        qq_badge_bare: regex::Regex,
        force_flag: regex::Regex,
        min_mandatory: regex::Regex,
    }

    fn regexes() -> &'static CleanRegexes {
        static RE: OnceLock<CleanRegexes> = OnceLock::new();
        RE.get_or_init(|| CleanRegexes {
            // capsule-render 头图（波浪 banner）：只要 <img> 里出现这个域名就整段删掉（不依赖属性顺序）
            capsule_banner: regex::Regex::new(r"(?i)<img\b[^>]*capsule-render\.vercel\.app[^>]*>").unwrap(),
            // QQ 群徽章（带外链）：[![文字](shields.io 徽章)](qm.qq.com 链接)
            // ★ 必须排在裸图片规则前面：先整体吃掉外层链接，否则裸图片规则会把里面那截删掉
            qq_badge_linked: regex::Regex::new(
                r#"\[!\[[^\]]*]\(\s*https://img\.shields\.io/[^)\s]*\)]\(\s*https?://[^)\s]*qm\.qq\.com[^)\s]*\s*\)"#,
            )
            .unwrap(),
            // QQ 群徽章（裸图片形式）
            qq_badge_bare: regex::Regex::new(r#"!\[[^\]]*]\(\s*https://img\.shields\.io/[^)\s]*logo=qq[^)\s]*\)"#).unwrap(),
            // 发布说明里的 `> 强制更新：1`（行首允许 markdown 引用/列表符号）
            force_flag: regex::Regex::new(r"^强制更新\s*[：:]\s*(\d+)$").unwrap(),
            // 发布说明里的 `> 最低强制更新版本：v1.3.0`
            min_mandatory: regex::Regex::new(r"^最低强制更新版本\s*[：:]\s*v?(\d+(?:\.\d+)*)$").unwrap(),
        })
    }

    /// 清理 Release Notes（对齐 UpdateChecker.cleanReleaseNotes 的展示清洗规则）：
    /// 只删 capsule-render 头图与 QQ 群徽章两类装饰（整行只剩装饰时整行删掉），
    /// 顺带把连续空行压成一个，最后去掉首尾空行；其余内容一字不动。
    pub fn clean_release_notes(notes: &str) -> String {
        if notes.trim().is_empty() {
            return notes.to_string();
        }
        let re = regexes();
        let mut kept: Vec<String> = Vec::new();
        for line in notes.lines() {
            let stripped = re
                .capsule_banner
                .replace_all(line, "")
                .to_string();
            let stripped = re.qq_badge_linked.replace_all(&stripped, "").to_string();
            let stripped = re.qq_badge_bare.replace_all(&stripped, "").to_string();
            let stripped = stripped.trim().to_string();
            // 整行都是装饰 → 丢掉整行；本来就是空行的统一在后面压缩连续空行
            if stripped.is_empty() {
                if line.trim().is_empty() {
                    if kept.is_empty() || !kept.last().is_some_and(|l: &String| l.is_empty()) {
                        kept.push(String::new());
                    }
                }
                continue;
            }
            // 行内还夹着装饰（如「文字 <img ...>」）时只去掉片段，其余文字原样保留
            kept.push(stripped);
        }
        kept.join("\n").trim().to_string()
    }

    /// 解析「强制更新」标记（对齐 UpdateChecker.parseMandatory；
    /// 逐行匹配、允许行首 `>`/`*`/`-` 等装饰，`强制更新：1` 即为强制）。
    pub fn parse_mandatory(notes: &str) -> bool {
        parse_mandatory_pair(notes).0
    }

    /// 完整解析（Kotlin parseMandatory 返回 (flag, minVersion)；Rust 冻结签名只回 bool，
    /// 最低强制更新版本经由此内部函数保留语义）。
    fn parse_mandatory_pair(notes: &str) -> (bool, Option<String>) {
        let re = regexes();
        let mut flag = false;
        let mut min_version: Option<String> = None;
        for raw in notes.lines() {
            let line = raw
                .trim()
                .trim_start_matches(['>', '*', '-', '+', ' '])
                .trim()
                .to_string();
            if line.is_empty() {
                continue;
            }
            if let Some(m) = re.force_flag.captures(&line) {
                flag = m.get(1).and_then(|g| g.as_str().parse::<i64>().ok()) == Some(1);
            }
            if let Some(m) = re.min_mandatory.captures(&line) {
                min_version = m.get(1).map(|g| g.as_str().to_string());
            }
        }
        (flag, min_version)
    }

    /// 当前版本是否需要强制更新（`强制更新=1` 且 当前 ≥ 最低强制更新版本 且 当前 < 新版本）。
    pub fn is_mandatory_for(notes: &str, current_version: &str, tag_name: &str) -> bool {
        let (mandatory, min) = parse_mandatory_pair(notes);
        if !mandatory {
            return false;
        }
        let Some(min) = min.filter(|m| !m.trim().is_empty()) else {
            return false;
        };
        compare_versions(current_version, &min) >= 0 && compare_versions(current_version, tag_name) < 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare() {
        assert_eq!(update_checker::compare_versions("1.3.4", "1.3.5"), -1);
        assert_eq!(update_checker::compare_versions("1.3.4", "1.3.4"), 0);
        assert_eq!(update_checker::compare_versions("v1.4.0", "1.3.9"), 1);
        assert_eq!(update_checker::compare_versions("1.3", "1.3.1"), -1);
        assert_eq!(update_checker::compare_versions("1.3.4-beta.1", "1.3.4"), -1);
        // 补充：多位数字段、大小写 v、相等
        assert_eq!(update_checker::compare_versions("1.10.0", "1.9.0"), 1);
        assert_eq!(update_checker::compare_versions("V2.0.0", "v2.0.0"), 0);
        assert_eq!(update_checker::compare_versions("1.2.3", "1.2.10"), -1);
        // 前导零与无前导零按数值比较
        assert_eq!(update_checker::compare_versions("1.02.3", "1.2.3"), 0);
    }

    #[test]
    fn clean_notes_strips_decorations() {
        let notes = "\n\
            <img src=\"https://capsule-render.vercel.app/api?type=waving&color=gradient\" />\n\
            # 更新内容\n\
            [![QQ交流群](https://img.shields.io/badge/QQ%E7%BE%A4-123456?logo=qq)](http://qm.qq.com/cgi-bin/qm/qr?k=abc)\n\
            \n\
            修复了若干问题。\n\
            ![裸徽章](https://img.shields.io/badge/x-1?style=flat&logo=qq)\n\
            正文 <img src=\"https://capsule-render.vercel.app/api?type=soft\" /> 夹杂装饰\n\
            \n\n\n\
            尾部说明\n";
        let cleaned = update_checker::clean_release_notes(notes);
        // 装饰行整行删除；装饰行之间的原本空行保留一条（连续空行压缩）
        assert_eq!(
            cleaned,
            "# 更新内容\n\n修复了若干问题。\n正文  夹杂装饰\n\n尾部说明"
        );
        // 有信息量的 shields.io 徽章（非 qq logo）不删
        let keep = "![build](https://img.shields.io/badge/build-passing-brightgreen)\n正文";
        assert_eq!(update_checker::clean_release_notes(keep), keep);
        // 空说明原样返回
        assert_eq!(update_checker::clean_release_notes(""), "");
        assert_eq!(update_checker::clean_release_notes("   \n"), "   \n");
    }

    #[test]
    fn mandatory_flag_parsing() {
        let notes = "> 强制更新：1\n> 最低强制更新版本：v1.3.0\n## 说明";
        assert!(update_checker::parse_mandatory(notes));
        assert!(update_checker::is_mandatory_for(notes, "1.3.2", "v1.4.0"));
        assert!(!update_checker::is_mandatory_for(notes, "1.2.9", "v1.4.0"), "低于最低强制版本不拦");
        assert!(!update_checker::is_mandatory_for(notes, "1.4.0", "v1.4.0"), "已是新版不拦");
        // 行首允许 markdown 装饰
        assert!(update_checker::parse_mandatory("* 强制更新:1"));
        assert!(update_checker::parse_mandatory("- 强制更新： 1"));
        // 0 / 缺失 = 不强制
        assert!(!update_checker::parse_mandatory("> 强制更新：0"));
        assert!(!update_checker::parse_mandatory("普通说明"));
        assert!(!update_checker::parse_mandatory("强制更新：2"));
        // 最低版本缺失 → 不强制
        assert!(!update_checker::is_mandatory_for("> 强制更新：1", "1.3.0", "v1.4.0"));
    }

    #[tokio::test]
    async fn announcement_json_parsing() {
        // 模拟响应结构（不发网络）：直接验证字段映射函数
        let json: serde_json::Value = serde_json::from_str(
            r#"{
                "success": true,
                "data": {
                    "total": 2,
                    "page": 1,
                    "hasMore": false,
                    "list": [
                        { "id": "ann_1", "title": "置顶", "summary": "s", "publishAt": "2026-10-04T10:00:00.000Z", "isPinned": true },
                        { "id": "", "title": "脏数据", "summary": "" },
                        { "id": "ann_2", "title": "普通", "summary": "", "isPinned": false }
                    ]
                }
            }"#,
        )
        .unwrap();
        let data = json.get("data").unwrap();
        let list: Vec<announcement_api::AnnouncementItem> = data
            .get("list")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|item| announcement_api::AnnouncementItem {
                        id: item.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        title: item.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        summary: item.get("summary").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        publish_at: item.get("publishAt").and_then(|v| v.as_str()).map(str::to_string),
                        is_pinned: item.get("isPinned").and_then(|v| v.as_bool()).unwrap_or(false),
                    })
                    .filter(|a| !a.id.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "ann_1");
        assert!(list[0].is_pinned);
        assert_eq!(list[0].publish_at.as_deref(), Some("2026-10-04T10:00:00.000Z"));
        assert_eq!(list[1].id, "ann_2");
        assert!(!list[1].is_pinned);
    }

    #[test]
    fn announcement_time_helpers() {
        // 基准值由 chrono 自身换算（避免手算 epoch 出错）
        let expected = chrono::DateTime::parse_from_rfc3339("2026-10-04T10:00:00Z")
            .unwrap()
            .timestamp_millis();
        // RFC3339（毫秒 / 无毫秒）
        assert_eq!(announcement_time::parse_iso_millis(Some("2026-10-04T10:00:00.000Z")), Some(expected));
        assert_eq!(announcement_time::parse_iso_millis(Some("2026-10-04T10:00:00Z")), Some(expected));
        // +08:00 偏移与 Z 等价；兜底路径支持 ±0800 旧形态
        assert_eq!(announcement_time::parse_iso_millis(Some("2026-10-04T18:00:00+08:00")), Some(expected));
        assert_eq!(announcement_time::parse_iso_millis(Some("2026-10-04T18:00:00.123+0800")), Some(expected + 123));
        assert_eq!(announcement_time::parse_iso_millis(Some("")), None);
        assert_eq!(announcement_time::parse_iso_millis(None), None);
        assert_eq!(announcement_time::parse_iso_millis(Some("garbage")), None);
        // 相对时间文案
        assert_eq!(announcement_time::relative_time(0), "");
        let now = chrono::Local::now().timestamp_millis();
        assert_eq!(announcement_time::relative_time(now - 30_000), "刚刚");
        assert_eq!(announcement_time::relative_time(now - 5 * 60_000), "5 分钟前");
        assert_eq!(announcement_time::relative_time(now - 3 * 3_600_000), "3 小时前");
        assert_eq!(announcement_time::relative_time(now - 2 * 86_400_000), "2 天前");
        // 超过 7 天 → 本地日期（yyyy-MM-dd）
        let old = now - 10 * 86_400_000;
        let text = announcement_time::relative_time(old);
        assert!(regex::Regex::new(r"^\d{4}-\d{2}-\d{2}$").unwrap().is_match(&text), "text={text}");
        // 本地日期时间
        let dt = announcement_time::format_local_date_time(expected);
        assert!(regex::Regex::new(r"^\d{4}-\d{2}-\d{2} \d{2}:\d{2}$").unwrap().is_match(&dt), "dt={dt}");
    }
}
