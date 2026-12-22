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
}
