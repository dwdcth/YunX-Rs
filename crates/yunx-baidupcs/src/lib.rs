//! Curated pure-Rust Baidu Netdisk protocol library adapted from
//! `vendor/BaiduPCS-Rust` (`https://github.com/komorebiCarry/BaiduPCS-Rust`).
//!
//! Only the stateless/client protocol core (`sign`, `auth::{constants,types,cookie_login}`,
//! `common::{proxy,retry}`, `transfer::types`, `netdisk::{client,types,share_expire,cloud_dl,share}`)
//! is compiled into this crate via `build.rs` + `patches/baidupcs-rust/*.patch`.
//! See `docs/baidupcs-rust-vendor.md` for architecture, dependency rationale, and patch notes.

#![allow(dead_code, unused_imports, clippy::all)]

include!(concat!(env!("OUT_DIR"), "/vendor_mods.rs"));

pub use auth::{parse_cookie_string, CookieLoginAuth, UserAuth};
pub use common::{ProxyConfig, ProxyType};
pub use netdisk::{
    FileItem, FileListResponse, FileOperationItem, FileOperationOutcome, NetdiskClient, OnDup,
    RenameItem, ShareSetResponse,
};
pub use sign::{generate_devuid, share_surl_info_sign, LocateSign};
pub use transfer::{
    ShareFileListResult, ShareKind, ShareLink, SharePageInfo, SharedFileInfo, TransferResult,
};

/// Default Android PCS User-Agent matching `LocateSign` download requests.
pub fn mobile_user_agent() -> &'static str {
    NetdiskClient::default_mobile_ua()
}
