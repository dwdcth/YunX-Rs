//! 星海口令解析（StarSeaApi.kt + StarSeaConstants.kt 的 Rust 移植；测试：StarSeaApiTest.kt）。
//!
//! ⚠️ 本文件签名已冻结（cloud/mod.rs 的口令兜底依赖）；内部实现可自由组织。
//!
//! ★ 只走 `step=parse`（推荐）：只拿 `pwdId`，不索取 stoken、不消耗用户 Cookie，
//!   取链全在本地完成，安全面最小。
//! ★ 隐私：口令原文会发往第三方服务（服务端会把完整口令写进访问日志），所以这里刻意
//!   不打日志，只在失败时返回「HTTP 码 + 服务端原因」。

use serde_json::{Value, json};

/// 口令解析结果（只保留应用需要的两个字段）。
#[derive(Debug, Clone)]
pub struct CommandResolve {
    /// `qk` / `uc`
    pub platform: String,
    /// 分享 ID，可直接喂给现有夸克/UC 链路。
    pub pwd_id: String,
}

/// 解析深度：只要 pwd_id（见模块注释，刻意不用 full）。
const STEP_PARSE: &str = "parse";

/// 中文口令解析接口（对齐 StarSeaConstants.RESOLVE_URL）。
pub const RESOLVE_URL: &str = "https://starsea-api.qwq.pics/api/resolve";

/// 鉴权头 `X-API-Key` 的值（对齐 StarSeaConstants.API_KEY）。
pub const API_KEY: &str = "8bfbe163c670ae500aca5f3b2f060ecc8463e1eb1691ba8d";

/// 服务根地址（对齐 StarSeaConstants.BASE_URL）。
pub const BASE_URL: &str = "https://starsea-api.qwq.pics";

/// 认为是「中文口令」的最大长度：口令都很短，超过这个长度多半是用户粘贴了一整段文案，
/// 不该拿它去打第三方接口（对齐 StarSeaConstants.MAX_COMMAND_LENGTH）。
pub const MAX_COMMAND_LENGTH: usize = 120;

/// 该不该把这段文本按「中文口令」去问星海（纯逻辑，可单测）。
/// 判定：非空、不超过上限、且自身不是 URI（网盘/磁力/ed2k 等伪协议不是口令）。
pub fn looks_like_command(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() || t.chars().count() > MAX_COMMAND_LENGTH {
        return false;
    }
    let lower = t.to_lowercase();
    if lower.contains("http://") || lower.contains("https://") {
        return false;
    }
    // URI scheme（`http:` / `magnet:` / `ed2k:` / `thunder:` …）：不是口令
    let mut chars = t.chars();
    if let Some(first) = chars.next() {
        if first.is_ascii_alphabetic() {
            let rest: String = chars.take_while(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '.' || *c == '-').collect();
            if t[first.len_utf8() + rest.len()..].starts_with(':') && !rest.is_empty() {
                return false;
            }
        }
    }
    true
}

/// `pwdId` → 分享链接（纯逻辑，可单测）。
///
/// 合成出来的就是该分享**真实存在**的地址（口令背后的分享本来就在夸克/UC 上），
/// 所以它可以照常被收藏、复制、重新解析，不需要为「口令」单独存一份来源。
pub fn share_link_for(platform: &str, pwd_id: &str) -> String {
    if platform.eq_ignore_ascii_case("uc") {
        format!("https://drive.uc.cn/s/{pwd_id}")
    } else {
        format!("https://pan.quark.cn/s/{pwd_id}")
    }
}

/// 调 [RESOLVE_URL] 取 pwd_id（X-API-Key 头；失败带可展示中文原因）。
pub async fn resolve(command: &str, passcode: Option<&str>) -> crate::ApiResult<CommandResolve> {
    let mut payload = json!({
        // 服务端按机器码/标记词自动判定夸克还是 UC
        "clipboard": command,
        "platform": "auto",
        "step": STEP_PARSE,
    });
    // 口令自带提取码时可由调用方传入；一般留空，提取码仍走应用输入框
    if let Some(pc) = passcode.filter(|p| !p.trim().is_empty()) {
        payload["passcode"] = json!(pc);
    }
    let client = crate::http::api_client().await;
    let resp = client
        .post(RESOLVE_URL)
        .header("X-API-Key", API_KEY)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .body(payload.to_string())
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let code = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    // ★ 先读 body 再判成败：业务失败与 HTTP 状态码是分离的（非 2xx 也可能带合法 JSON 的原因）
    let json: Option<Value> = serde_json::from_str(&body).ok();
    let server_msg = json.as_ref().map(|j| j_str(j, "msg")).unwrap_or_default();
    let success = json
        .as_ref()
        .and_then(|j| j.get("success"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let Some(json) = json.filter(|_| success) else {
        return Err(describe_failure(code, &server_msg));
    };
    let Some(data) = json.get("data").filter(|d| d.is_object()) else {
        return Err("口令解析失败：响应缺少 data".into());
    };
    let pwd_id = j_str(data, "pwdId");
    if pwd_id.trim().is_empty() {
        return Err("口令解析失败：未取到分享 ID".into());
    }
    Ok(CommandResolve {
        platform: j_str(data, "platform"),
        pwd_id,
    })
}

/// 中文口令 → 分享链接（夸克/UC）。
pub async fn resolve_to_share_link(command: &str) -> crate::ApiResult<String> {
    let resolved = resolve(command, None).await?;
    Ok(share_link_for(&resolved.platform, &resolved.pwd_id))
}

/// 把「HTTP 码 + 服务端 msg」翻译成给用户看的中文原因：服务端有话说就用它的。
fn describe_failure(code: u16, server_msg: &str) -> String {
    if !server_msg.trim().is_empty() {
        return server_msg.to_string();
    }
    match code {
        400 => "口令为空或格式不对".into(),
        401 => "口令解析服务鉴权失败（Key 无效或已轮换）".into(),
        413 => "口令过长".into(),
        429 => "口令解析服务限流，请稍后再试".into(),
        404 => "口令解析服务地址不可用".into(),
        // 5xx 是上游服务异常（如 502），不是口令本身有问题，统一提示稍后重试（#318）
        500..=599 => "口令解析服务暂时不可用，请稍后重试".into(),
        _ => format!("口令解析失败（HTTP {code}）"),
    }
}

/// org.json `optString` 对应物：缺失/null 返回空串，数字/布尔按字符串读出。
fn j_str(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// 测试（StarSeaApiTest.kt 的可移植部分：口令识别 + share_link_for 映射；真实 HTTP 不测）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 短中文口令按口令处理() {
        assert!(looks_like_command("绝对有效 咐置松君杂货铺叩苓"));
        assert!(looks_like_command("张三丰资源"));
        assert!(looks_like_command("U_C1234567890"));
    }

    #[test]
    fn 空串_超长_或本身就是链接时不当口令() {
        assert!(!looks_like_command(""));
        assert!(!looks_like_command("   "));
        // 超长：多半是整段文案，不该拿去打第三方接口
        assert!(!looks_like_command(&"令".repeat(MAX_COMMAND_LENGTH + 1)));
        // 本身就是 URL：说明是本地没认出来的链接，问口令服务也没用
        assert!(!looks_like_command("https://example.com/s/abc"));
        assert!(!looks_like_command("看这个 HTTP://example.com/s/abc"));
        // 恰好等于上限的仍是口令
        assert!(looks_like_command(&"令".repeat(MAX_COMMAND_LENGTH)));
    }

    #[test]
    fn 磁力与ed2k等伪协议不当口令() {
        // issue #86：磁力 / ed2k 曾被当成中文口令发给星海，服务端返回 502
        assert!(!looks_like_command(
            "magnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567&dn=Example"
        ));
        assert!(!looks_like_command(
            "ed2k://|file|Example.avi|734003200|0123456789ABCDEF0123456789ABCDEF|/"
        ));
        assert!(!looks_like_command("thunder://QUFodHRwOi8vZXhhbXBsZS5jb20vYS56aXBaWg=="));
        assert!(!looks_like_command("ftp://example.com/a.zip"));
        // 中文口令里的全角冒号不受影响
        assert!(looks_like_command("口令：张三丰资源"));
    }

    #[test]
    fn pwd_id合成应用现有链路认得的分享链接() {
        assert_eq!(share_link_for("qk", "81c7b58ff633"), "https://pan.quark.cn/s/81c7b58ff633");
        assert_eq!(share_link_for("uc", "81c7b58ff633"), "https://drive.uc.cn/s/81c7b58ff633");
        // 平台大小写不敏感，未知平台按夸克兜底
        assert_eq!(share_link_for("UC", "abc"), "https://drive.uc.cn/s/abc");
        assert_eq!(share_link_for("", "abc"), "https://pan.quark.cn/s/abc");
    }

    #[test]
    fn 合成出来的分享链接必须能被本地解析器认出来() {
        use crate::share_link::{SharePlatform, parse_share};
        // 这一步是整条链路的关键：合成链接认不出来，「口令 → 本地链路」就断了
        let quark = parse_share(&share_link_for("qk", "81c7b58ff633")).unwrap();
        assert_eq!(quark.platform, SharePlatform::Quark);
        assert_eq!(quark.share_id, "81c7b58ff633");

        let uc = parse_share(&share_link_for("uc", "abcdef123456")).unwrap();
        assert_eq!(uc.platform, SharePlatform::Uc);
        assert_eq!(uc.share_id, "abcdef123456");
    }

    #[test]
    fn 失败文案翻译() {
        assert_eq!(describe_failure(429, ""), "口令解析服务限流，请稍后再试");
        assert_eq!(describe_failure(400, ""), "口令为空或格式不对");
        assert_eq!(describe_failure(401, ""), "口令解析服务鉴权失败（Key 无效或已轮换）");
        assert_eq!(describe_failure(413, ""), "口令过长");
        assert_eq!(describe_failure(404, ""), "口令解析服务地址不可用");
        assert_eq!(describe_failure(502, ""), "口令解析服务暂时不可用，请稍后重试");
        assert_eq!(describe_failure(500, ""), "口令解析服务暂时不可用，请稍后重试");
        assert_eq!(describe_failure(503, ""), "口令解析服务暂时不可用，请稍后重试");
        // 服务端有话说就用它的
        assert_eq!(describe_failure(502, "口令无效或已过期"), "口令无效或已过期");
    }
}
