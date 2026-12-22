//! YunX 纯 Rust 核心：替代原 Kotlin + GraalVM Native Image 共享库（`libyunxcore.so`）。
#![recursion_limit = "1024"]

pub mod backup;
pub mod client;
pub mod cloud;
pub mod context;
pub mod db;
pub mod download;
pub mod engine;
pub mod gate;
pub mod github;
pub mod http;
pub mod kv;
pub mod misc;
pub mod security;
pub mod settings;
pub mod share_link;
pub mod types;
pub mod video;

pub use client::{
    CoreClient, CoreError, HeadlessWebHandler, find_core_library, register_headless_web_handler,
};
pub use gate::ImportGate;
pub use types::*;

/// 平台 API 层统一结果类型：Err 携带面向用户的中文错误文案（对齐 Kotlin Exception.message）。
pub type ApiResult<T> = std::result::Result<T, String>;

pub fn err_str<T>(msg: impl Into<String>) -> ApiResult<T> {
    Err(msg.into())
}

/// 当前核心版本（与 version.txt 同步）。
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 预发布版标记（version.txt 以 -preview 结尾时为 true）。
pub fn app_is_preview() -> bool {
    APP_VERSION.contains("-preview") || APP_VERSION.contains("-rc") || APP_VERSION.contains("-beta")
}
