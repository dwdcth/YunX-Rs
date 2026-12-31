use std::collections::HashMap;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CookieEntry {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub path: String,
    #[serde(default, rename = "httpOnly")]
    pub http_only: bool,
}

/// Match Chromium cookie domain against a list of target domain suffixes (e.g. `.quark.cn`, `mail.10086.cn`).
pub fn domain_matches(cookie_domain: &str, target: &str) -> bool {
    let cd = cookie_domain.trim_start_matches('.').to_ascii_lowercase();
    let td = target.trim_start_matches('.').to_ascii_lowercase();
    if cd.is_empty() || td.is_empty() {
        return false;
    }
    cd == td || cd.ends_with(&format!(".{td}"))
}

pub fn filter_cookies_for_domains(cookies: &[CookieEntry], domains: &[&str]) -> Vec<(String, String)> {
    cookies
        .iter()
        .filter(|c| domains.iter().any(|d| domain_matches(&c.domain, d)))
        .map(|c| (c.name.clone(), c.value.clone()))
        .collect()
}

fn valid_cookie_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^'
                        | b'_' | b'`' | b'|' | b'~'
                )
        })
}

fn valid_cookie_value(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("null")
        && !trimmed.eq_ignore_ascii_case("undefined")
        && trimmed.bytes().all(|b| b >= 0x20 && b != 0x7f)
}

/// 百度登录态专用 Cookie 过滤：
/// - 仅保留 `pan.baidu.com` / `.pan.baidu.com` 与根域 `baidu.com` / `.baidu.com` 且 `path` 为 `"/"` 或空串；
/// - 显式排除 `passport.baidu.com` 等其他子域，防止 Passport 域的 `STOKEN` 污染 Pan 域导致 `errno=-6`；
/// - 按域具体度升序排列（根域在前、Pan 域在后），再经 `merge_cookies_by_name` 保证 Pan 域同名字段覆盖根域；
/// - 过滤非法 Cookie 名/值（空串、`null`、`undefined`、控制字符）。
pub fn filter_baidu_pan_cookies(cookies: &[CookieEntry]) -> Vec<(String, String)> {
    let mut ranked: Vec<(u8, String, String)> = cookies
        .iter()
        .filter_map(|c| {
            let path = c.path.trim();
            if !path.is_empty() && path != "/" {
                return None;
            }
            let d = c.domain.trim().trim_start_matches('.').to_ascii_lowercase();
            let rank = if d == "baidu.com" {
                0u8
            } else if d == "pan.baidu.com" {
                1u8
            } else {
                return None;
            };
            let name = c.name.trim();
            let value = c.value.trim();
            if !valid_cookie_name(name) || !valid_cookie_value(value) {
                return None;
            }
            Some((rank, name.to_string(), value.to_string()))
        })
        .collect();
    ranked.sort_by_key(|(rank, _, _)| *rank);
    let pairs: Vec<(String, String)> = ranked.into_iter().map(|(_, k, v)| (k, v)).collect();
    merge_cookies_by_name(&pairs)
}

/// Deduplicate cookies by name, keeping the last value (upstream PR #119 `mergeCookiesByName`).
/// Preserves the order of first appearance (Wait: upstream uses `LinkedHashMap`, so assigning an
/// existing key updates its value in place while preserving insertion order).
pub fn merge_cookies_by_name(pairs: &[(String, String)]) -> Vec<(String, String)> {
    let mut order: Vec<String> = Vec::new();
    let mut map: HashMap<String, String> = HashMap::new();
    for (k, v) in pairs {
        if k.is_empty() {
            continue;
        }
        if !map.contains_key(k) {
            order.push(k.clone());
        }
        map.insert(k.clone(), v.clone());
    }
    order
        .into_iter()
        .filter_map(|k| map.remove(&k).map(|v| (k, v)))
        .collect()
}

pub fn format_cookie_header(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_keeps_last_value_in_order() {
        let input = vec![
            ("BDUSS".into(), "old".into()),
            ("STOKEN".into(), "s1".into()),
            ("BDUSS".into(), "new".into()),
        ];
        let out = merge_cookies_by_name(&input);
        assert_eq!(
            out,
            vec![
                ("BDUSS".into(), "new".into()),
                ("STOKEN".into(), "s1".into()),
            ]
        );
        assert_eq!(format_cookie_header(&out), "BDUSS=new; STOKEN=s1");
    }

    #[test]
    fn domain_matching_handles_subdomains() {
        assert!(domain_matches(".baidu.com", ".baidu.com"));
        assert!(domain_matches("pan.baidu.com", ".baidu.com"));
        assert!(domain_matches("passport.baidu.com", "baidu.com"));
        assert!(!domain_matches("notbaidu.com", ".baidu.com"));
    }

    #[test]
    fn baidu_pan_cookie_filter_prefers_pan_and_excludes_passport_and_invalid() {
        let mk = |name: &str, value: &str, domain: &str, path: &str| CookieEntry {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            path: path.into(),
            http_only: false,
        };
        let cookies = vec![
            mk("STOKEN", "pan_stoken", "pan.baidu.com", "/"),
            mk("STOKEN", "root_stoken", ".baidu.com", "/"),
            mk("STOKEN", "passport_stoken", "passport.baidu.com", "/"),
            mk("BDUSS", "good_bduss", ".baidu.com", "/"),
            mk("BAIDUID", "bid", "baidu.com", ""),
            mk("SUBPATH", "skip", "pan.baidu.com", "/disk"),
            mk("BAD1", "null", "pan.baidu.com", "/"),
            mk("BAD2", "Undefined", ".baidu.com", "/"),
            mk("BAD3", "a\x0db", ".baidu.com", "/"),
        ];
        let out = filter_baidu_pan_cookies(&cookies);
        let map: HashMap<String, String> = out.into_iter().collect();
        assert_eq!(map.get("STOKEN").map(String::as_str), Some("pan_stoken"));
        assert_eq!(map.get("BDUSS").map(String::as_str), Some("good_bduss"));
        assert_eq!(map.get("BAIDUID").map(String::as_str), Some("bid"));
        assert!(!map.contains_key("SUBPATH"));
        assert!(!map.contains_key("BAD1"));
        assert!(!map.contains_key("BAD2"));
        assert!(!map.contains_key("BAD3"));
        // 仅有 passport.baidu.com 的 STOKEN 时绝不混入
        let only_passport = vec![
            mk("BDUSS", "good_bduss", ".baidu.com", "/"),
            mk("STOKEN", "passport_stoken", "passport.baidu.com", "/"),
        ];
        let out2: HashMap<String, String> = filter_baidu_pan_cookies(&only_passport).into_iter().collect();
        assert_eq!(out2.get("BDUSS").map(String::as_str), Some("good_bduss"));
        assert!(!out2.contains_key("STOKEN"));
    }
}
