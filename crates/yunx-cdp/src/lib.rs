pub mod browser;
pub mod cdp;
pub mod cookies;
pub mod headless;
pub mod login;

pub use browser::{CdpBrowser, LaunchOptions, find_chromium};
pub use cdp::CdpClient;
pub use cookies::{CookieEntry, filter_cookies_for_domains, merge_cookies_by_name};
pub use headless::{HeadlessExtractRequest, headless_extract, headless_extract_json};
pub use login::{
    AuthMode, LoginSpec, XUNLEI_READ_SCRIPT, find_cloud_login_spec, find_video_login_spec,
    supports_web_login, web_login,
};
