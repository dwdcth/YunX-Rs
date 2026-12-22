//! Build script for `yunx-baidupcs`.
//!
//! Copies the curated pure-Rust Baidu Netdisk protocol subset from the clean git
//! submodule `vendor/BaiduPCS-Rust/backend/src/` into `OUT_DIR/vendor_src/` and
//! applies all unified diff patches in `patches/baidupcs-rust/*.patch` in lexical
//! order using a strict pure-Rust patch applier (no external `patch` binary needed,
//! keeping `vendor/BaiduPCS-Rust` 100% clean across Linux, macOS, and Windows).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Pure-core subset files extracted from `vendor/BaiduPCS-Rust/backend/src/`.
/// Excludes server/web/db/autobackup/encryption/upload-scheduler modules to avoid
/// `rusqlite 0.31` (`links = "sqlite3"`) conflicts and heavy server dependencies.
const VENDOR_FILES: &[&str] = &[
    "sign/mod.rs",
    "sign/devuid.rs",
    "sign/locate.rs",
    "sign/share_sign.rs",
    "auth/constants.rs",
    "auth/types.rs",
    "auth/cookie_login.rs",
    "common/proxy.rs",
    "common/retry.rs",
    "transfer/types.rs",
    "netdisk/client.rs",
    "netdisk/types.rs",
    "netdisk/share_expire.rs",
    "netdisk/cloud_dl.rs",
    "netdisk/share/mod.rs",
    "netdisk/share/common.rs",
    "netdisk/share/personal.rs",
    "netdisk/share/apaas.rs",
    "netdisk/testdata/share_record_page1.json",
];

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("crates/yunx-baidupcs must live two levels under repo root")
        .to_path_buf();

    let vendor_src = repo_root.join("vendor/BaiduPCS-Rust/backend/src");
    let patches_dir = repo_root.join("patches/baidupcs-rust");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR")).join("vendor_src");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", patches_dir.display());

    if !vendor_src.join("netdisk/client.rs").is_file() {
        panic!(
            "vendor/BaiduPCS-Rust submodule is missing at {}. Run `git submodule update --init --recursive`.",
            vendor_src.display()
        );
    }

    // 1. Copy curated subset cleanly into OUT_DIR/vendor_src/
    for rel in VENDOR_FILES {
        let src = vendor_src.join(rel);
        println!("cargo:rerun-if-changed={}", src.display());
        let dst = out_dir.join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)
                .unwrap_or_else(|e| panic!("failed to create {}: {e}", parent.display()));
        }
        fs::copy(&src, &dst)
            .unwrap_or_else(|e| panic!("failed to copy {} -> {}: {e}", src.display(), dst.display()));
    }

    // 2. Collect and apply unified diff patches in lexical order
    if patches_dir.is_dir() {
        let mut patches: Vec<PathBuf> = fs::read_dir(&patches_dir)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", patches_dir.display()))
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("patch"))
            .collect();
        patches.sort();

        for patch_path in patches {
            println!("cargo:rerun-if-changed={}", patch_path.display());
            let patch_text = fs::read_to_string(&patch_path)
                .unwrap_or_else(|e| panic!("failed to read patch {}: {e}", patch_path.display()));
            apply_unified_patch(&out_dir, &patch_path, &patch_text);
        }
    }

    // 3. Generate module loader with literal `#[path = "..."]` attributes (cross-platform safe)
    let path_lit = |rel: &str| format!("{:?}", out_dir.join(rel).to_string_lossy());
    let loader = format!(
        r#"pub mod sign {{
    #[path = {sign_mod}]
    mod inner;
    pub use inner::{{devuid, generate_devuid, locate, share_sign, share_surl_info_sign, LocateSign}};
}}

pub mod auth {{
    #[path = {auth_constants}]
    pub mod constants;
    #[path = {auth_cookie_login}]
    pub mod cookie_login;
    #[path = {auth_types}]
    pub mod types;

    pub use cookie_login::{{parse_cookie_string, CookieLoginAuth}};
    pub use types::{{
        AccountConfig, AccountDownloadConfig, AccountSummary, AccountUploadConfig, AccountsData,
        CookieLoginApiRequest, LoginRequest, LoginResponse, PublicUserInfo, QRCode, QRCodeStatus,
        QRCodeStatusResponse, Uid, UserAuth,
    }};
}}

pub mod common {{
    #[path = {common_proxy}]
    pub mod proxy;
    #[path = {common_retry}]
    pub mod retry;

    pub use proxy::{{ProxyConfig, ProxyType}};

    /// Lightweight no-op proxy fallback shim so `netdisk/client.rs` compiles without
    /// pulling server-only `tokio-util` cancellation tokens.
    pub mod proxy_fallback {{
        use super::ProxyConfig;

        #[derive(Debug, Default)]
        pub struct ProxyFallbackManager;

        impl ProxyFallbackManager {{
            pub fn is_fallen_back(&self) -> bool {{
                false
            }}
            pub fn record_success(&self) {{}}
            pub fn record_failure(&self) -> bool {{
                false
            }}
            pub async fn user_proxy_config(&self) -> Option<ProxyConfig> {{
                None
            }}
            pub async fn execute_fallback(&self) {{}}
        }}

        pub fn is_proxy_or_connection_error(_err: &anyhow::Error) -> bool {{
            false
        }}
    }}

    pub use proxy_fallback::{{is_proxy_or_connection_error, ProxyFallbackManager}};
}}

pub mod transfer {{
    #[path = {transfer_types}]
    pub mod types;

    pub use types::{{
        CleanupResult, CleanupStatus, ShareFileListResult, ShareKind, ShareLink, SharePageInfo,
        SharedFileInfo, TransferError, TransferResult,
    }};
}}

pub mod netdisk {{
    #[path = {netdisk_client}]
    pub mod client;
    #[path = {netdisk_cloud_dl}]
    pub mod cloud_dl;
    #[path = {netdisk_share}]
    pub mod share;
    #[path = {netdisk_share_expire}]
    pub mod share_expire;
    #[path = {netdisk_types}]
    pub mod types;

    pub use client::NetdiskClient;
    pub use cloud_dl::{{
        AddTaskRequest, AddTaskResponse, AutoDownloadConfig, ClearTasksResponse, CloudDlFileInfo,
        CloudDlTaskInfo, CloudDlTaskStatus, ListTaskRequest, OperationResponse, QueryTaskRequest,
        TaskListResponse,
    }};
    pub use share_expire::ShareMexpireResponse;
    pub use types::*;
}}
"#,
        sign_mod = path_lit("sign/mod.rs"),
        auth_constants = path_lit("auth/constants.rs"),
        auth_cookie_login = path_lit("auth/cookie_login.rs"),
        auth_types = path_lit("auth/types.rs"),
        common_proxy = path_lit("common/proxy.rs"),
        common_retry = path_lit("common/retry.rs"),
        transfer_types = path_lit("transfer/types.rs"),
        netdisk_client = path_lit("netdisk/client.rs"),
        netdisk_cloud_dl = path_lit("netdisk/cloud_dl.rs"),
        netdisk_share = path_lit("netdisk/share/mod.rs"),
        netdisk_share_expire = path_lit("netdisk/share_expire.rs"),
        netdisk_types = path_lit("netdisk/types.rs"),
    );
    let loader_path = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR")).join("vendor_mods.rs");
    fs::write(&loader_path, loader)
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", loader_path.display()));
}

fn apply_unified_patch(out_root: &Path, patch_path: &Path, patch_text: &str) {
    let raw_lines: Vec<&str> = patch_text.lines().collect();
    let mut i = 0;

    while i < raw_lines.len() {
        let line = raw_lines[i];
        if !line.starts_with("--- ") {
            i += 1;
            continue;
        }
        if i + 1 >= raw_lines.len() || !raw_lines[i + 1].starts_with("+++ ") {
            panic!("Malformed patch header in {} at line {}", patch_path.display(), i + 1);
        }
        let target_header = raw_lines[i + 1]
            .trim_start_matches("+++ ")
            .split('\t')
            .next()
            .unwrap_or("")
            .trim();
        let rel_path = target_header
            .strip_prefix("b/backend/src/")
            .or_else(|| target_header.strip_prefix("backend/src/"))
            .unwrap_or_else(|| {
                panic!(
                    "Unexpected patch target path `{target_header}` in {} (expected `b/backend/src/...`)",
                    patch_path.display()
                )
            });

        i += 2;
        let file_path = out_root.join(rel_path);
        let original = fs::read_to_string(&file_path)
            .unwrap_or_else(|e| panic!("Patch target missing {}: {e}", file_path.display()));
        let had_trailing_nl = original.ends_with('\n');
        let line_ending = if original.contains("\r\n") { "\r\n" } else { "\n" };
        let mut lines: Vec<String> = original
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
            .collect();
        if had_trailing_nl && lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }

        let mut line_offset: isize = 0;
        let mut applied_hunks = 0usize;

        while i < raw_lines.len() && !raw_lines[i].starts_with("--- ") {
            if !raw_lines[i].starts_with("@@ ") {
                i += 1;
                continue;
            }
            let (old_start, _old_count, _new_start, _new_count) =
                parse_hunk_header(raw_lines[i], patch_path, i + 1);
            i += 1;

            let mut hunk_lines: Vec<(char, String)> = Vec::new();
            while i < raw_lines.len()
                && !raw_lines[i].starts_with("@@ ")
                && !raw_lines[i].starts_with("--- ")
                && !raw_lines[i].starts_with("diff --git ")
            {
                let hl = raw_lines[i];
                if hl == r"\ No newline at end of file" {
                    i += 1;
                    continue;
                }
                let prefix = hl.chars().next().unwrap_or(' ');
                if !matches!(prefix, ' ' | '+' | '-') {
                    break;
                }
                let content = hl[prefix.len_utf8()..].to_string();
                hunk_lines.push((prefix, content));
                i += 1;
            }

            let base_idx = ((old_start as isize - 1) + line_offset).max(0) as usize;
            let expected_old: Vec<&str> = hunk_lines
                .iter()
                .filter(|(p, _)| *p == ' ' || *p == '-')
                .map(|(_, s)| s.as_str())
                .collect();

            // Strict verification against expected lines (exact position first, tiny ±5 drift tolerance)
            let matched_pos = find_hunk_position(&lines, base_idx, &expected_old).unwrap_or_else(|| {
                panic!(
                    "Patch hunk failed to apply cleanly to `{rel_path}` (patch {}, expected around line {old_start}). \
                     Did vendor/BaiduPCS-Rust change upstream?",
                    patch_path.display()
                )
            });

            let replacement: Vec<String> = hunk_lines
                .iter()
                .filter(|(p, _)| *p == ' ' || *p == '+')
                .map(|(_, s)| s.clone())
                .collect();

            let old_len = expected_old.len();
            let new_len = replacement.len();
            lines.splice(matched_pos..matched_pos + old_len, replacement);
            line_offset += new_len as isize - old_len as isize;
            applied_hunks += 1;
        }

        if applied_hunks == 0 {
            panic!("Patch {} had zero hunks for `{rel_path}`", patch_path.display());
        }

        let mut output = lines.join(line_ending);
        if had_trailing_nl {
            output.push_str(line_ending);
        }
        fs::write(&file_path, output)
            .unwrap_or_else(|e| panic!("failed to write patched {}: {e}", file_path.display()));
    }
}

fn find_hunk_position(lines: &[String], hint: usize, expected: &[&str]) -> Option<usize> {
    let matches_at = |pos: usize| -> bool {
        if pos + expected.len() > lines.len() {
            return false;
        }
        expected
            .iter()
            .enumerate()
            .all(|(k, exp)| lines[pos + k] == *exp)
    };

    if matches_at(hint) {
        return Some(hint);
    }
    for delta in 1..=5usize {
        if let Some(p) = hint.checked_sub(delta) {
            if matches_at(p) {
                return Some(p);
            }
        }
        if matches_at(hint + delta) {
            return Some(hint + delta);
        }
    }
    None
}

fn parse_hunk_header(header: &str, patch_path: &Path, line_no: usize) -> (usize, usize, usize, usize) {
    // Format: @@ -old_start,old_count +new_start,new_count @@ ...
    let inner = header
        .strip_prefix("@@ ")
        .and_then(|s| s.split(" @@").next())
        .unwrap_or_else(|| {
            panic!("Invalid hunk header `{header}` in {}:{line_no}", patch_path.display())
        });
    let mut parts = inner.split_whitespace();
    let old_part = parts.next().unwrap_or("").strip_prefix('-').unwrap_or("");
    let new_part = parts.next().unwrap_or("").strip_prefix('+').unwrap_or("");

    let parse_pair = |p: &str| -> (usize, usize) {
        if let Some((a, b)) = p.split_once(',') {
            (a.parse().unwrap_or(1), b.parse().unwrap_or(1))
        } else {
            (p.parse().unwrap_or(1), 1)
        }
    };
    let (os, oc) = parse_pair(old_part);
    let (ns, nc) = parse_pair(new_part);
    (os, oc, ns, nc)
}
