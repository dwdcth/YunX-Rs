use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::browser::{CdpBrowser, LaunchOptions};
use crate::cdp::CdpClient;
use crate::cookies::{
    filter_baidu_pan_cookies, filter_cookies_for_domains, format_cookie_header, merge_cookies_by_name,
};

/// 百度登录宽限等待：捕获到 BDUSS 后等浏览器完成回调跳转（落盘 STOKEN/PTOKEN/PANPSC）的最长时间。
/// 老账号可能始终没有 STOKEN，到期后凭 BDUSS 即算成功，不拖慢不卡死。
const BAIDU_STOKEN_GRACE: Duration = Duration::from_secs(3);
/// 宽限期 Cookie 轮询间隔
const BAIDU_GRACE_POLL_INTERVAL: Duration = Duration::from_millis(300);

/// 百度登录 Cookie 完成判定（纯函数 `baidu_cookie_complete` 的返回值，便于单测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaiduCookieProgress {
    /// BDUSS 与 STOKEN 均已捕获：立即完成
    Complete,
    /// 仅捕获 BDUSS：进入宽限等待，等回调跳转落盘 STOKEN
    GraceWait,
    /// 连 BDUSS 都没有：继续常规轮询
    Pending,
}

/// 百度登录完成判定（纯函数）：
/// - 双有（BDUSS+STOKEN）→ 立即可完成；
/// - 仅 BDUSS → 宽限等待（回调跳转可能还在落盘其余 Cookie）；
/// - 无 BDUSS → 未就绪（STOKEN 单独出现不算，core 侧 BDUSS 才是登录态硬要求）。
pub fn baidu_cookie_complete(bduss: bool, stoken: bool) -> BaiduCookieProgress {
    match (bduss, stoken) {
        (true, true) => BaiduCookieProgress::Complete,
        (true, false) => BaiduCookieProgress::GraceWait,
        (false, _) => BaiduCookieProgress::Pending,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    Cookie,
    XunleiLocalStorage,
}

#[derive(Debug, Clone, Copy)]
pub struct LoginSpec {
    pub platform: &'static str,
    pub display_name: &'static str,
    pub url: &'static str,
    pub domains: &'static [&'static str],
    pub required_keys: &'static [&'static str],
    pub any_of_keys: &'static [&'static str],
    pub mode: AuthMode,
}

/// Extracted from core `XunleiWebCredential.READ_SCRIPT` (`credentials_Xqp0kJBXWhwaTpB6`).
pub const XUNLEI_READ_SCRIPT: &str = r#"(function(){try{
  var prefix='credentials_Xqp0kJBXWhwaTpB6';
  var sub=localStorage.getItem('current_sub');
  var raw=sub?localStorage.getItem(prefix+'@'+sub):localStorage.getItem(prefix);
  if(!raw)return '';
  var data=JSON.parse(raw);
  if(!data||typeof data!=='object'||Array.isArray(data))return '';
  if(sub&&data.sub&&String(data.sub)!==sub)return '';
  try{
    var c=JSON.parse(localStorage.getItem('captcha_Xqp0kJBXWhwaTpB6')||'{}');
    if(c&&c.token&&Date.parse(c.expires_at)>Date.now())data.captcha_token=c.token;
  }catch(e){}
  try{
    var all=document.cookie.split(';');
    for(var i=0;i<all.length;i++){
      var s=all[i].trim();
      if(s.indexOf('deviceid=')!==0)continue;
      var d=decodeURIComponent(s.slice(9));
      data.device_id=(d.indexOf('.')>-1&&d.length>32)?d.split('.')[1].slice(0,32):d;
      break;
    }
  }catch(e){}
  return JSON.stringify(data);
}catch(e){return ''}})()"#;

pub const CLOUD_LOGIN_SPECS: &[LoginSpec] = &[
    LoginSpec {
        platform: "quark",
        display_name: "夸克网盘",
        url: "https://pan.quark.cn/?fr=pc&platform=pc",
        domains: &[".quark.cn"],
        required_keys: &["__pus", "__puus"],
        any_of_keys: &[],
        mode: AuthMode::Cookie,
    },
    LoginSpec {
        platform: "uc",
        display_name: "UC网盘",
        url: "https://drive.uc.cn/",
        domains: &[".uc.cn"],
        required_keys: &["__pus", "__puus"],
        any_of_keys: &[],
        mode: AuthMode::Cookie,
    },
    LoginSpec {
        platform: "baidu",
        display_name: "百度网盘",
        url: "https://pan.baidu.com/",
        domains: &[".baidu.com"],
        required_keys: &["BDUSS"],
        any_of_keys: &[],
        mode: AuthMode::Cookie,
    },
    LoginSpec {
        platform: "c139",
        display_name: "移动云盘",
        url: "https://yun.139.com/m/#/login",
        domains: &["mail.10086.cn", "yun.139.com", ".10086.cn"],
        required_keys: &["Os_SSo_Sid", "RMKEY"],
        any_of_keys: &["authorization"],
        mode: AuthMode::Cookie,
    },
    LoginSpec {
        platform: "pan115",
        display_name: "115网盘",
        url: "https://115.com/",
        domains: &[".115.com", "115.com"],
        required_keys: &["UID", "SEID"],
        any_of_keys: &[],
        mode: AuthMode::Cookie,
    },
    LoginSpec {
        platform: "lanzou",
        display_name: "蓝奏云",
        url: "https://pc.woozooo.com/mydisk.php",
        domains: &["pc.woozooo.com", ".woozooo.com"],
        required_keys: &["ylogin", "phpdisk_info"],
        any_of_keys: &[],
        mode: AuthMode::Cookie,
    },
    LoginSpec {
        platform: "xunlei",
        display_name: "迅雷云盘",
        url: "https://pan.xunlei.com/",
        domains: &[".xunlei.com"],
        required_keys: &[],
        any_of_keys: &[],
        mode: AuthMode::XunleiLocalStorage,
    },
];

pub const VIDEO_LOGIN_SPECS: &[LoginSpec] = &[
    LoginSpec {
        platform: "BILIBILI",
        display_name: "哔哩哔哩",
        url: "https://passport.bilibili.com/login",
        domains: &[".bilibili.com", "bilibili.com"],
        required_keys: &["SESSDATA"],
        any_of_keys: &[],
        mode: AuthMode::Cookie,
    },
    LoginSpec {
        platform: "XHS",
        display_name: "小红书",
        url: "https://www.xiaohongshu.com/login",
        domains: &[".xiaohongshu.com", "xiaohongshu.com"],
        required_keys: &["web_session"],
        any_of_keys: &[],
        mode: AuthMode::Cookie,
    },
    LoginSpec {
        platform: "PIXIV",
        display_name: "Pixiv",
        url: "https://accounts.pixiv.net/login",
        domains: &[".pixiv.net", "pixiv.net"],
        required_keys: &["PHPSESSID"],
        any_of_keys: &[],
        mode: AuthMode::Cookie,
    },
];

pub fn find_cloud_login_spec(platform: &str) -> Option<&'static LoginSpec> {
    let p = platform.to_ascii_lowercase();
    CLOUD_LOGIN_SPECS.iter().find(|s| s.platform == p)
}

pub fn find_video_login_spec(platform: &str) -> Option<&'static LoginSpec> {
    let p = platform.to_ascii_uppercase();
    VIDEO_LOGIN_SPECS.iter().find(|s| s.platform == p)
}

pub fn supports_web_login(platform: &str) -> bool {
    find_cloud_login_spec(platform).is_some() || find_video_login_spec(platform).is_some()
}

/// Launch system Chromium in `--app` mode and poll CDP until login credentials are captured.
pub fn web_login(
    browser_path: Option<PathBuf>,
    spec: &LoginSpec,
    cancel: Arc<AtomicBool>,
    mut on_status: impl FnMut(String),
) -> Result<String, String> {
    on_status(format!("正在启动浏览器打开 {} 登录页…", spec.display_name));
    let mut browser = CdpBrowser::launch(&LaunchOptions {
        browser_path,
        initial_url: spec.url.to_string(),
        headless: false,
        app_mode: true,
        window_size: (1100, 820),
        ..LaunchOptions::default()
    })?;

    let mut client = CdpClient::connect_first_page(browser.debug_port(), Duration::from_secs(12))?;
    let _ = client.send("Network.enable", serde_json::json!({}));
    let _ = client.send("Runtime.enable", serde_json::json!({}));

    on_status(format!(
        "请在弹出的浏览器窗口中完成 {} 登录（完成后自动关闭并保存）",
        spec.display_name
    ));

    let deadline = Instant::now() + Duration::from_secs(5 * 60);
    let mut last_log = Instant::now();
    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            client.close();
            browser.close();
            return Err("已取消登录".to_string());
        }
        if !browser.is_alive() {
            return Err("登录窗口已关闭（未检测到登录凭据）".to_string());
        }

        match spec.mode {
            AuthMode::Cookie => {
                if let Ok(cookies) = client.get_all_cookies() {
                    let mut deduped = if spec.platform == "baidu" {
                        filter_baidu_pan_cookies(&cookies)
                    } else {
                        let matched = filter_cookies_for_domains(&cookies, spec.domains);
                        merge_cookies_by_name(&matched)
                    };
                    let names: std::collections::HashSet<&str> =
                        deduped.iter().map(|(k, _)| k.as_str()).collect();
                    let req_ok = !spec.required_keys.is_empty()
                        && spec.required_keys.iter().all(|k| names.contains(k));
                    let any_ok = !spec.any_of_keys.is_empty()
                        && spec.any_of_keys.iter().any(|k| names.contains(k));
                    let finish = req_ok || any_ok;
                    // ★ 百度特判：required（BDUSS）到手 ≠ 完成——回调跳转还要落盘 STOKEN/PTOKEN/PANPSC。
                    //   双有立即返回；仅 BDUSS 宽限等待最多 3 秒，到期后凭 BDUSS 照样成功（老账号无 STOKEN 也能用）。
                    if finish && spec.platform == "baidu" {
                        match baidu_cookie_complete(names.contains("BDUSS"), names.contains("STOKEN")) {
                            BaiduCookieProgress::Complete => {}
                            BaiduCookieProgress::GraceWait => {
                                on_status(
                                    "已捕获 BDUSS，等待百度回调跳转落盘 STOKEN（最多 3 秒）…"
                                        .to_string(),
                                );
                                let waited =
                                    baidu_grace_wait(&mut client, &mut browser, &cancel, spec);
                                // 宽限期重新收集的整组 Cookie 覆盖旧集合（可能已带上 STOKEN/PTOKEN）；
                                // 仅在新集合仍含 BDUSS 时替换，防御 CDP 抖动丢登录态
                                if waited.iter().any(|(k, _)| k == "BDUSS") {
                                    deduped = waited;
                                }
                            }
                            // req_ok 已保证 BDUSS 存在，此分支实际不可达；防御性保持原判定
                            BaiduCookieProgress::Pending => {}
                        }
                    }
                    if finish {
                        let header = format_cookie_header(&deduped);
                        client.close();
                        browser.close();
                        return Ok(header);
                    }
                    if last_log.elapsed() >= Duration::from_secs(10) {
                        last_log = Instant::now();
                        on_status(format!(
                            "等待登录中… 已捕获 {} 个 Cookie",
                            deduped.len()
                        ));
                    }
                }
            }
            AuthMode::XunleiLocalStorage => {
                if let Ok(val) = client.evaluate(XUNLEI_READ_SCRIPT)
                    && let Some(raw) = val.as_str()
                    && !raw.is_empty()
                    && raw.contains("access_token")
                {
                    client.close();
                    browser.close();
                    return Ok(raw.to_string());
                }
            }
        }

        std::thread::sleep(Duration::from_millis(1000));
    }

    client.close();
    browser.close();
    Err("登录超时（5 分钟）".to_string())
}

/// 百度宽限等待：BDUSS 已捕获但 STOKEN 未落盘时，轮询 Cookie 最多 `BAIDU_STOKEN_GRACE`
/// 让浏览器完成回调跳转。期间 STOKEN 出现 → 提前结束；到期/取消/浏览器关闭 → 按手头 Cookie 结束
/// （BDUSS 已算成功）。返回等待结束后最新一轮的 .baidu.com Cookie 集合（可能为空，由调用方决定是否采用）。
fn baidu_grace_wait(
    client: &mut CdpClient,
    browser: &mut CdpBrowser,
    cancel: &AtomicBool,
    spec: &LoginSpec,
) -> Vec<(String, String)> {
    let deadline = Instant::now() + BAIDU_STOKEN_GRACE;
    let mut latest = Vec::new();
    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) || !browser.is_alive() {
            break;
        }
        std::thread::sleep(BAIDU_GRACE_POLL_INTERVAL);
        if let Ok(cookies) = client.get_all_cookies() {
            let deduped = if spec.platform == "baidu" {
                filter_baidu_pan_cookies(&cookies)
            } else {
                let matched = filter_cookies_for_domains(&cookies, spec.domains);
                merge_cookies_by_name(&matched)
            };
            let complete = baidu_cookie_complete(
                deduped.iter().any(|(k, _)| k == "BDUSS"),
                deduped.iter().any(|(k, _)| k == "STOKEN"),
            ) == BaiduCookieProgress::Complete;
            latest = deduped;
            if complete {
                break;
            }
        }
    }
    latest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baidu_cookie_complete_matrix() {
        // 双有 → 立即完成
        assert_eq!(
            baidu_cookie_complete(true, true),
            BaiduCookieProgress::Complete
        );
        // 仅 BDUSS → 宽限等待（回调跳转可能还在落盘 STOKEN/PTOKEN）
        assert_eq!(
            baidu_cookie_complete(true, false),
            BaiduCookieProgress::GraceWait
        );
        // 仅 STOKEN / 双无 → 未就绪（BDUSS 是 core 侧登录态硬要求）
        assert_eq!(
            baidu_cookie_complete(false, true),
            BaiduCookieProgress::Pending
        );
        assert_eq!(
            baidu_cookie_complete(false, false),
            BaiduCookieProgress::Pending
        );
    }

    #[test]
    fn baidu_spec_requires_only_bduss_and_targets_baidu_domain() {
        // 宽限等待建立在 required=BDUSS 的既有 spec 之上，确认契约未被破坏
        let spec = find_cloud_login_spec("baidu").unwrap();
        assert_eq!(spec.required_keys, &["BDUSS"]);
        assert_eq!(spec.domains, &[".baidu.com"]);
        assert_eq!(spec.mode, AuthMode::Cookie);
    }

    #[test]
    fn grace_wait_bounds_cover_stoken_arrival_window() {
        // 常量契约：宽限 3 秒、300ms 轮询——足够覆盖百度回调跳转，又不拖慢整体流程
        assert_eq!(BAIDU_STOKEN_GRACE, Duration::from_secs(3));
        assert_eq!(BAIDU_GRACE_POLL_INTERVAL, Duration::from_millis(300));
    }

    #[test]
    fn pixiv_login_spec_uses_current_login_route() {
        let spec = find_video_login_spec("PIXIV").unwrap();
        assert_eq!(spec.url, "https://accounts.pixiv.net/login");
    }
}
