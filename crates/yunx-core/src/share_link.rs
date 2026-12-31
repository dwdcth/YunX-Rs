//! 网盘分享链接识别与通用模型（ShareLinkParser.kt / ShareModels.kt / ShareExpire.kt /
//! TransferSpaceGuard.kt 的 Rust 移植）。

use regex::Regex;
use std::sync::OnceLock;

/// 网盘平台。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SharePlatform {
    Quark,
    Uc,
    Xunlei,
    Baidu,
    C139,
    Pan123,
    Pan115,
    Guangya,
    ILanzou,
    Lanzou,
    Github,
}

impl SharePlatform {
    /// 枚举名（与 Kotlin `platform.name` 一致：大写下划线）。
    pub fn name(&self) -> &'static str {
        match self {
            Self::Quark => "QUARK",
            Self::Uc => "UC",
            Self::Xunlei => "XUNLEI",
            Self::Baidu => "BAIDU",
            Self::C139 => "C139",
            Self::Pan123 => "PAN123",
            Self::Pan115 => "PAN115",
            Self::Guangya => "GUANGYA",
            Self::ILanzou => "ILANZOU",
            Self::Lanzou => "LANZOU",
            Self::Github => "GITHUB",
        }
    }

    /// 小写 id（与 `platform.name.lowercase()` 一致）。
    pub fn id(&self) -> &'static str {
        match self {
            Self::Quark => "quark",
            Self::Uc => "uc",
            Self::Xunlei => "xunlei",
            Self::Baidu => "baidu",
            Self::C139 => "c139",
            Self::Pan123 => "pan123",
            Self::Pan115 => "pan115",
            Self::Guangya => "guangya",
            Self::ILanzou => "ilanzou",
            Self::Lanzou => "lanzou",
            Self::Github => "github",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        let upper = name.trim().to_uppercase();
        Some(match upper.as_str() {
            "QUARK" => Self::Quark,
            "UC" => Self::Uc,
            "XUNLEI" => Self::Xunlei,
            "BAIDU" => Self::Baidu,
            "C139" => Self::C139,
            "PAN123" => Self::Pan123,
            "PAN115" => Self::Pan115,
            "GUANGYA" => Self::Guangya,
            "ILANZOU" => Self::ILanzou,
            "LANZOU" => Self::Lanzou,
            "GITHUB" => Self::Github,
            _ => return None,
        })
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::from_name(id)
    }

    pub fn all_drive() -> [Self; 10] {
        [
            Self::Quark,
            Self::Uc,
            Self::Xunlei,
            Self::Baidu,
            Self::C139,
            Self::Pan123,
            Self::Pan115,
            Self::Guangya,
            Self::ILanzou,
            Self::Lanzou,
        ]
    }
}

/// 解析结果：share_id + 提取码 + 平台。
#[derive(Debug, Clone)]
pub struct ParsedShare {
    pub share_id: String,
    pub pwd: Option<String>,
    pub platform: SharePlatform,
}

/// 分享解析会话（一次解析流程的凭证）。
#[derive(Debug, Clone)]
pub struct ShareSession {
    pub share_id: String,
    pub stoken: String,
    pub title: String,
}

/// 分享文件/目录项（内部模型；含 DTO 没有的 pdir_fid / source_fid）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CloudFile {
    pub fid: String,
    pub fname: String,
    pub fsize: i64,
    pub isdir: bool,
    pub pdir_fid: String,
    pub fid_token: String,
    pub modify_time: String,
    /// 服务端原始文件 ID（如百度 `fs_id`）：当 `fid` 因导航需要被换成路径时保留原始 ID 供转存使用（#104）。
    pub source_fid: String,
}

impl CloudFile {
    pub fn new(fid: &str, fname: &str, fsize: i64, isdir: bool, fid_token: &str) -> Self {
        Self {
            fid: fid.to_string(),
            fname: fname.to_string(),
            fsize,
            isdir,
            pdir_fid: String::new(),
            fid_token: fid_token.to_string(),
            modify_time: String::new(),
            source_fid: String::new(),
        }
    }

    /// 返回用于转存/取链的服务端原始文件 ID；未单独填写 `source_fid` 时回退 `fid`。
    pub fn effective_source_fid(&self) -> &str {
        if !self.source_fid.trim().is_empty() {
            self.source_fid.trim()
        } else {
            self.fid.trim()
        }
    }
}

impl From<&CloudFile> for crate::types::ShareFile {
    fn from(f: &CloudFile) -> Self {
        crate::types::ShareFile {
            fid: f.fid.clone(),
            fname: f.fname.clone(),
            fsize: f.fsize,
            isdir: f.isdir,
            fid_token: f.fid_token.clone(),
            modify_time: f.modify_time.clone(),
            source_fid: f.source_fid.clone(),
        }
    }
}

/// 网盘空间详情（总容量 / 已用，单位字节）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct QuotaInfo {
    pub used: i64,
    pub total: i64,
    pub used_in_trash: i64,
}

/// 分享信息（创建分享后查询得到的链接与提取码）。
#[derive(Debug, Clone, Default)]
pub struct ShareInfo {
    pub share_url: String,
    pub passcode: String,
    pub pwd_id: String,
    pub title: String,
    pub expired_type: i32,
    /// 非致命提示：分享已创建但某个后续设置没生效。
    pub warning: Option<String>,
}

/// 下载直链。
#[derive(Debug, Clone, Default)]
pub struct DownloadLink {
    pub fid: String,
    pub filename: String,
    pub download_url: String,
    pub size: i64,
    /// 下载完成后需删除的临时转存子目录 fid；None 表示无需清理。
    pub cleanup_dir_fid: Option<String>,
    /// 是否为 HLS（m3u8）转码流地址。
    pub is_hls: bool,
    /// 游客直链携带的游客态 Cookie（夸克/UC 的 `__pugs` 等）。
    pub guest_cookie: String,
    /// 备用 CDN 镜像直链（BaiduPCS locate 返回的多节点，去重后至多 6 条）；
    /// 与 `download_url` 同源同凭证，引擎在 `alt_sources` 里做分片轮询与慢节点切换。
    #[allow(clippy::struct_field_names)]
    pub mirror_urls: Vec<String>,
}

// ---------------------------------------------------------------------------
// ShareExpire（分享有效期中性码；各平台语义转换）
// ---------------------------------------------------------------------------

pub mod share_expire {
    pub const UNKNOWN: i32 = 0;
    pub const FOREVER: i32 = 1;
    pub const ONE_DAY: i32 = 2;
    pub const SEVEN_DAYS: i32 = 3;
    pub const THIRTY_DAYS: i32 = 4;

    pub const PAN115_FOREVER: i32 = 101;
    pub const PAN115_ONE_DAY: i32 = 102;
    pub const PAN115_THREE_DAYS: i32 = 103;
    pub const PAN115_SEVEN_DAYS: i32 = 104;
    pub const PAN115_FIFTEEN_DAYS: i32 = 105;

    /// 中性码 → 天数；永久返回 None（139 的 period、123 的 expiration 用）。
    /// 未知代码抛错（fail-loud：宁可报错也不要建错分享）。
    pub fn days_or_null(expired_type: i32) -> Result<Option<i32>, String> {
        match expired_type {
            ONE_DAY => Ok(Some(1)),
            SEVEN_DAYS => Ok(Some(7)),
            THIRTY_DAYS => Ok(Some(30)),
            FOREVER => Ok(None),
            _ => Err(format!("未知的分享有效期代码：{expired_type}")),
        }
    }

    /// 中性码 → 百度 `period`（0 = 永久有效）。
    pub fn baidu_period(expired_type: i32) -> Result<i32, String> {
        Ok(days_or_null(expired_type)?.unwrap_or(0))
    }

    /// 中性码 → 迅雷 `expiration_days`（字符串，-1 = 永久有效）。
    pub fn xunlei_days(expired_type: i32) -> Result<String, String> {
        Ok(days_or_null(expired_type)?.map(|d| d.to_string()).unwrap_or_else(|| "-1".into()))
    }

    /// 115 码位 → `share_duration`（-1 = 长期，其余为天数串）。
    pub fn pan115_duration(expired_type: i32) -> Result<String, String> {
        match expired_type {
            PAN115_FOREVER => Ok("-1".into()),
            PAN115_ONE_DAY => Ok("1".into()),
            PAN115_THREE_DAYS => Ok("3".into()),
            PAN115_SEVEN_DAYS => Ok("7".into()),
            PAN115_FIFTEEN_DAYS => Ok("15".into()),
            _ => Err(format!("未知的分享有效期代码：{expired_type}")),
        }
    }

    /// 115 `share_duration` 字符串 → 115 码位（认不出返回 UNKNOWN）。
    pub fn pan115_code_of(duration: &str) -> i32 {
        match duration.trim() {
            "-1" => PAN115_FOREVER,
            "1" => PAN115_ONE_DAY,
            "3" => PAN115_THREE_DAYS,
            "7" => PAN115_SEVEN_DAYS,
            "15" => PAN115_FIFTEEN_DAYS,
            _ => UNKNOWN,
        }
    }

    /// 115 返回的有效期文案（如 `15天` / `长期`）→ 115 码位。
    pub fn pan115_code_of_text(text: &str) -> i32 {
        let value = text.trim();
        if value.is_empty() {
            return UNKNOWN;
        }
        if value.contains("长期") || value.contains("永久") {
            return PAN115_FOREVER;
        }
        let days: String = value.chars().take_while(|c| c.is_ascii_digit()).collect();
        if days.is_empty() {
            UNKNOWN
        } else {
            pan115_code_of(&days)
        }
    }
}

// ---------------------------------------------------------------------------
// TransferSpaceGuard（转存前空间校验）
// ---------------------------------------------------------------------------

/// 字节数格式化（B / KB / MB / GB / TB）。
pub fn format_bytes(bytes: i64) -> String {
    if bytes <= 0 {
        return "0 B".into();
    }
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", units[unit])
    }
}

/// 校验 required_bytes 是否超过目标账号剩余空间，不足则报错。
/// 大小未知（None/<=0）或空间查询失败时放行（不阻塞既有流程）。
pub fn ensure_enough_space(required_bytes: Option<i64>, platform: &str, quota: Option<QuotaInfo>) -> Result<(), String> {
    let Some(required) = required_bytes else {
        return Ok(());
    };
    if required <= 0 {
        return Ok(());
    }
    let Some(quota) = quota else {
        return Ok(());
    };
    if quota.total <= 0 {
        return Ok(());
    }
    let free = quota.total - quota.used;
    if required > free {
        return Err(format!(
            "[{platform}] 剩余空间不足：需要 {}，当前可用 {}",
            format_bytes(required),
            format_bytes(free)
        ));
    }
    Ok(())
}

/// 批量转存前的「整批一次性」空间预算校验。
/// 返回 true = 已完成整批判定（放行或报错），调用方应跳过逐项校验。
pub fn ensure_enough_space_for_batch(sizes: &[i64], platform: &str, quota: Option<QuotaInfo>) -> Result<bool, String> {
    if sizes.iter().any(|&s| s <= 0) {
        return Ok(false);
    }
    let required: i64 = sizes.iter().sum();
    if required <= 0 {
        return Ok(false);
    }
    let Some(quota) = quota else {
        return Ok(true);
    };
    if quota.total <= 0 {
        return Ok(true);
    }
    let free = quota.total - quota.used;
    if required > free {
        return Err(format!(
            "[{platform}] 剩余空间不足：需要 {}，当前可用 {}",
            format_bytes(required),
            format_bytes(free)
        ));
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// ShareLinkParser
// ---------------------------------------------------------------------------

struct ParserRegexes {
    url: Regex,
    quark: Regex,
    uc: Regex,
    xunlei: Regex,
    baidu: Regex,
    baidu_init: Regex,
    baidu_apaas: Regex,
    c139: Regex,
    pan123: Regex,
    pan123_sub: Regex,
    pan123_srr: Regex,
    pan115: Regex,
    pan115_command: Regex,
    pwd_in_115_url: Regex,
    guangya: Regex,
    ilanzou: Regex,
    lanzou: Regex,
    pwd_in_lanzou_url: Regex,
    pwd_in_url: Regex,
    pwd_in_text: Regex,
}

fn regexes() -> &'static ParserRegexes {
    static RE: OnceLock<ParserRegexes> = OnceLock::new();
    RE.get_or_init(|| ParserRegexes {
        url: Regex::new(r"https?://[^\s]+").unwrap(),
        quark: Regex::new(r"(?i)pan\.quark\.cn/s/([A-Za-z0-9]+)").unwrap(),
        uc: Regex::new(r"(?i)drive\.uc\.cn/s/([A-Za-z0-9]+)").unwrap(),
        xunlei: Regex::new(r"(?i)pan\.xunlei\.com/s/([A-Za-z0-9_-]+)").unwrap(),
        baidu: Regex::new(r"(?i)(?:pan|yun)\.baidu\.com/s/(1[A-Za-z0-9_-]+)").unwrap(),
        baidu_init: Regex::new(r"(?i)(?:pan|yun)\.baidu\.com/share/init\?[^#\s]*?surl=([A-Za-z0-9_-]+)").unwrap(),
        baidu_apaas: Regex::new(r"(?i)(?:pan|yun)\.baidu\.com/apaas/share\?[^#\s]*?surl=([A-Za-z0-9_-]+)").unwrap(),
        c139: Regex::new(r"(?i)yun\.139\.com/shareweb/.*?/w/i/([A-Za-z0-9_-]+)").unwrap(),
        pan123: Regex::new(r"(?i)123(?:865|pan)\.(?:com|cn)/s/([A-Za-z0-9]+-[A-Za-z0-9]+)").unwrap(),
        pan123_sub: Regex::new(r"(?i)share\.123pan\.cn/123pan/([A-Za-z0-9-]+)").unwrap(),
        pan123_srr: Regex::new(r"(?i)api/srr\?sk=([A-Za-z0-9-]+)").unwrap(),
        pan115: Regex::new(r"(?i)115(?:cdn|rc)?\.com/s/(sw[A-Za-z0-9]+)").unwrap(),
        pan115_command: Regex::new(r"(?i)115(?:cdn|rc)?\.com/(sw[A-Za-z0-9]{8,})-([A-Za-z0-9]{4,8})").unwrap(),
        pwd_in_115_url: Regex::new(r"[?&]password=([A-Za-z0-9]+)").unwrap(),
        guangya: Regex::new(r"(?i)guangyapan\.com/s/([A-Za-z0-9_-]+)").unwrap(),
        ilanzou: Regex::new(r"(?i)(?:^|[/.])ilanzou\.(?:com|net|org|cn)/s/([A-Za-z0-9_-]+)").unwrap(),
        lanzou: Regex::new(r"(?i)(?:^|[/.])(?:lanzou[a-z0-9-]*|lan[zs]o[ux]|lanzn)\.(?:com|net|org|cn)/([A-Za-z0-9]+)").unwrap(),
        pwd_in_lanzou_url: Regex::new(r"(?i)[?&](?:pwd|pass|passcode|password)=([A-Za-z0-9]+)").unwrap(),
        pwd_in_url: Regex::new(r"[?&]pwd=([A-Za-z0-9]+)").unwrap(),
        pwd_in_text: Regex::new(r"(?:提取码|访问码|密码)[：:]\s*([A-Za-z0-9]{4,8})").unwrap(),
    })
}

fn group1(re: &Regex, url: &str) -> Option<String> {
    re.captures(url).and_then(|c| c.get(1)).map(|m| m.as_str().to_string())
}

fn pwd_from(url: &str, text: &str) -> Option<String> {
    group1(&regexes().pwd_in_url, url).or_else(|| group1(&regexes().pwd_in_text, text))
}

/// 从分享链接或整段分享文案中提取 share_id 与提取码。
pub fn parse_share(text: &str) -> Option<ParsedShare> {
    let trimmed = text.trim();
    let url = regexes()
        .url
        .find(trimmed)?
        .as_str()
        .trim_end_matches(['。', '，', ',', '；', ';', ')', ']', '}', '"', '\''])
        .to_string();
    let re = regexes();

    macro_rules! simple {
        ($regex:ident, $platform:ident, $pwd_kind:ident) => {
            if let Some(sid) = group1(&re.$regex, &url) {
                let pwd = match stringify!($pwd_kind) {
                    "url" => pwd_from(&url, trimmed),
                    "lanzou" => group1(&re.pwd_in_lanzou_url, &url)
                        .or_else(|| group1(&re.pwd_in_text, trimmed)),
                    "p115" => group1(&re.pwd_in_115_url, &url)
                        .or_else(|| group1(&re.pwd_in_text, trimmed)),
                    _ => None,
                };
                return Some(ParsedShare {
                    share_id: sid,
                    pwd,
                    platform: SharePlatform::$platform,
                });
            }
        };
    }

    simple!(quark, Quark, url);
    simple!(uc, Uc, url);
    simple!(xunlei, Xunlei, url);
    // 百度个人版 /s/1xxx（surl 不含开头的 "1"）
    if let Some(sid) = group1(&re.baidu, &url) {
        let surl = sid.strip_prefix('1').unwrap_or(&sid).to_string();
        return Some(ParsedShare {
            share_id: surl,
            pwd: pwd_from(&url, trimmed),
            platform: SharePlatform::Baidu,
        });
    }
    // 百度个人版 /share/init?surl=xxx
    if let Some(sid) = group1(&re.baidu_init, &url) {
        let surl = sid.strip_prefix('1').unwrap_or(&sid).to_string();
        return Some(ParsedShare {
            share_id: surl,
            pwd: pwd_from(&url, trimmed),
            platform: SharePlatform::Baidu,
        });
    }
    // 百度企业版 /apaas/share?surl=xxx（前缀 apaas: 标记，由 BaiduPCS-Rust 引擎解析）
    if let Some(surl) = group1(&re.baidu_apaas, &url) {
        return Some(ParsedShare {
            share_id: format!("apaas:{surl}"),
            pwd: pwd_from(&url, trimmed),
            platform: SharePlatform::Baidu,
        });
    }
    simple!(c139, C139, url);
    simple!(pan123, Pan123, url);
    simple!(pan123_sub, Pan123, url);
    simple!(pan123_srr, Pan123, url);
    simple!(pan115, Pan115, p115);
    // 115 口令形式：https://115.com/sws8lxs36jf-n307/
    if let Some(caps) = re.pan115_command.captures(&url) {
        return Some(ParsedShare {
            share_id: caps.get(1)?.as_str().to_string(),
            pwd: caps.get(2).map(|m| m.as_str().to_string()),
            platform: SharePlatform::Pan115,
        });
    }
    simple!(guangya, Guangya, url);
    // 蓝奏云优享版先于蓝奏云判断，避免混淆
    simple!(ilanzou, ILanzou, lanzou);
    simple!(lanzou, Lanzou, lanzou);
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_all_platforms() {
        let cases: Vec<(&str, SharePlatform, &str, Option<&str>)> = vec![
            (
                "https://pan.quark.cn/s/abc123?pwd=abcd 提取码：xyz1",
                SharePlatform::Quark,
                "abc123",
                Some("abcd"),
            ),
            ("夸克网盘 https://pan.quark.cn/s/XYZ9 提取码：ab12", SharePlatform::Quark, "XYZ9", Some("ab12")),
            ("https://drive.uc.cn/s/uu88", SharePlatform::Uc, "uu88", None),
            ("https://pan.xunlei.com/s/aBc_d-1", SharePlatform::Xunlei, "aBc_d-1", None),
            (
                "https://pan.baidu.com/s/1aBc_d-1?pwd=xyz0",
                SharePlatform::Baidu,
                "aBc_d-1",
                Some("xyz0"),
            ),
            (
                "https://yun.139.com/shareweb/#/w/i/99A-b",
                SharePlatform::C139,
                "99A-b",
                None,
            ),
            ("https://www.123pan.com/s/2785Vv-T4Ded", SharePlatform::Pan123, "2785Vv-T4Ded", None),
            ("https://www.123865.com/s/2785Vv-T4Ded", SharePlatform::Pan123, "2785Vv-T4Ded", None),
            ("https://115.com/s/sw123456789", SharePlatform::Pan115, "sw123456789", None),
            (
                "https://115.com/sws8lxs36jf-n307/",
                SharePlatform::Pan115,
                "sws8lxs36jf",
                Some("n307"),
            ),
            ("https://www.guangyapan.com/s/A_b-9", SharePlatform::Guangya, "A_b-9", None),
            ("https://www.ilanzou.com/s/ab12cd", SharePlatform::ILanzou, "ab12cd", None),
            ("https://wwap.lanzouj.com/iAB12c", SharePlatform::Lanzou, "iAB12c", None),
            ("https://wwp.lanzn.com/iAB12c", SharePlatform::Lanzou, "iAB12c", None),
            ("https://www.lanzoux.com/iAB12c?pwd=xyz9", SharePlatform::Lanzou, "iAB12c", Some("xyz9")),
            (
                "https://pan.baidu.com/share/init?surl=abcDEF12&pwd=9876",
                SharePlatform::Baidu,
                "abcDEF12",
                Some("9876"),
            ),
            (
                "https://pan.baidu.com/apaas/share?surl=entXYZ99&pwd=abcd",
                SharePlatform::Baidu,
                "apaas:entXYZ99",
                Some("abcd"),
            ),
        ];
        for (text, platform, share_id, pwd) in cases {
            let parsed = parse_share(text).unwrap_or_else(|| panic!("应识别: {text}"));
            assert_eq!(parsed.platform, platform, "平台不符: {text}");
            assert_eq!(parsed.share_id, share_id, "share_id 不符: {text}");
            assert_eq!(parsed.pwd.as_deref(), pwd, "pwd 不符: {text}");
        }
        assert!(parse_share("https://example.com/s/xxx").is_none());
    }

    #[test]
    fn ilanzou_not_confused_with_lanzou() {
        let parsed = parse_share("https://www.ilanzou.com/s/abcd1").unwrap();
        assert_eq!(parsed.platform, SharePlatform::ILanzou);
        let parsed = parse_share("https://lanzou.com/ab12").unwrap();
        assert_eq!(parsed.platform, SharePlatform::Lanzou);
    }

    #[test]
    fn expire_conversions() {
        assert_eq!(share_expire::days_or_null(share_expire::ONE_DAY).unwrap(), Some(1));
        assert_eq!(share_expire::days_or_null(share_expire::FOREVER).unwrap(), None);
        assert!(share_expire::days_or_null(99).is_err());
        assert_eq!(share_expire::baidu_period(share_expire::SEVEN_DAYS).unwrap(), 7);
        assert_eq!(share_expire::baidu_period(share_expire::FOREVER).unwrap(), 0);
        assert_eq!(share_expire::xunlei_days(share_expire::THIRTY_DAYS).unwrap(), "30");
        assert_eq!(share_expire::xunlei_days(share_expire::FOREVER).unwrap(), "-1");
        assert_eq!(share_expire::pan115_duration(share_expire::PAN115_THREE_DAYS).unwrap(), "3");
        assert_eq!(share_expire::pan115_code_of_text("15天"), share_expire::PAN115_FIFTEEN_DAYS);
        assert_eq!(share_expire::pan115_code_of_text("长期"), share_expire::PAN115_FOREVER);
    }

    #[test]
    fn space_guard() {
        let quota = QuotaInfo {
            used: 80,
            total: 100,
            used_in_trash: 0,
        };
        assert!(ensure_enough_space(Some(10), "x", Some(quota)).is_ok());
        assert!(ensure_enough_space(Some(30), "x", Some(quota)).is_err());
        assert!(ensure_enough_space(None, "x", Some(quota)).is_ok());
        assert!(ensure_enough_space(Some(30), "x", None).is_ok());
        // 批量：存在未知项 → 不做整批判定
        assert!(!ensure_enough_space_for_batch(&[10, 0], "x", Some(quota)).unwrap());
        assert!(ensure_enough_space_for_batch(&[10, 10], "x", Some(quota)).unwrap());
        assert!(ensure_enough_space_for_batch(&[15, 15], "x", Some(quota)).is_err());
    }
}
