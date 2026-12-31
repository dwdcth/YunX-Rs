use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use futures_core::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use tera::Context as TeraCtx;
use tokio_util::io::ReaderStream;
use yunx_core::{json_error, json_ok};
use yunx_downloadd::IfExists;

use crate::auth::{OnceTokenState, SESSION_COOKIE_NAME};
use crate::config::fmt_bytes;
use crate::path_guard::{list_subdirs, resolve_safe_save_dir};
use crate::runtime::{AppState, CRED_EXPORT_FORMAT, CredentialExportFile};

const ASSET_DAISYUI: &str = include_str!("../assets/daisyui.min.css");
const ASSET_APP_CSS: &str = include_str!("../assets/app.css");
const ASSET_HTMX: &str = include_str!("../assets/htmx.min.js");
const ASSET_ALPINE: &str = include_str!("../assets/alpine.min.js");
const ASSET_APP_JS: &str = include_str!("../assets/app.js");

const CLOUD_PLATFORMS: &[(&str, &str, bool)] = &[
    ("quark", "夸克网盘", true),
    ("uc", "UC网盘", true),
    ("xunlei", "迅雷云盘", true),
    ("baidu", "百度网盘", true),
    ("c139", "移动云盘", true),
    ("pan123", "123云盘", false),
    ("pan115", "115网盘", true),
    ("guangya", "光鸭云盘", false),
    ("ilanzou", "蓝奏优享", false),
    ("lanzou", "蓝奏云", true),
];

const VIDEO_CDP_PLATFORMS: &[(&str, &str)] = &[
    ("BILIBILI", "哔哩哔哩"),
    ("XHS", "小红书"),
    ("PIXIV", "Pixiv"),
];

pub fn build_router(state: Arc<AppState>) -> Router {
    let public_routes = Router::new()
        .route("/login", get(login_page).post(login_submit))
        .route("/logout", post(logout_submit))
        .route("/api/health", get(api_health))
        .route("/api/auth/callback/{token}", post(api_remote_login_callback))
        .route("/assets/daisyui.min.css", get(asset_daisyui))
        .route("/assets/app.css", get(asset_app_css))
        .route("/assets/htmx.min.js", get(asset_htmx))
        .route("/assets/alpine.min.js", get(asset_alpine))
        .route("/assets/app.js", get(asset_app_js));

    let cli_dl_routes = Router::new()
        .route("/downloads/yunx-cli", get(download_cli_default))
        .route("/downloads/yunx-cli/{name}", get(download_cli_named));

    let protected_routes = Router::new()
        .route("/", get(page_resolve))
        .route("/downloads", get(page_downloads))
        .route("/drive", get(page_drive))
        .route("/video", get(page_video))
        .route("/accounts", get(page_accounts))
        .route("/settings", get(page_settings))
        .route("/api/dirs", get(api_dirs))
        .route("/api/resolve", post(api_resolve))
        .route("/api/history/clear", post(api_history_clear))
        .route("/api/bookmarks/add", post(api_bookmark_add))
        .route("/api/bookmarks/partial", get(api_bookmarks_partial))
        .route("/api/bookmarks/create", post(api_bookmarks_create))
        .route("/api/bookmarks/category", post(api_bookmarks_category))
        .route("/api/bookmarks/delete", post(api_bookmarks_delete))
        .route("/api/share/open", post(api_share_open))
        .route("/api/share/nav", post(api_share_nav))
        .route("/api/share/download-one", post(api_share_download_one))
        .route("/api/share/download-batch", post(api_share_download_batch))
        .route("/api/share/download-folder", post(api_share_download_folder))
        .route("/api/github/download", post(api_github_download))
        .route("/api/magnet/submit", post(api_magnet_submit))
        .route("/api/downloads/partial", get(api_downloads_partial))
        .route("/api/downloads/add", post(api_downloads_add))
        .route("/api/downloads/submit-url", post(api_downloads_submit_url))
        .route("/api/downloads/action", post(api_downloads_action))
        .route("/api/downloads/speed-limit", post(api_downloads_speed_limit))
        .route("/api/drive/files", get(api_drive_files).post(api_drive_files))
        .route("/api/drive/mkdir", post(api_drive_mkdir))
        .route("/api/drive/download", post(api_drive_download))
        .route("/api/drive/download-batch", post(api_drive_download_batch))
        .route("/api/drive/delete", post(api_drive_delete))
        .route("/api/drive/rename", post(api_drive_rename))
        .route("/api/drive/share", post(api_drive_share))
        .route("/api/video/parse", post(api_video_parse))
        .route("/api/video/download", post(api_video_download))
        .route("/api/accounts/list-partial", get(api_accounts_list_partial))
        .route(
            "/api/accounts/remote-login/start",
            post(api_remote_login_start),
        )
        .route(
            "/api/accounts/remote-login/status/{token}",
            get(api_remote_login_status),
        )
        .route("/api/accounts/import-file", post(api_accounts_import_file))
        .route("/api/accounts/cookie", post(api_accounts_cookie))
        .route("/api/accounts/password", post(api_accounts_password))
        .route("/api/accounts/primary", post(api_accounts_primary))
        .route("/api/accounts/remove", post(api_accounts_remove))
        .route(
            "/api/accounts/backup/import",
            post(api_accounts_backup_import),
        )
        .route(
            "/api/accounts/backup/export",
            post(api_accounts_backup_export),
        )
        .route("/api/settings/save", post(api_settings_save))
        .route(
            "/api/settings/fetch-trackers",
            post(api_settings_fetch_trackers),
        )
        .route("/api/plugins/install-url", post(api_plugins_install_url))
        .route("/api/plugins/install-file", post(api_plugins_install_file))
        .route("/api/plugins/toggle", post(api_plugins_toggle))
        .route("/api/plugins/delete", post(api_plugins_delete))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_auth_middleware,
        ));

    Router::new()
        .merge(public_routes)
        .merge(cli_dl_routes)
        .merge(protected_routes)
        .layer(DefaultBodyLimit::max(32 * 1024 * 1024))
        .with_state(state)
}

async fn require_auth_middleware(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    if !state.auth.is_required() {
        return next.run(req).await;
    }
    let headers = req.headers();
    let cookie = headers.get(header::COOKIE).and_then(|v| v.to_str().ok());
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let tok = headers.get("x-yunx-token").and_then(|v| v.to_str().ok());
    if state.auth.verify_cookie_or_header(cookie, auth, tok) {
        return next.run(req).await;
    }
    if req.uri().path().starts_with("/api/") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"ok": false, "error": "未授权，请先登录"})),
        )
            .into_response();
    }
    Redirect::to("/login").into_response()
}

fn base_ctx(state: &AppState, nav: &str) -> TeraCtx {
    let mut ctx = TeraCtx::new();
    ctx.insert("version", &state.version);
    ctx.insert("nav", nav);
    ctx.insert("auth_required", &state.auth.is_required());
    ctx.insert("ignore_ssl", &yunx_host::ignore_ssl_cert());
    ctx
}

fn render_html(state: &AppState, tpl: &str, ctx: &TeraCtx) -> Response {
    match state.tera.render(tpl, ctx) {
        Ok(body) => Html(body).into_response(),
        Err(e) => {
            let mut msg = format!("{e}");
            let mut src = std::error::Error::source(&e);
            while let Some(cause) = src {
                msg.push_str(&format!("\n  caused by: {cause}"));
                src = cause.source();
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html(format!("<pre>模板渲染错误 ({tpl}): {msg}</pre>")),
            )
                .into_response()
        }
    }
}

fn render_html_toast(state: &AppState, tpl: &str, ctx: &TeraCtx, toast: &str, kind: &str) -> Response {
    let mut resp = render_html(state, tpl, ctx);
    attach_toast(&mut resp, toast, kind);
    resp
}

fn attach_toast(resp: &mut Response, text: &str, kind: &str) {
    let payload = json!({ "text": text, "kind": kind }).to_string();
    let encoded = percent_encode_header(&payload);
    if let Ok(hv) = HeaderValue::from_str(&encoded) {
        resp.headers_mut().insert("X-YunX-Toast", hv);
    }
}

fn toast_only(text: &str, kind: &str) -> Response {
    let mut resp = (StatusCode::OK, "").into_response();
    attach_toast(&mut resp, text, kind);
    resp
}

fn percent_encode_header(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

async fn safe_dir(state: &AppState, requested: &str) -> Result<String, String> {
    let requested = requested.to_string();
    let root = state.config.download_root.clone();
    let rt = state.runtime.clone();
    tokio::task::spawn_blocking(move || {
        let fallback = rt.default_save_dir();
        resolve_safe_save_dir(&requested, root.as_deref(), &fallback)
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()))
}

fn is_authed_or_token(state: &AppState, headers: &HeaderMap, token: Option<&str>) -> bool {
    if !state.auth.is_required() {
        return true;
    }
    if let Some(tok) = token
        && state.auth.is_valid_download_token(tok)
    {
        return true;
    }
    let cookie = headers.get(header::COOKIE).and_then(|v| v.to_str().ok());
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let tok_hdr = headers.get("x-yunx-token").and_then(|v| v.to_str().ok());
    state.auth.verify_cookie_or_header(cookie, auth, tok_hdr)
}

// ---- Static assets ----

/// #11：内嵌静态资源的内容指纹（FNV-1a 64 位 → 引号包裹的强 ETag）。
/// 资源为编译期内嵌、内容不可变，指纹即缓存键；二进制重编译后内容变则 ETag 变。
fn compute_asset_etag(body: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in body.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("\"yunx-{h:016x}\"")
}

/// #11：内嵌静态资源强缓存响应——`Cache-Control: public, max-age=86400, immutable`
/// + ETag；请求带匹配的 If-None-Match（或 `*`）时直接回 304 空体，免重复传输。
fn serve_cached_asset(
    body: &'static str,
    content_type: &'static str,
    etag_cell: &'static OnceLock<String>,
    headers: &HeaderMap,
) -> Response {
    let etag = etag_cell.get_or_init(|| compute_asset_etag(body));
    let matched = etag_matches(headers, etag);
    let mut resp = if matched {
        (StatusCode::NOT_MODIFIED, "").into_response()
    } else {
        (
            [(header::CONTENT_TYPE, content_type)],
            body,
        )
            .into_response()
    };
    let h = resp.headers_mut();
    if let Ok(hv) = HeaderValue::from_str(etag) {
        h.insert(header::ETAG, hv);
    }
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400, immutable"),
    );
    resp
}

/// If-None-Match 协商缓存匹配：支持 `*`、强校验精确匹配与 `W/` 弱校验前缀。
fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(',').any(|tag| {
                let t = tag.trim();
                t == "*" || t == etag || t.strip_prefix("W/") == Some(etag)
            })
        })
        .unwrap_or(false)
}

static ETAG_DAISYUI: OnceLock<String> = OnceLock::new();
static ETAG_APP_CSS: OnceLock<String> = OnceLock::new();
static ETAG_HTMX: OnceLock<String> = OnceLock::new();
static ETAG_ALPINE: OnceLock<String> = OnceLock::new();
static ETAG_APP_JS: OnceLock<String> = OnceLock::new();

async fn asset_daisyui(headers: HeaderMap) -> Response {
    serve_cached_asset(
        ASSET_DAISYUI,
        "text/css; charset=utf-8",
        &ETAG_DAISYUI,
        &headers,
    )
}
async fn asset_app_css(headers: HeaderMap) -> Response {
    serve_cached_asset(
        ASSET_APP_CSS,
        "text/css; charset=utf-8",
        &ETAG_APP_CSS,
        &headers,
    )
}
async fn asset_htmx(headers: HeaderMap) -> Response {
    serve_cached_asset(
        ASSET_HTMX,
        "application/javascript; charset=utf-8",
        &ETAG_HTMX,
        &headers,
    )
}
async fn asset_alpine(headers: HeaderMap) -> Response {
    serve_cached_asset(
        ASSET_ALPINE,
        "application/javascript; charset=utf-8",
        &ETAG_ALPINE,
        &headers,
    )
}
async fn asset_app_js(headers: HeaderMap) -> Response {
    serve_cached_asset(
        ASSET_APP_JS,
        "application/javascript; charset=utf-8",
        &ETAG_APP_JS,
        &headers,
    )
}

// ---- Health & Auth ----

async fn api_health(State(state): State<Arc<AppState>>) -> Response {
    Json(json!({
        "ok": true,
        "app": "yunx-web",
        "version": state.version,
        "authRequired": state.auth.is_required(),
    }))
    .into_response()
}

async fn login_page(State(state): State<Arc<AppState>>) -> Response {
    if !state.auth.is_required() {
        return Redirect::to("/").into_response();
    }
    let mut ctx = base_ctx(&state, "login");
    ctx.insert("error", &Option::<String>::None);
    render_html(&state, "login.html", &ctx)
}

#[derive(Deserialize)]
struct LoginForm {
    password: String,
}

async fn login_submit(State(state): State<Arc<AppState>>, Form(form): Form<LoginForm>) -> Response {
    if state.auth.verify_password(&form.password) {
        let mut resp = Redirect::to("/").into_response();
        let cookie = format!(
            "{SESSION_COOKIE_NAME}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age=604800",
            state.auth.session_cookie_value()
        );
        if let Ok(hv) = HeaderValue::from_str(&cookie) {
            resp.headers_mut().insert(header::SET_COOKIE, hv);
        }
        return resp;
    }
    let mut ctx = base_ctx(&state, "login");
    ctx.insert("error", "密码或 Token 错误");
    render_html(&state, "login.html", &ctx)
}

async fn logout_submit() -> Response {
    let mut resp = Redirect::to("/login").into_response();
    let cookie = format!("{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0");
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    resp
}

// ---- CLI Binary Downloads ----

#[derive(Deserialize)]
struct CliQuery {
    token: Option<String>,
}

async fn download_cli_default(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<CliQuery>,
) -> Response {
    if !is_authed_or_token(&state, &headers, q.token.as_deref()) {
        return (StatusCode::UNAUTHORIZED, "未授权下载 yunx-cli").into_response();
    }
    let cfg = state.config.clone();
    let entries = tokio::task::spawn_blocking(move || cfg.resolve_cli_downloads())
        .await
        .unwrap_or_default();
    let Some(first) = entries.first() else {
        return (
            StatusCode::NOT_FOUND,
            "服务端未找到 yunx-cli，请通过 --cli-bin 或 --cli-dir 指定",
        )
            .into_response();
    };
    stream_file_download(&first.path, &first.name, &headers).await
}

async fn download_cli_named(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Query(q): Query<CliQuery>,
) -> Response {
    if !is_authed_or_token(&state, &headers, q.token.as_deref()) {
        return (StatusCode::UNAUTHORIZED, "未授权下载 yunx-cli").into_response();
    }
    let cfg = state.config.clone();
    let entries = tokio::task::spawn_blocking(move || cfg.resolve_cli_downloads())
        .await
        .unwrap_or_default();
    let Some(ent) = entries.into_iter().find(|e| e.name == name) else {
        return (StatusCode::NOT_FOUND, "未找到指定的 yunx-cli 文件").into_response();
    };
    stream_file_download(&ent.path, &ent.name, &headers).await
}

/// 文件 ETag：由 (文件长度, mtime 秒) 派生的强校验值。元数据不变即可命中 304。
fn file_etag(len: u64, modified_secs: u64) -> String {
    format!("\"yunx-file-{len:x}-{modified_secs:x}\"")
}

/// 流式文件响应体：ReaderStream 读完后随 drop 清理临时文件（Windows 上句柄关闭后才可删除）。
struct CleanupStream {
    inner: Pin<Box<ReaderStream<tokio::fs::File>>>,
    cleanup: Option<std::path::PathBuf>,
}

impl Stream for CleanupStream {
    type Item = std::io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

impl Drop for CleanupStream {
    fn drop(&mut self) {
        if let Some(p) = self.cleanup.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// 异步流式文件下载：`tokio::fs::metadata` + `File` + 64 KiB 分块 ReaderStream，
/// 精确 Content-Length，ETag=(len, mtime_secs)，`Cache-Control: private, no-cache`；
/// If-None-Match 命中时只做元数据探测并回 304（不打开/读取文件内容）。
async fn stream_file_download(
    path: &std::path::Path,
    name: &str,
    headers: &HeaderMap,
) -> Response {
    stream_file_download_opts(path, name, headers, None).await
}

async fn stream_file_download_opts(
    path: &std::path::Path,
    name: &str,
    headers: &HeaderMap,
    cleanup: Option<std::path::PathBuf>,
) -> Response {
    let meta = match tokio::fs::metadata(path).await {
        Ok(m) => m,
        Err(e) => {
            if let Some(p) = cleanup {
                let _ = tokio::fs::remove_file(p).await;
            }
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("读取文件失败: {e}"),
            )
                .into_response();
        }
    };
    let len = meta.len();
    let modified_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let etag = file_etag(len, modified_secs);

    let mut resp = if etag_matches(headers, &etag) {
        // 命中协商缓存：零磁盘内容读取，直接 304 空体；临时文件在无句柄时立即清理
        if let Some(p) = cleanup {
            let _ = tokio::fs::remove_file(p).await;
        }
        (StatusCode::NOT_MODIFIED, Body::empty()).into_response()
    } else {
        let file = match tokio::fs::File::open(path).await {
            Ok(f) => f,
            Err(e) => {
                if let Some(p) = cleanup {
                    let _ = tokio::fs::remove_file(p).await;
                }
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("读取文件失败: {e}"),
                )
                    .into_response();
            }
        };
        let stream = ReaderStream::with_capacity(file, 64 * 1024);
        let body = match cleanup {
            Some(p) => Body::from_stream(CleanupStream {
                inner: Box::pin(stream),
                cleanup: Some(p),
            }),
            None => Body::from_stream(stream),
        };
        let mut r = Response::new(body);
        let h = r.headers_mut();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        if let Ok(hv) = HeaderValue::from_str(&len.to_string()) {
            h.insert(header::CONTENT_LENGTH, hv);
        }
        let disp = format!("attachment; filename=\"{name}\"");
        if let Ok(hv) = HeaderValue::from_str(&disp) {
            h.insert(header::CONTENT_DISPOSITION, hv);
        }
        r
    };

    let h = resp.headers_mut();
    if let Ok(hv) = HeaderValue::from_str(&etag) {
        h.insert(header::ETAG, hv);
    }
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    resp
}

// ---- Main Pages ----

#[derive(Deserialize)]
struct ResolvePageQuery {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    pwd: Option<String>,
}

async fn page_resolve(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ResolvePageQuery>,
) -> Response {
    let rt = state.runtime.clone();
    let history = tokio::task::spawn_blocking(move || rt.core.link_history_list().unwrap_or_default())
        .await
        .unwrap_or_default();
    let mut ctx = base_ctx(&state, "resolve");
    ctx.insert(
        "default_dir",
        &safe_dir(&state, "").await.unwrap_or_default(),
    );
    ctx.insert("history", &history);
    // 收藏夹「去解析」透传：GET /?q=<链接>&pwd=<提取码> 自动预填输入框
    ctx.insert("prefill_input", &query.q.unwrap_or_default());
    ctx.insert("prefill_pwd", &query.pwd.unwrap_or_default());
    render_html(&state, "resolve.html", &ctx)
}

#[derive(Deserialize)]
struct FilterQuery {
    filter: Option<String>,
    #[serde(default)]
    q: Option<String>,
}

async fn page_downloads(
    State(state): State<Arc<AppState>>,
    Query(q): Query<FilterQuery>,
) -> Response {
    let filter = q.filter.unwrap_or_else(|| "all".to_string());
    let search = q.q.unwrap_or_default();
    let mut ctx = build_downloads_ctx(&state, &filter, &search).await;
    ctx.insert(
        "default_dir",
        &safe_dir(&state, "").await.unwrap_or_default(),
    );
    render_html(&state, "downloads.html", &ctx)
}

async fn api_downloads_partial(
    State(state): State<Arc<AppState>>,
    Query(q): Query<FilterQuery>,
) -> Response {
    let filter = q.filter.unwrap_or_else(|| "all".to_string());
    let search = q.q.unwrap_or_default();
    let ctx = build_downloads_ctx(&state, &filter, &search).await;
    render_html(&state, "partials/downloads_panel.html", &ctx)
}

async fn build_downloads_ctx(state: &AppState, filter: &str, q: &str) -> TeraCtx {
    let rt = state.runtime.clone();
    let download_root = state.config.download_root.clone();
    let (cloud, normal, aria2, speed_limit_bytes, disk_free) =
        tokio::task::spawn_blocking(move || {
            let cloud = rt.core.download_list().map(|r| r.tasks).unwrap_or_default();
            let normal = rt.normal_dl.list().unwrap_or_default();
            let aria2 = rt.normal_dl.aria2_status();
            let speed_limit_bytes = rt
                .core
                .settings_list()
                .map(|s| s.download_speed_limit)
                .unwrap_or(0)
                .max(0);
            // 磁盘可用空间：下载根目录（jail）优先，否则默认保存目录，空则回退系统临时目录
            let probe_dir = match download_root {
                Some(root) => root,
                None => {
                    let d = rt.default_save_dir();
                    if d.trim().is_empty() {
                        std::env::temp_dir()
                    } else {
                        std::path::PathBuf::from(d.trim())
                    }
                }
            };
            let disk_free = yunx_host::disk_free_bytes(&probe_dir);
            (cloud, normal, aria2, speed_limit_bytes, disk_free)
        })
        .await
        .unwrap_or_default();

    let mut active_count = 0usize;
    let mut done_count = 0usize;
    let mut total_speed = 0i64;
    let mut rows: Vec<Value> = Vec::new();

    for c in cloud {
        let group = match c.status {
            0 | 1 => {
                active_count += 1;
                total_speed += c.speed.max(0);
                1
            }
            2 => 2,
            3 => {
                done_count += 1;
                3
            }
            _ => 4,
        };
        let label = if !c.status_text.is_empty() {
            c.status_text
        } else {
            match group {
                1 => "下载中",
                2 => "已暂停",
                3 => "已完成",
                _ => "失败",
            }
            .to_string()
        };
        let pct = if c.total > 0 {
            ((c.downloaded as f64 / c.total as f64) * 100.0).clamp(0.0, 100.0) as i32
        } else if group == 3 {
            100
        } else {
            0
        };
        rows.push(json!({
            "is_cloud": true,
            "id": c.task_id,
            "name": c.file_name,
            "path": c.save_path.clone().unwrap_or_default(),
            "source_tag": c.platform,
            "status_group": group,
            "status_label": label,
            "percent": pct,
            "downloaded_text": fmt_bytes(c.downloaded),
            "total_text": if c.total > 0 { fmt_bytes(c.total) } else { "—".to_string() },
            "speed_text": if c.speed > 0 { format!("{}/s", fmt_bytes(c.speed)) } else { "—".to_string() },
            "error": c.error.unwrap_or_default(),
        }));
    }

    for n in normal {
        let group = match n.status.as_str() {
            "active" | "pending" | "queued" => {
                active_count += 1;
                total_speed += n.speed.max(0);
                1
            }
            "paused" => 2,
            "done" | "completed" => {
                done_count += 1;
                3
            }
            _ => 4,
        };
        let label = match n.status.as_str() {
            "active" => "下载中",
            "pending" | "queued" => "等待中",
            "paused" => "已暂停",
            "done" | "completed" => "已完成",
            _ => "失败",
        };
        let pct = if n.size > 0 {
            ((n.downloaded as f64 / n.size as f64) * 100.0).clamp(0.0, 100.0) as i32
        } else if group == 3 {
            100
        } else {
            0
        };
        rows.push(json!({
            "is_cloud": false,
            "id": n.id,
            "name": if n.name.is_empty() { n.url.clone() } else { n.name.clone() },
            "path": n.save_path.clone(),
            "source_tag": n.engine,
            "status_group": group,
            "status_label": label,
            "percent": pct,
            "downloaded_text": fmt_bytes(n.downloaded),
            "total_text": if n.size > 0 { fmt_bytes(n.size) } else { "—".to_string() },
            "speed_text": if n.speed > 0 { format!("{}/s", fmt_bytes(n.speed)) } else { "—".to_string() },
            "error": n.err,
        }));
    }

    // 筛选标签真实计数（云盘 + 普通下载合并统计）
    let count_all = rows.len();
    let group_of = |r: &Value| r["status_group"].as_i64().unwrap_or(0);
    let count_active = rows.iter().filter(|r| matches!(group_of(r), 1 | 2)).count();
    let count_done = rows.iter().filter(|r| group_of(r) == 3).count();
    let count_failed = rows.iter().filter(|r| group_of(r) == 4).count();

    // 智能排序：下载中(1) → 暂停(2) → 失败(4) → 已完成(3)，同组内 ID 倒序
    sort_download_rows(&mut rows);

    // 任务名大小写不敏感模糊搜索（云盘 + 普通任务统一生效；与状态筛选为 AND 关系）
    let needle = q.trim().to_lowercase();
    let filtered: Vec<Value> = rows
        .into_iter()
        .filter(|r| {
            let g = r["status_group"].as_i64().unwrap_or(0);
            match filter {
                "active" => g == 1 || g == 2,
                "done" => g == 3,
                "failed" => g == 4,
                _ => true,
            }
        })
        .filter(|r| {
            needle.is_empty()
                || r["name"]
                    .as_str()
                    .map(|n| n.to_lowercase().contains(&needle))
                    .unwrap_or(false)
        })
        .collect();

    let mut ctx = base_ctx(state, "downloads");
    ctx.insert("filter", filter);
    ctx.insert("q", q.trim());
    ctx.insert("rows", &filtered);
    ctx.insert("active_count", &active_count);
    ctx.insert("done_count", &done_count);
    ctx.insert("count_all", &count_all);
    ctx.insert("count_active", &count_active);
    ctx.insert("count_done", &count_done);
    ctx.insert("count_failed", &count_failed);
    ctx.insert("fail_count", &count_failed);
    ctx.insert(
        "total_speed_text",
        &if total_speed > 0 {
            format!("{}/s", fmt_bytes(total_speed))
        } else {
            "0 B/s".to_string()
        },
    );
    ctx.insert("aria2", &aria2);
    // #6-web 快捷限速：当前限速状态 + 预设档位高亮 + 自定义值提示
    ctx.insert("speed_limit_bytes", &speed_limit_bytes);
    ctx.insert("speed_limit_mb_text", &speed_limit_mb_text(speed_limit_bytes));
    ctx.insert("speed_limit_presets", &speed_limit_presets(speed_limit_bytes));
    ctx.insert(
        "speed_limit_is_custom",
        &speed_limit_is_custom(speed_limit_bytes),
    );
    // #8-web 磁盘可用空间徽章：<5GiB 高亮告警
    ctx.insert("disk_free_text", &fmt_disk_free(disk_free));
    ctx.insert("disk_free_low", &disk_free_is_low(disk_free));
    ctx
}

/// 快捷限速预设档位（MB/s；0 = 不限速）。
const SPEED_PRESET_MBS: &[i64] = &[0, 2, 5, 10];

fn speed_limit_is_custom(limit_bytes: i64) -> bool {
    limit_bytes > 0
        && !SPEED_PRESET_MBS
            .iter()
            .any(|mb| mb * 1024 * 1024 == limit_bytes)
}

/// 预设档位视图：`{mb, label, active}`；字节完全相等时高亮当前档位（0 档对应不限速）。
fn speed_limit_presets(limit_bytes: i64) -> Vec<Value> {
    SPEED_PRESET_MBS
        .iter()
        .map(|mb| {
            let active = if *mb == 0 {
                limit_bytes <= 0
            } else {
                limit_bytes == mb * 1024 * 1024
            };
            json!({
                "mb": mb,
                "label": if *mb == 0 { "不限".to_string() } else { format!("{mb} MB/s") },
                "active": active,
            })
        })
        .collect()
}

/// 磁盘可用空间展示文本（None → 未知态；GB/MB/KB 自动换算）。
pub(crate) fn fmt_disk_free(bytes: Option<u64>) -> String {
    match bytes {
        Some(n) => format!("磁盘可用 {}", fmt_free_size(n)),
        None => "磁盘可用空间未知".to_string(),
    }
}

fn fmt_free_size(n: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if n as f64 >= GIB {
        format!("{:.1} GB", n as f64 / GIB)
    } else if n as f64 >= MIB {
        format!("{:.1} MB", n as f64 / MIB)
    } else if n >= 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{n} B")
    }
}

/// 磁盘可用空间是否低于 5 GiB 警戒线（None 不告警）。
pub(crate) fn disk_free_is_low(bytes: Option<u64>) -> bool {
    const LOW_THRESHOLD: u64 = 5 * 1024 * 1024 * 1024;
    matches!(bytes, Some(n) if n < LOW_THRESHOLD)
}

/// 列表排序权重：下载中(1) → 暂停(2) → 失败(4) → 已完成(3)，让失败任务排在完成之前便于处置。
fn group_sort_rank(group: i64) -> i64 {
    match group {
        1 => 0,
        2 => 1,
        4 => 2,
        _ => 3,
    }
}

/// 云盘任务与普通下载任务统一混排：按 [`group_sort_rank`] 分组，同组内 ID 倒序（新任务在前）。
fn sort_download_rows(rows: &mut [Value]) {
    rows.sort_by_key(|r| {
        let group = r["status_group"].as_i64().unwrap_or(0);
        let id = r["id"].as_i64().unwrap_or(0);
        (group_sort_rank(group), std::cmp::Reverse(id))
    });
}

async fn page_drive(State(state): State<Arc<AppState>>) -> Response {
    let rt = state.runtime.clone();
    let accounts = tokio::task::spawn_blocking(move || rt.core.accounts_list().unwrap_or_default())
        .await
        .unwrap_or_default();
    let platforms: Vec<Value> = CLOUD_PLATFORMS
        .iter()
        .map(|(k, n, _)| {
            let logged = accounts.iter().any(|a| a.platform.eq_ignore_ascii_case(k));
            let short = match *k {
                "quark" => "夸克",
                "uc" => "UC",
                "xunlei" => "迅雷",
                "baidu" => "百度",
                "c139" => "139",
                "pan123" => "123",
                "pan115" => "115",
                "guangya" => "光鸭",
                "ilanzou" => "优享",
                _ => "蓝奏",
            };
            json!({ "key": k, "name": n, "short": short, "logged": logged })
        })
        .collect();
    let mut ctx = base_ctx(&state, "drive");
    ctx.insert("platforms", &platforms);
    ctx.insert("active_platform", "quark");
    render_html(&state, "drive.html", &ctx)
}

#[derive(Deserialize)]
struct VideoPageQuery {
    #[serde(default)]
    url: Option<String>,
}

async fn page_video(
    State(state): State<Arc<AppState>>,
    Query(query): Query<VideoPageQuery>,
) -> Response {
    let mut ctx = base_ctx(&state, "video");
    ctx.insert("prefill_url", &query.url.unwrap_or_default());
    render_html(&state, "video.html", &ctx)
}

async fn page_accounts(State(state): State<Arc<AppState>>) -> Response {
    let mut ctx = build_accounts_ctx(&state).await;
    let cdp_cloud: Vec<Value> = CLOUD_PLATFORMS
        .iter()
        .filter(|(_, _, cdp)| *cdp)
        .map(|(k, n, _)| json!({ "key": k, "name": n }))
        .collect();
    let cdp_video: Vec<Value> = VIDEO_CDP_PLATFORMS
        .iter()
        .map(|(k, n)| json!({ "key": k, "name": n }))
        .collect();
    ctx.insert("cdp_cloud_platforms", &cdp_cloud);
    ctx.insert("cdp_video_platforms", &cdp_video);
    let cfg = state.config.clone();
    let cli_downloads = tokio::task::spawn_blocking(move || cfg.resolve_cli_downloads())
        .await
        .unwrap_or_default();
    ctx.insert("cli_downloads", &cli_downloads);
    render_html(&state, "accounts.html", &ctx)
}

async fn build_accounts_ctx(state: &AppState) -> TeraCtx {
    let rt = state.runtime.clone();
    let (cloud, video) = tokio::task::spawn_blocking(move || {
        let c = rt.core.accounts_list().unwrap_or_default();
        let v = rt.core.video_accounts_list().unwrap_or_default();
        (c, v)
    })
    .await
    .unwrap_or_default();
    let mut ctx = base_ctx(state, "accounts");
    ctx.insert("cloud_accounts", &cloud);
    ctx.insert("video_accounts", &video);
    ctx
}

async fn api_accounts_list_partial(State(state): State<Arc<AppState>>) -> Response {
    let ctx = build_accounts_ctx(&state).await;
    render_html(&state, "partials/accounts_list.html", &ctx)
}

async fn page_settings(State(state): State<Arc<AppState>>) -> Response {
    let rt = state.runtime.clone();
    let (
        settings,
        plugins,
        aria2_ok,
        aria2_val,
        ffmpeg_ok,
        ffmpeg_val,
        ffplay_ok,
        ffplay_val,
        browser_ok,
        browser_val,
    ) = tokio::task::spawn_blocking(move || {
            let s = rt.core.settings_list().unwrap_or_default();
            let (p, _) = rt.plugins.lock().unwrap_or_else(|e| e.into_inner()).list();

            let aria2 = rt.normal_dl.aria2_status();
            let aria2_ok = aria2.found && !aria2.bin_path.is_empty();
            let aria2_custom = rt.core.kv_get("settings.aria2Path").unwrap_or_default();
            let aria2_val = if !aria2_custom.trim().is_empty() {
                aria2_custom.trim().to_string()
            } else {
                aria2.bin_path
            };

            let hs = yunx_host::host_status(&rt.core);
            let ffmpeg_det = hs
                .get("ffmpegDetected")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let ffmpeg_ok = !ffmpeg_det.is_empty();
            let ffmpeg_custom = rt.core.kv_get("settings.ffmpegPath").unwrap_or_default();
            let ffmpeg_val = if !ffmpeg_custom.trim().is_empty() {
                ffmpeg_custom.trim().to_string()
            } else {
                ffmpeg_det
            };

            let ffplay_det = hs
                .get("ffplayDetected")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let ffplay_ok = !ffplay_det.is_empty();
            let ffplay_custom = rt.core.kv_get("settings.ffplayPath").unwrap_or_default();
            let ffplay_val = if !ffplay_custom.trim().is_empty() {
                ffplay_custom.trim().to_string()
            } else {
                ffplay_det
            };

            let bp = rt.core.kv_get("settings.browserPath").unwrap_or_default();
            let browser_det = yunx_cdp::find_chromium(if bp.trim().is_empty() {
                None
            } else {
                Some(bp.trim())
            })
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
            let browser_ok = !browser_det.is_empty();
            let browser_val = if !bp.trim().is_empty() {
                bp.trim().to_string()
            } else {
                browser_det
            };

            (
                s,
                p,
                aria2_ok,
                aria2_val,
                ffmpeg_ok,
                ffmpeg_val,
                ffplay_ok,
                ffplay_val,
                browser_ok,
                browser_val,
            )
        })
        .await
        .unwrap_or_default();

    let mut ctx = base_ctx(&state, "settings");
    ctx.insert("settings", &settings);
    ctx.insert(
        "speed_limit_mb",
        &speed_limit_mb_text(settings.download_speed_limit),
    );
    ctx.insert(
        "download_dir",
        &safe_dir(&state, "").await.unwrap_or_default(),
    );
    ctx.insert("plugins", &plugins);
    ctx.insert("aria2_ok", &aria2_ok);
    ctx.insert("aria2_path_val", &aria2_val);
    ctx.insert("ffmpeg_ok", &ffmpeg_ok);
    ctx.insert("ffmpeg_path_val", &ffmpeg_val);
    ctx.insert("ffplay_ok", &ffplay_ok);
    ctx.insert("ffplay_path_val", &ffplay_val);
    ctx.insert("browser_ok", &browser_ok);
    ctx.insert("browser_path_val", &browser_val);
    insert_bookmarks_ctx(&mut ctx, &state, "", "").await;
    render_html(&state, "settings.html", &ctx)
}

// ---- Directory picker API ----

#[derive(Deserialize)]
struct DirQuery {
    target: String,
    path: Option<String>,
}

async fn api_dirs(State(state): State<Arc<AppState>>, Query(q): Query<DirQuery>) -> Response {
    let req = q.path.unwrap_or_default();
    let root = state.config.download_root.clone();
    let rt = state.runtime.clone();
    let (listed, fallback) = tokio::task::spawn_blocking(move || {
        let fallback = rt.default_save_dir();
        let res = list_subdirs(&req, root.as_deref(), &fallback);
        (res, fallback)
    })
    .await
    .unwrap_or_else(|e| (Err(e.to_string()), String::new()));
    let mut ctx = TeraCtx::new();
    ctx.insert("target", &q.target);
    match listed {
        Ok((current, parent, entries)) => {
            ctx.insert("current", &current);
            ctx.insert("parent", &parent);
            ctx.insert("entries", &entries);
            ctx.insert("error", &Option::<String>::None);
        }
        Err(e) => {
            ctx.insert("current", &fallback);
            ctx.insert("parent", &Option::<String>::None);
            ctx.insert("entries", &Vec::<Value>::new());
            ctx.insert("error", &e);
        }
    }
    render_html(&state, "partials/dir_picker.html", &ctx)
}

// ---- Resolve API ----

#[derive(Deserialize)]
struct ResolveForm {
    input: String,
    #[serde(default)]
    pwd: String,
    #[serde(default)]
    save_dir: String,
}

async fn api_resolve(State(state): State<Arc<AppState>>, Form(form): Form<ResolveForm>) -> Response {
    let mut raw = form.input.trim().to_string();
    let mut ctx = TeraCtx::new();
    if raw.is_empty() {
        ctx.insert("error", "请输入链接");
        return render_html(&state, "partials/resolve_result.html", &ctx);
    }
    let save_dir = match safe_dir(&state, &form.save_dir).await {
        Ok(d) => d,
        Err(e) => {
            ctx.insert("error", &e);
            return render_html(&state, "partials/resolve_result.html", &ctx);
        }
    };
    ctx.insert("save_dir", &save_dir);
    ctx.insert("raw_url", &raw);
    ctx.insert("pwd", &form.pwd);

    let mut was_private = false;
    match yunx_downloadd::decode_private_link(&raw) {
        Ok(Some(unwrapped)) => {
            raw = unwrapped;
            was_private = true;
        }
        Ok(None) => {}
        Err(e) => {
            ctx.insert("error", &e);
            return render_html(&state, "partials/resolve_result.html", &ctx);
        }
    }
    let lower = raw.to_ascii_lowercase();

    if [
        "bilibili.com", "b23.tv", "douyin.com", "xiaohongshu.com", "xhslink.com", "weibo.com",
        "kuaishou.com", "acfun.cn", "pixiv.net",
    ]
    .iter()
    .any(|d| lower.contains(d))
    {
        ctx.insert("error", &Option::<String>::None);
        ctx.insert("kind", "video_redirect");
        return render_html(&state, "partials/resolve_result.html", &ctx);
    }

    if lower.starts_with("magnet:?") {
        let nd = state.runtime.normal_dl.clone();
        let r = raw.clone();
        let res = tokio::task::spawn_blocking(move || nd.magnet_resolve(&r))
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        return match res {
            Ok(info) => {
                let files: Vec<Value> = info
                    .files
                    .iter()
                    .map(|f| json!({ "index": f.index, "path": f.path, "size_text": fmt_bytes(f.length) }))
                    .collect();
                if let Ok(mut g) = state.last_magnet.lock() {
                    *g = Some(info.clone());
                }
                ctx.insert("error", &Option::<String>::None);
                ctx.insert("kind", "magnet");
                ctx.insert("magnet", &json!({ "resolveId": info.resolve_id, "name": info.name, "files": files }));
                render_html(&state, "partials/resolve_result.html", &ctx)
            }
            Err(e) => {
                ctx.insert("error", &format!("磁力解析失败: {e}"));
                render_html(&state, "partials/resolve_result.html", &ctx)
            }
        };
    }

    let is_direct = lower.starts_with("ed2k://")
        || lower.starts_with("ftp://")
        || lower.starts_with("ftps://")
        || lower.starts_with("sftp://")
        || lower.ends_with(".torrent")
        || lower.ends_with(".metalink")
        || lower.ends_with(".meta4");
    let is_cloud_share = [
        "pan.quark.cn", "drive.uc.cn", "pan.baidu.com", "yun.139.com", "123pan", "115.com",
        "guangyapan", "ilanzou", "lanzou", "pan.xunlei.com",
    ]
    .iter()
    .any(|d| lower.contains(d));
    if is_direct
        || (was_private
            && !is_cloud_share
            && (lower.starts_with("http://") || lower.starts_with("https://")))
    {
        let nd = state.runtime.normal_dl.clone();
        let d = save_dir.clone();
        let r = raw.clone();
        let res = tokio::task::spawn_blocking(move || {
            nd.submit_opts(
                &r,
                &d,
                yunx_downloadd::SubmitOpts {
                    if_exists: IfExists::Rename,
                },
            )
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        return match res {
            Ok(sr) => {
                ctx.insert("error", &Option::<String>::None);
                ctx.insert("kind", "message");
                ctx.insert("message", &format!("已提交下载任务：{}", sr.name));
                render_html_toast(&state, "partials/resolve_result.html", &ctx, "已加入下载队列", "success")
            }
            Err(e) => {
                ctx.insert("error", &e);
                render_html(&state, "partials/resolve_result.html", &ctx)
            }
        };
    }

    if lower.contains("github.com/") {
        let core = state.runtime.core.clone();
        let r = raw.clone();
        let res = tokio::task::spawn_blocking(move || core.github_resolve(&r).map_err(|e| e.to_string()))
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        return match res {
            Ok(gh) if gh.ok => {
                let assets: Vec<Value> = gh
                    .assets
                    .iter()
                    .map(|a| json!({ "name": a.name, "url": a.url, "size_text": fmt_bytes(a.size) }))
                    .collect();
                ctx.insert("error", &Option::<String>::None);
                ctx.insert("kind", "github");
                ctx.insert("github", &json!({ "repo": gh.repo, "tag": gh.tag, "assets": assets }));
                render_html(&state, "partials/resolve_result.html", &ctx)
            }
            Ok(gh) => {
                ctx.insert("error", &gh.error.unwrap_or_else(|| "GitHub 解析失败".into()));
                render_html(&state, "partials/resolve_result.html", &ctx)
            }
            Err(e) => {
                ctx.insert("error", &e);
                render_html(&state, "partials/resolve_result.html", &ctx)
            }
        };
    }

    // Plugin match
    let matched_plugin = {
        let pm = state.runtime.plugins.lock().unwrap_or_else(|e| e.into_inner());
        let (list, _) = pm.list();
        list.into_iter()
            .find(|p| p.enabled && p.matches.iter().any(|m| yunx_pluginsys::glob_match(m, &raw)))
    };
    if let Some(p) = matched_plugin {
        let pm = state.runtime.plugins.clone();
        let r = raw.clone();
        let pid = p.id.clone();
        let pname = p.name.clone();
        let res = tokio::task::spawn_blocking(move || {
            pm.lock().unwrap_or_else(|e| e.into_inner()).parse(&pid, &r)
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        return match res {
            Ok(pr) if pr.ok => {
                ctx.insert("error", &Option::<String>::None);
                ctx.insert("kind", "plugin");
                ctx.insert("plugin_name", &pname);
                ctx.insert("plugin", &pr);
                render_html(&state, "partials/resolve_result.html", &ctx)
            }
            Ok(pr) => {
                ctx.insert("error", &pr.error);
                render_html(&state, "partials/resolve_result.html", &ctx)
            }
            Err(e) => {
                ctx.insert("error", &e);
                render_html(&state, "partials/resolve_result.html", &ctx)
            }
        };
    }

    // Default: cloud share resolve
    let core = state.runtime.core.clone();
    let r = raw.clone();
    let pwd = form.pwd.clone();
    let res = tokio::task::spawn_blocking(move || core.share_resolve(&r, &pwd).map_err(|e| e.to_string()))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(detail) if detail.ok => {
            let files_val = share_files_json(&detail.files);
            if let Ok(mut g) = state.share_cache.lock() {
                g.detail = Some(detail.clone());
                g.files = detail.files.clone();
                g.crumbs.clear();
                g.raw_url = raw.clone();
                g.pwd = form.pwd.clone();
                g.save_dir = save_dir.clone();
            }
            ctx.insert("error", &Option::<String>::None);
            ctx.insert("kind", "share");
            ctx.insert("detail", &detail);
            ctx.insert("files", &files_val);
            ctx.insert("crumbs", &Vec::<(String, String)>::new());
            render_html(&state, "partials/resolve_result.html", &ctx)
        }
        Ok(detail) => {
            ctx.insert("error", &detail.error.unwrap_or_else(|| "分享解析失败".into()));
            render_html(&state, "partials/resolve_result.html", &ctx)
        }
        Err(e) => {
            ctx.insert("error", &e);
            render_html(&state, "partials/resolve_result.html", &ctx)
        }
    }
}

fn share_files_json(files: &[yunx_core::ShareFile]) -> Vec<Value> {
    files
        .iter()
        .map(|f| {
            // 修改时间统一年月日时分秒（毫秒/秒时间戳、ISO 均归一），空值渲染「—」
            let mtime = yunx_core::cloud::normalize_modify_time(&f.modify_time);
            json!({
                "fid": f.fid,
                "fname": f.fname,
                "fsize": f.fsize,
                "isdir": f.isdir,
                "fidToken": f.fid_token,
                "size_text": fmt_bytes(f.fsize),
                "modify_time_text": if mtime.is_empty() { "—".to_string() } else { mtime.clone() },
                "modify_time_sort": mtime,
            })
        })
        .collect()
}

async fn api_history_clear(State(state): State<Arc<AppState>>) -> Response {
    let core = state.runtime.core.clone();
    let _ = tokio::task::spawn_blocking(move || core.link_history_clear()).await;
    let mut ctx = TeraCtx::new();
    ctx.insert("error", &Option::<String>::None);
    ctx.insert("kind", "history");
    render_html_toast(&state, "partials/resolve_result.html", &ctx, "历史已清空", "info")
}

// ---- Bookmarks ----

#[derive(Deserialize)]
struct BookmarkForm {
    link: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    platform: String,
    #[serde(default)]
    pwd: String,
    #[serde(default)]
    category: String,
}

/// 兼容既有 resolve_result.html 的 `hx-post="/api/bookmarks/add" hx-swap="none"`：
/// 只回 toast 头（空体），不改变调用方契约。
async fn api_bookmark_add(
    State(state): State<Arc<AppState>>,
    Form(form): Form<BookmarkForm>,
) -> Response {
    let has_category = !form.category.trim().is_empty();
    let category = if has_category {
        form.category.trim().to_string()
    } else {
        "分享".to_string()
    };
    let core = state.runtime.core.clone();
    let res = tokio::task::spawn_blocking(move || {
        core.bookmark_add(&form.link, &form.title, &form.platform, &form.pwd, &category)
    })
    .await;
    match res {
        Ok(Ok(v)) if json_ok(&v) => toast_only("已加入收藏夹", "success"),
        _ => toast_only("收藏失败", "error"),
    }
}

/// 收藏分类胶囊：去重并按首次出现顺序排列，前置「全部」。
fn bookmark_categories(all: &[yunx_core::BookmarkItem], active_cat: &str) -> Vec<Value> {
    let mut names: Vec<String> = Vec::new();
    for b in all {
        let c = b.category.trim();
        if !c.is_empty() && !names.iter().any(|n| n == c) {
            names.push(c.to_string());
        }
    }
    let mut out = vec![json!({
        "name": "",
        "label": "全部",
        "count": all.len(),
        "active": active_cat.is_empty(),
    })];
    for name in names {
        let count = all.iter().filter(|b| b.category.trim() == name).count();
        out.push(json!({
            "name": name,
            "label": name,
            "count": count,
            "active": active_cat == name,
        }));
    }
    out
}

/// 收藏筛选纯函数：分类精确匹配 + 关键词大小写不敏感匹配标题/链接/平台/分类。
fn filter_bookmarks(
    all: &[yunx_core::BookmarkItem],
    q: &str,
    cat: &str,
) -> Vec<yunx_core::BookmarkItem> {
    let needle = q.trim().to_lowercase();
    let cat_trim = cat.trim();
    all.iter()
        .filter(|b| cat_trim.is_empty() || b.category.trim() == cat_trim)
        .filter(|b| {
            needle.is_empty()
                || [
                    b.title.as_str(),
                    b.link.as_str(),
                    b.platform.as_str(),
                    b.category.as_str(),
                ]
                .iter()
                .any(|s| s.to_lowercase().contains(&needle))
        })
        .cloned()
        .collect()
}

async fn insert_bookmarks_ctx(ctx: &mut TeraCtx, state: &AppState, q: &str, cat: &str) {
    let rt = state.runtime.clone();
    let all = tokio::task::spawn_blocking(move || rt.core.bookmark_list().unwrap_or_default())
        .await
        .unwrap_or_default();
    let filtered = filter_bookmarks(&all, q, cat);
    ctx.insert("bookmarks", &filtered);
    ctx.insert("bookmarks_total", &all.len());
    ctx.insert("bookmarks_filtered_count", &filtered.len());
    ctx.insert("bookmark_cats", &bookmark_categories(&all, cat.trim()));
    ctx.insert("bookmark_q", q.trim());
    ctx.insert("bookmark_cat", cat.trim());
}

async fn build_bookmarks_ctx(state: &AppState, q: &str, cat: &str) -> TeraCtx {
    let mut ctx = TeraCtx::new();
    insert_bookmarks_ctx(&mut ctx, state, q, cat).await;
    ctx
}

#[derive(Deserialize)]
struct BookmarkQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    cat: String,
}

async fn api_bookmarks_partial(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BookmarkQuery>,
) -> Response {
    let ctx = build_bookmarks_ctx(&state, &query.q, &query.cat).await;
    render_html(&state, "partials/bookmarks_list.html", &ctx)
}

#[derive(Deserialize)]
struct BookmarkCreateForm {
    link: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    pwd: String,
    #[serde(default)]
    category: String,
}

async fn api_bookmarks_create(
    State(state): State<Arc<AppState>>,
    Form(form): Form<BookmarkCreateForm>,
) -> Response {
    let link = form.link.trim().to_string();
    if link.is_empty() {
        let ctx = build_bookmarks_ctx(&state, "", "").await;
        return render_html_toast(
            &state,
            "partials/bookmarks_list.html",
            &ctx,
            "请填写收藏链接",
            "error",
        );
    }
    let title = form.title.trim().to_string();
    let parsed = yunx_core::share_link::parse_share(&link);
    let platform = parsed
        .as_ref()
        .map(|p| p.platform.id().to_string())
        .unwrap_or_default();
    // 提取码留空时尝试从分享链接文本中自动识别
    let mut pwd = form.pwd.trim().to_string();
    if pwd.is_empty()
        && let Some(p) = parsed.as_ref()
        && let Some(found) = p.pwd.clone()
    {
        pwd = found;
    }
    let category = form.category.trim().to_string();
    let category = if category.is_empty() {
        "分享".to_string()
    } else {
        category
    };
    let cat_for_call = category.clone();
    let core = state.runtime.core.clone();
    let res = tokio::task::spawn_blocking(move || {
        core.bookmark_add(&link, &title, &platform, &pwd, &cat_for_call)
    })
    .await;
    let ctx = build_bookmarks_ctx(&state, "", "").await;
    match res {
        Ok(Ok(v)) if json_ok(&v) => render_html_toast(
            &state,
            "partials/bookmarks_list.html",
            &ctx,
            &format!("已收藏到「{category}」"),
            "success",
        ),
        Ok(Ok(v)) => render_html_toast(
            &state,
            "partials/bookmarks_list.html",
            &ctx,
            &json_error(&v),
            "error",
        ),
        _ => render_html_toast(
            &state,
            "partials/bookmarks_list.html",
            &ctx,
            "收藏失败",
            "error",
        ),
    }
}

#[derive(Deserialize)]
struct BookmarkCategoryForm {
    #[serde(default)]
    id: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    q: String,
    #[serde(default)]
    cat: String,
}

/// 行内修改收藏分类：直接走核心原地 UPDATE（保持条目 id 与 createTime 排序不变）。
async fn api_bookmarks_category(
    State(state): State<Arc<AppState>>,
    Form(form): Form<BookmarkCategoryForm>,
) -> Response {
    let id: i64 = form.id.trim().parse().unwrap_or(0);
    let new_cat = form.category.trim().to_string();
    if id <= 0 || new_cat.is_empty() {
        let ctx = build_bookmarks_ctx(&state, &form.q, &form.cat).await;
        return render_html_toast(
            &state,
            "partials/bookmarks_list.html",
            &ctx,
            "参数无效：缺少收藏 ID 或分类名",
            "error",
        );
    }
    let core = state.runtime.core.clone();
    let target_cat = new_cat.clone();
    let res = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let v = core
            .bookmark_update_category(id, &target_cat)
            .map_err(|e| e.to_string())?;
        if json_ok(&v) {
            Ok(())
        } else {
            Err(json_error(&v))
        }
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    let ctx = build_bookmarks_ctx(&state, &form.q, &form.cat).await;
    match res {
        Ok(()) => render_html_toast(
            &state,
            "partials/bookmarks_list.html",
            &ctx,
            &format!("已移动到「{new_cat}」"),
            "success",
        ),
        Err(e) => render_html_toast(
            &state,
            "partials/bookmarks_list.html",
            &ctx,
            &e,
            "error",
        ),
    }
}

#[derive(Deserialize)]
struct BookmarkDeleteForm {
    #[serde(default)]
    id: String,
    #[serde(default)]
    q: String,
    #[serde(default)]
    cat: String,
}

async fn api_bookmarks_delete(
    State(state): State<Arc<AppState>>,
    Form(form): Form<BookmarkDeleteForm>,
) -> Response {
    let id: i64 = form.id.trim().parse().unwrap_or(0);
    if id <= 0 {
        let ctx = build_bookmarks_ctx(&state, &form.q, &form.cat).await;
        return render_html_toast(
            &state,
            "partials/bookmarks_list.html",
            &ctx,
            "参数无效：缺少收藏 ID",
            "error",
        );
    }
    let core = state.runtime.core.clone();
    let res = tokio::task::spawn_blocking(move || core.bookmark_delete(id)).await;
    let ctx = build_bookmarks_ctx(&state, &form.q, &form.cat).await;
    match res {
        Ok(Ok(v)) if json_ok(&v) => render_html_toast(
            &state,
            "partials/bookmarks_list.html",
            &ctx,
            "已删除收藏条目",
            "info",
        ),
        Ok(Ok(v)) => render_html_toast(
            &state,
            "partials/bookmarks_list.html",
            &ctx,
            &json_error(&v),
            "error",
        ),
        _ => render_html_toast(
            &state,
            "partials/bookmarks_list.html",
            &ctx,
            "删除失败",
            "error",
        ),
    }
}

#[derive(Deserialize)]
struct ShareOpenForm {
    fid: String,
    name: String,
}

async fn api_share_open(
    State(state): State<Arc<AppState>>,
    Form(form): Form<ShareOpenForm>,
) -> Response {
    // 防目录自引用无限循环（#115）：点击当前目录自身直接返回缓存视图不压栈
    let self_ref = {
        let g = state.share_cache.lock().unwrap_or_else(|e| e.into_inner());
        let current_dir_fid = g
            .crumbs
            .last()
            .map(|(fid, _)| fid.as_str())
            .or_else(|| g.detail.as_ref().map(|d| d.dir_fid.as_str()))
            .unwrap_or("0");
        if form.fid == current_dir_fid {
            Some((
                g.detail.clone(),
                g.files.clone(),
                g.crumbs.clone(),
                g.raw_url.clone(),
                g.pwd.clone(),
                g.save_dir.clone(),
            ))
        } else {
            None
        }
    };
    if let Some((detail, files, crumbs, raw_url, pwd, cached_dir)) = self_ref {
        let save_dir = if cached_dir.is_empty() {
            safe_dir(&state, "").await.unwrap_or_default()
        } else {
            cached_dir
        };
        let mut ctx = TeraCtx::new();
        ctx.insert("error", &Option::<String>::None);
        ctx.insert("kind", "share");
        ctx.insert("detail", &detail);
        ctx.insert("files", &share_files_json(&files));
        ctx.insert("crumbs", &crumbs);
        ctx.insert("save_dir", &save_dir);
        ctx.insert("raw_url", &raw_url);
        ctx.insert("pwd", &pwd);
        return render_html(&state, "partials/resolve_result.html", &ctx);
    }
    let core = state.runtime.core.clone();
    let fid = form.fid.clone();
    let res = tokio::task::spawn_blocking(move || core.share_list(&fid).map_err(|e| e.to_string()))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    let mut ctx = TeraCtx::new();
    match res {
        Ok(files) => {
            let (detail, crumbs, raw_url, pwd, cached_dir) = {
                let mut g = state.share_cache.lock().unwrap_or_else(|e| e.into_inner());
                g.files = files.clone();
                g.crumbs.push((form.fid, form.name));
                (
                    g.detail.clone(),
                    g.crumbs.clone(),
                    g.raw_url.clone(),
                    g.pwd.clone(),
                    g.save_dir.clone(),
                )
            };
            let save_dir = if cached_dir.is_empty() {
                safe_dir(&state, "").await.unwrap_or_default()
            } else {
                cached_dir
            };
            ctx.insert("error", &Option::<String>::None);
            ctx.insert("kind", "share");
            ctx.insert("detail", &detail);
            ctx.insert("files", &share_files_json(&files));
            ctx.insert("crumbs", &crumbs);
            ctx.insert("save_dir", &save_dir);
            ctx.insert("raw_url", &raw_url);
            ctx.insert("pwd", &pwd);
            render_html(&state, "partials/resolve_result.html", &ctx)
        }
        Err(e) => {
            ctx.insert("error", &e);
            render_html(&state, "partials/resolve_result.html", &ctx)
        }
    }
}

#[derive(Deserialize)]
struct ShareNavForm {
    depth: usize,
}

async fn api_share_nav(
    State(state): State<Arc<AppState>>,
    Form(form): Form<ShareNavForm>,
) -> Response {
    let (target_fid, detail, crumbs, raw_url, pwd, cached_dir) = {
        let mut g = state.share_cache.lock().unwrap_or_else(|e| e.into_inner());
        if form.depth == 0 {
            g.crumbs.clear();
            let root = g
                .detail
                .as_ref()
                .map(|d| d.dir_fid.clone())
                .unwrap_or_else(|| "0".to_string());
            (
                root,
                g.detail.clone(),
                g.crumbs.clone(),
                g.raw_url.clone(),
                g.pwd.clone(),
                g.save_dir.clone(),
            )
        } else {
            g.crumbs.truncate(form.depth);
            let fid = g
                .crumbs
                .last()
                .map(|(id, _)| id.clone())
                .unwrap_or_else(|| "0".to_string());
            (
                fid,
                g.detail.clone(),
                g.crumbs.clone(),
                g.raw_url.clone(),
                g.pwd.clone(),
                g.save_dir.clone(),
            )
        }
    };
    let core = state.runtime.core.clone();
    let res = tokio::task::spawn_blocking(move || core.share_list(&target_fid).map_err(|e| e.to_string()))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    let mut ctx = TeraCtx::new();
    match res {
        Ok(files) => {
            if let Ok(mut g) = state.share_cache.lock() {
                g.files = files.clone();
            }
            let save_dir = if cached_dir.is_empty() {
                safe_dir(&state, "").await.unwrap_or_default()
            } else {
                cached_dir
            };
            ctx.insert("error", &Option::<String>::None);
            ctx.insert("kind", "share");
            ctx.insert("detail", &detail);
            ctx.insert("files", &share_files_json(&files));
            ctx.insert("crumbs", &crumbs);
            ctx.insert("save_dir", &save_dir);
            ctx.insert("raw_url", &raw_url);
            ctx.insert("pwd", &pwd);
            render_html(&state, "partials/resolve_result.html", &ctx)
        }
        Err(e) => {
            ctx.insert("error", &e);
            render_html(&state, "partials/resolve_result.html", &ctx)
        }
    }
}

#[derive(Deserialize)]
struct ShareOneForm {
    idx: usize,
    #[serde(default)]
    save_dir: String,
}

async fn api_share_download_one(
    State(state): State<Arc<AppState>>,
    Form(form): Form<ShareOneForm>,
) -> Response {
    let dir = match safe_dir(&state, &form.save_dir).await {
        Ok(d) => d,
        Err(e) => return toast_only(&e, "error"),
    };
    let file_opt = state
        .share_cache
        .lock()
        .ok()
        .and_then(|g| g.files.get(form.idx).cloned());
    let Some(f) = file_opt else {
        return toast_only("未找到该文件，请重新解析", "error");
    };
    let core = state.runtime.core.clone();
    let fname = f.fname.clone();
    let res = tokio::task::spawn_blocking(move || core.share_download(&f, &dir)).await;
    match res {
        Ok(Ok(v)) if json_ok(&v) => toast_only(&format!("已加入下载：{fname}"), "success"),
        Ok(Ok(v)) => toast_only(&json_error(&v), "error"),
        _ => toast_only("提交下载失败", "error"),
    }
}

async fn api_share_download_batch(
    State(state): State<Arc<AppState>>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let mut save_dir = String::new();
    let mut indices = Vec::new();
    for (k, v) in pairs {
        if k == "save_dir" {
            save_dir = v;
        } else if k == "idx"
            && let Ok(i) = v.parse::<usize>()
        {
            indices.push(i);
        }
    }
    if indices.is_empty() {
        return toast_only("请先勾选要下载的项目", "warning");
    }
    let dir = match safe_dir(&state, &save_dir).await {
        Ok(d) => d,
        Err(e) => return toast_only(&e, "error"),
    };
    let files: Vec<yunx_core::ShareFile> = state
        .share_cache
        .lock()
        .ok()
        .map(|g| indices.iter().filter_map(|i| g.files.get(*i).cloned()).collect())
        .unwrap_or_default();
    let count = files.len();
    let core = state.runtime.core.clone();
    let _ = tokio::task::spawn_blocking(move || {
        for f in files {
            if f.isdir {
                let _ = core.share_folder_download(&f.fid, &f.fname, &dir);
            } else {
                let _ = core.share_download(&f, &dir);
            }
        }
    })
    .await;
    toast_only(&format!("已提交 {count} 个任务到下载队列"), "success")
}

#[derive(Deserialize)]
struct ShareFolderForm {
    fid: String,
    fname: String,
    #[serde(default)]
    save_dir: String,
}

async fn api_share_download_folder(
    State(state): State<Arc<AppState>>,
    Form(form): Form<ShareFolderForm>,
) -> Response {
    let dir = match safe_dir(&state, &form.save_dir).await {
        Ok(d) => d,
        Err(e) => return toast_only(&e, "error"),
    };
    let core = state.runtime.core.clone();
    let res = tokio::task::spawn_blocking(move || {
        core.share_folder_download(&form.fid, &form.fname, &dir)
    })
    .await;
    match res {
        Ok(Ok(v)) if json_ok(&v) => toast_only("已发起整夹下载", "success"),
        Ok(Ok(v)) => toast_only(&json_error(&v), "error"),
        _ => toast_only("整夹下载失败", "error"),
    }
}

#[derive(Deserialize)]
struct GithubDlForm {
    url: String,
    name: String,
    #[serde(default)]
    save_dir: String,
}

async fn api_github_download(
    State(state): State<Arc<AppState>>,
    Form(form): Form<GithubDlForm>,
) -> Response {
    let dir = match safe_dir(&state, &form.save_dir).await {
        Ok(d) => d,
        Err(e) => return toast_only(&e, "error"),
    };
    let core = state.runtime.core.clone();
    let name = form.name.clone();
    let res = tokio::task::spawn_blocking(move || core.github_download(&form.url, &form.name, &dir))
        .await;
    match res {
        Ok(Ok(v)) if json_ok(&v) => toast_only(&format!("已加入下载：{name}"), "success"),
        _ => toast_only("提交失败", "error"),
    }
}

async fn api_magnet_submit(
    State(state): State<Arc<AppState>>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let mut resolve_id = String::new();
    let mut save_dir = String::new();
    let mut selected = Vec::new();
    for (k, v) in pairs {
        match k.as_str() {
            "resolve_id" => resolve_id = v,
            "save_dir" => save_dir = v,
            "selected" => {
                if let Ok(i) = v.parse::<i32>() {
                    selected.push(i);
                }
            }
            _ => {}
        }
    }
    let dir = match safe_dir(&state, &save_dir).await {
        Ok(d) => d,
        Err(e) => return toast_only(&e, "error"),
    };
    let nd = state.runtime.normal_dl.clone();
    let res = tokio::task::spawn_blocking(move || nd.magnet_submit(&resolve_id, &dir, &selected, ""))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(sr) => toast_only(&format!("已提交磁力任务：{}", sr.name), "success"),
        Err(e) => toast_only(&e, "error"),
    }
}

// ---- Downloads API ----

async fn api_downloads_add(State(state): State<Arc<AppState>>, mut mp: Multipart) -> Response {
    let mut source = String::new();
    let mut save_dir = String::new();
    let mut if_exists = "rename".to_string();
    let mut ignore_ssl = false;
    let mut search_q = String::new();
    let mut uploaded_path: Option<std::path::PathBuf> = None;

    while let Ok(Some(field)) = mp.next_field().await {
        let name = field.name().unwrap_or_default().to_string();
        match name.as_str() {
            "source" => source = field.text().await.unwrap_or_default(),
            "save_dir" => save_dir = field.text().await.unwrap_or_default(),
            "if_exists" => if_exists = field.text().await.unwrap_or_else(|_| "rename".into()),
            "q" => search_q = field.text().await.unwrap_or_default(),
            "ignore_ssl" => {
                let v = field.text().await.unwrap_or_default();
                ignore_ssl = matches!(v.as_str(), "1" | "true" | "on");
            }
            "file" => {
                let fname = field.file_name().unwrap_or("upload.torrent").to_string();
                if let Ok(bytes) = field.bytes().await
                    && !bytes.is_empty()
                {
                    let up_dir = state.runtime.data_dir.join("uploads");
                    let _ = tokio::fs::create_dir_all(&up_dir).await;
                    let ts = chrono::Utc::now().timestamp_millis();
                    let safe_name = yunx_downloadd::manager::sanitize_file_name(&fname);
                    let dst = up_dir.join(format!("{ts}-{safe_name}"));
                    if tokio::fs::write(&dst, &bytes).await.is_ok() {
                        uploaded_path = Some(dst);
                    }
                }
            }
            _ => {}
        }
    }

    // 上传的种子/Metalink 文件优先独占提交；否则把多行输入按行拆分（trim、跳过空行）批量投递。
    // thunder:// flashget:// qqdl:// 专链解码复用 submit_opts 内部的 classify_with_options，
    // 与单条提交/解析页走同一条链路，这里无需重复处理。
    let sources: Vec<String> = if let Some(p) = uploaded_path {
        vec![p.to_string_lossy().into_owned()]
    } else {
        source
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    };
    let dir = match safe_dir(&state, &save_dir).await {
        Ok(d) => d,
        Err(e) => {
            let ctx = build_downloads_ctx(&state, "all", &search_q).await;
            return render_html_toast(&state, "partials/downloads_panel.html", &ctx, &e, "error");
        }
    };
    if sources.is_empty() {
        let ctx = build_downloads_ctx(&state, "all", &search_q).await;
        return render_html_toast(
            &state,
            "partials/downloads_panel.html",
            &ctx,
            "请输入至少一行下载链接，或上传 .torrent / .metalink 文件",
            "warning",
        );
    }

    // Apply inline ignore_ssl toggle immediately across runtime.
    let rt = state.runtime.clone();
    let rt_cfg = rt.clone();
    let ignore_ssl_val = if ignore_ssl { "true" } else { "false" };
    let _ = tokio::task::spawn_blocking(move || {
        let _ = rt_cfg.core.settings_set("ignoreSslCert", ignore_ssl_val);
        rt_cfg.sync_ignore_ssl(ignore_ssl);
    })
    .await;

    let nd = rt.normal_dl.clone();
    let ie = IfExists::parse(&if_exists);
    let total = sources.len();
    let res = tokio::task::spawn_blocking(move || {
        let mut ok = 0usize;
        let mut first_err = String::new();
        for src in &sources {
            match nd.submit_opts(src, &dir, yunx_downloadd::SubmitOpts { if_exists: ie }) {
                Ok(_) => ok += 1,
                Err(e) => {
                    if first_err.is_empty() {
                        first_err = e;
                    }
                }
            }
        }
        (ok, first_err)
    })
    .await
    .unwrap_or_else(|e| (0usize, e.to_string()));

    let ctx = build_downloads_ctx(&state, "all", &search_q).await;
    let (ok, first_err) = res;
    if ok == total {
        render_html_toast(
            &state,
            "partials/downloads_panel.html",
            &ctx,
            &format!("已加入 {ok} 个任务"),
            "success",
        )
    } else if ok > 0 {
        render_html_toast(
            &state,
            "partials/downloads_panel.html",
            &ctx,
            &format!("已加入 {ok} 个任务，{} 个失败", total - ok),
            "warning",
        )
    } else {
        let msg = if first_err.is_empty() { "提交下载失败".to_string() } else { first_err };
        render_html_toast(&state, "partials/downloads_panel.html", &ctx, &msg, "error")
    }
}

#[derive(Deserialize)]
struct SubmitUrlForm {
    source: String,
    #[serde(default)]
    save_dir: String,
}

async fn api_downloads_submit_url(
    State(state): State<Arc<AppState>>,
    Form(form): Form<SubmitUrlForm>,
) -> Response {
    let dir = match safe_dir(&state, &form.save_dir).await {
        Ok(d) => d,
        Err(e) => return toast_only(&e, "error"),
    };
    let nd = state.runtime.normal_dl.clone();
    let res = tokio::task::spawn_blocking(move || {
        nd.submit_opts(
            &form.source,
            &dir,
            yunx_downloadd::SubmitOpts {
                if_exists: IfExists::Rename,
            },
        )
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(sr) => toast_only(&format!("已加入下载：{}", sr.name), "success"),
        Err(e) => toast_only(&e, "error"),
    }
}

#[derive(Deserialize)]
struct DlActionForm {
    action: String,
    #[serde(default)]
    is_cloud: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    delete_local: String,
    #[serde(default)]
    filter: String,
    #[serde(default)]
    q: String,
}

async fn api_downloads_action(
    State(state): State<Arc<AppState>>,
    Form(form): Form<DlActionForm>,
) -> Response {
    let is_cloud = form.is_cloud == "1";
    let del = form.delete_local == "1";
    let id: i64 = form.id.parse().unwrap_or(0);
    let rt = state.runtime.clone();
    let action = form.action.clone();
    // 返回值：retry_failed 动作实际重试成功的任务数（其余动作恒为 0）
    let retried = tokio::task::spawn_blocking(move || {
        let mut retried: i64 = 0;
        match action.as_str() {
            "pause" if is_cloud => {
                let _ = rt.core.download_pause(id);
            }
            "pause" => {
                let _ = rt.normal_dl.pause(id);
            }
            "resume" if is_cloud => {
                let _ = rt.core.download_resume(id);
            }
            "resume" => {
                let _ = rt.normal_dl.resume(id);
            }
            "redownload" if is_cloud => {
                let _ = rt.core.download_redownload(id);
            }
            "remove" if is_cloud => {
                let _ = rt.core.download_remove(id, del);
            }
            "remove" => {
                if del {
                    let _ = rt.normal_dl.remove_file(id);
                } else {
                    let _ = rt.normal_dl.remove(id);
                }
            }
            "pause_all" => {
                let _ = rt.core.download_pause_all();
                rt.normal_dl.pause_all();
            }
            "resume_all" => {
                let _ = rt.core.download_resume_all();
                rt.normal_dl.resume_all();
            }
            "retry_failed" => {
                // 一键重试全部失败任务：云盘走 download_resume（核心重启任务），
                // 普通任务走 normal_dl.resume（对 error 状态内部重投 aria2/FTP）
                if let Ok(list) = rt.core.download_list() {
                    for t in list.tasks {
                        if !matches!(t.status, 0..=3)
                            && rt.core.download_resume(t.task_id).is_ok()
                        {
                            retried += 1;
                        }
                    }
                }
                if let Ok(tasks) = rt.normal_dl.list() {
                    for t in tasks {
                        if t.status == "error" && rt.normal_dl.resume(t.id).is_ok() {
                            retried += 1;
                        }
                    }
                }
            }
            "clear_completed" => {
                let _ = rt.core.download_remove_completed(del);
                let _ = rt.normal_dl.remove_completed(del);
            }
            _ => {}
        }
        retried
    })
    .await
    .unwrap_or(0);

    let filter = if form.filter.is_empty() { "all" } else { form.filter.as_str() };
    let ctx = build_downloads_ctx(&state, filter, &form.q).await;
    if form.action == "retry_failed" {
        return if retried > 0 {
            render_html_toast(
                &state,
                "partials/downloads_panel.html",
                &ctx,
                &format!("已重试 {retried} 个失败任务"),
                "success",
            )
        } else {
            render_html_toast(
                &state,
                "partials/downloads_panel.html",
                &ctx,
                "当前没有可重试的失败任务",
                "info",
            )
        };
    }
    render_html(&state, "partials/downloads_panel.html", &ctx)
}

#[derive(Deserialize)]
struct SpeedLimitForm {
    #[serde(default)]
    mb: String,
    #[serde(default)]
    filter: String,
    #[serde(default)]
    q: String,
}

/// #6-web 快捷限速：`mb` 单位 MB/s（0 = 不限速），换算字节 = mb * 1048576 四舍五入落库
/// `downloadSpeedLimit` 并立即 apply_global_options；非法/负值走 error toast 不改动现状。
async fn api_downloads_speed_limit(
    State(state): State<Arc<AppState>>,
    Form(form): Form<SpeedLimitForm>,
) -> Response {
    let filter = if form.filter.trim().is_empty() {
        "all".to_string()
    } else {
        form.filter.clone()
    };
    let parsed = form
        .mb
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0);
    let Some(mb) = parsed else {
        let ctx = build_downloads_ctx(&state, &filter, &form.q).await;
        return render_html_toast(
            &state,
            "partials/downloads_panel.html",
            &ctx,
            "限速值无效：请输入不小于 0 的数字（单位 MB/s）",
            "error",
        );
    };
    let bytes = (mb * 1048576.0).round() as i64;
    let rt = state.runtime.clone();
    let res = tokio::task::spawn_blocking(move || -> Result<(), String> {
        rt.core
            .settings_set("downloadSpeedLimit", &bytes.to_string())
            .map_err(|e| e.to_string())?;
        let _ = rt.normal_dl.apply_global_options();
        Ok(())
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    let ctx = build_downloads_ctx(&state, &filter, &form.q).await;
    match res {
        Ok(()) => {
            let msg = if bytes <= 0 {
                "已取消全局限速（不限速）".to_string()
            } else {
                format!("已设置全局限速：{} MB/s", speed_limit_mb_text(bytes))
            };
            render_html_toast(
                &state,
                "partials/downloads_panel.html",
                &ctx,
                &msg,
                "success",
            )
        }
        Err(e) => render_html_toast(
            &state,
            "partials/downloads_panel.html",
            &ctx,
            &format!("限速设置失败：{e}"),
            "error",
        ),
    }
}

// ---- Drive API ----

/// 网盘导航链路（面包屑）：[(fid, 目录名)，…，根 → 当前目录]。
type DriveCrumbs = Vec<(String, String)>;

/// 解析请求携带的导航链路：优先 `path`（JSON 数组字符串，hx-vals 按钮用），
/// 否则用重复键 `cf`/`cn`（表单隐藏域逐级拼装）；过滤空 fid 的脏段。
fn parse_drive_crumbs(path: &str, cf: &[String], cn: &[String]) -> DriveCrumbs {
    let p = path.trim();
    if !p.is_empty()
        && let Ok(v) = serde_json::from_str::<DriveCrumbs>(p)
    {
        return v
            .into_iter()
            .filter(|(f, _)| !f.trim().is_empty())
            .collect();
    }
    cf.iter()
        .zip(cn.iter())
        .filter(|(f, _)| !f.trim().is_empty())
        .map(|(f, n)| (f.clone(), n.clone()))
        .collect()
}

fn crumbs_to_json(crumb: &[(String, String)]) -> String {
    serde_json::to_string(crumb).unwrap_or_else(|_| "[]".to_string())
}

/// 逐级面包屑导航数据：第 i 项携带「截断到第 i 层」的 path JSON，供模板渲染回退链接。
fn crumb_navs(crumb: &[(String, String)]) -> Vec<Value> {
    (0..crumb.len())
        .map(|i| {
            json!({
                "fid": crumb[i].0,
                "name": crumb[i].1,
                "path": crumbs_to_json(&crumb[..=i]),
            })
        })
        .collect()
}

/// 从请求字段解析 (当前目录 fid, 面包屑链路)：链尾优先，显式 dir_fid 兜底，缺省根 "0"。
fn resolve_drive_nav(dir_fid: &str, path: &str, cf: &[String], cn: &[String]) -> (String, DriveCrumbs) {
    let crumbs = parse_drive_crumbs(path, cf, cn);
    let dir = crumbs
        .last()
        .map(|(f, _)| f.trim().to_string())
        .filter(|f| !f.is_empty())
        .unwrap_or_else(|| {
            let d = dir_fid.trim();
            if d.is_empty() { "0".to_string() } else { d.to_string() }
        });
    (dir, crumbs)
}

#[derive(Default)]
struct DriveFilesForm {
    platform: String,
    dir_fid: String,
    cf: Vec<String>,
    cn: Vec<String>,
    path: String,
}

/// 目录浏览（GET 链接与 POST 表单共用；RawForm 对 GET 取查询串、POST 取表单体）。
/// 手工解析键值对：文件夹进入表单用重复键 cf/cn 逐级拼装链路（serde_urlencoded 的
/// 结构体反序列化不支持重复键 → Vec，这里显式收集），hx-vals/刷新链接走单键 path(JSON)。
async fn api_drive_files(
    State(state): State<Arc<AppState>>,
    axum::extract::RawForm(raw): axum::extract::RawForm,
) -> Response {
    let pairs: Vec<(String, String)> = url::form_urlencoded::parse(&raw)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let field = |k: &str| {
        pairs
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    let form = DriveFilesForm {
        platform: field("platform"),
        dir_fid: field("dir_fid"),
        cf: pairs
            .iter()
            .filter(|(k, _)| k == "cf")
            .map(|(_, v)| v.clone())
            .collect(),
        cn: pairs
            .iter()
            .filter(|(k, _)| k == "cn")
            .map(|(_, v)| v.clone())
            .collect(),
        path: field("path"),
    };
    let (dir_fid, crumbs) = resolve_drive_nav(&form.dir_fid, &form.path, &form.cf, &form.cn);
    let ctx = build_drive_ctx(&state, &form.platform, &dir_fid, crumbs).await;
    render_html(&state, "partials/drive_files.html", &ctx)
}

async fn build_drive_ctx(
    state: &AppState,
    platform: &str,
    dir_fid: &str,
    crumbs: DriveCrumbs,
) -> TeraCtx {
    let rt = state.runtime.clone();
    let p = platform.to_string();
    let d = dir_fid.to_string();
    let (res, quotas) = tokio::task::spawn_blocking(move || {
        let l = rt.core.cloud_list(&p, &d).map_err(|e| e.to_string());
        let q = rt.core.cloud_quota().unwrap_or_default();
        (l, q)
    })
    .await
    .unwrap_or_else(|e| (Err(e.to_string()), HashMap::new()));

    let plat_name = CLOUD_PLATFORMS
        .iter()
        .find(|(k, _, _)| k.eq_ignore_ascii_case(platform))
        .map(|(_, n, _)| *n)
        .unwrap_or(platform);
    let quota_text = quotas
        .get(platform)
        .and_then(|o| o.as_ref())
        .map(|q| format!("{} / {}", fmt_bytes(q.used), fmt_bytes(q.total)))
        .unwrap_or_default();

    let mut ctx = TeraCtx::new();
    ctx.insert("platform", platform);
    ctx.insert("platform_name", plat_name);
    ctx.insert("dir_fid", dir_fid);
    ctx.insert("quota_text", &quota_text);
    // 面包屑导航：完整链路（重复键表单用）+ 截断 JSON（hx-vals/GET 链接用）+ 上级目录
    ctx.insert("crumbs", &crumbs);
    ctx.insert("crumb_navs", &crumb_navs(&crumbs));
    ctx.insert("path_json", &crumbs_to_json(&crumbs));
    let parent_path = if crumbs.len() >= 2 {
        crumbs_to_json(&crumbs[..crumbs.len() - 1])
    } else {
        String::new()
    };
    ctx.insert("parent_path", &parent_path);
    match res {
        Ok(r) if r.ok => {
            ctx.insert("error", &Option::<String>::None);
            ctx.insert("files", &share_files_json(&r.files));
        }
        Ok(r) => {
            ctx.insert("error", &r.error.unwrap_or_else(|| "加载目录失败".into()));
            ctx.insert("files", &Vec::<Value>::new());
        }
        Err(e) => {
            ctx.insert("error", &e);
            ctx.insert("files", &Vec::<Value>::new());
        }
    }
    ctx
}

#[derive(Deserialize)]
struct DriveMkdirForm {
    platform: String,
    #[serde(default)]
    dir_fid: String,
    name: String,
    #[serde(default)]
    cf: Vec<String>,
    #[serde(default)]
    cn: Vec<String>,
    #[serde(default)]
    path: String,
}

async fn api_drive_mkdir(
    State(state): State<Arc<AppState>>,
    Form(form): Form<DriveMkdirForm>,
) -> Response {
    let (dir_fid, crumbs) = resolve_drive_nav(&form.dir_fid, &form.path, &form.cf, &form.cn);
    let core = state.runtime.core.clone();
    let p = form.platform.clone();
    let d = dir_fid.clone();
    let n = form.name.clone();
    let _ = tokio::task::spawn_blocking(move || core.cloud_mkdir(&p, &n, &d)).await;
    let ctx = build_drive_ctx(&state, &form.platform, &dir_fid, crumbs).await;
    render_html_toast(&state, "partials/drive_files.html", &ctx, "文件夹已创建", "success")
}

#[derive(Deserialize)]
struct DriveDownloadForm {
    platform: String,
    fid: String,
    fname: String,
    #[serde(default)]
    fsize: i64,
    #[serde(default)]
    fid_token: String,
}

async fn api_drive_download(
    State(state): State<Arc<AppState>>,
    Form(form): Form<DriveDownloadForm>,
) -> Response {
    let dir = match safe_dir(&state, "").await {
        Ok(d) => d,
        Err(e) => return toast_only(&e, "error"),
    };
    let f = yunx_core::ShareFile {
        fid: form.fid,
        fname: form.fname.clone(),
        fsize: form.fsize,
        fid_token: form.fid_token,
        ..Default::default()
    };
    let core = state.runtime.core.clone();
    let p = form.platform;
    let res = tokio::task::spawn_blocking(move || core.cloud_download(&p, &f, &dir)).await;
    match res {
        Ok(Ok(v)) if json_ok(&v) => toast_only(&format!("已加入下载：{}", form.fname), "success"),
        Ok(Ok(v)) => toast_only(&json_error(&v), "error"),
        _ => toast_only("下载提交失败", "error"),
    }
}

#[derive(Deserialize)]
struct DriveBatchItem {
    #[serde(default)]
    fid: String,
    #[serde(default)]
    fname: String,
    #[serde(default)]
    fsize: i64,
    #[serde(default)]
    fid_token: String,
}

#[derive(Deserialize)]
struct DriveBatchForm {
    #[serde(default)]
    platform: String,
    /// JSON 数组字符串：[{"fid":"…","fname":"…","fsize":123,"fid_token":"…"}, …]
    #[serde(default)]
    items: String,
}

/// #8-web 网盘批量下载：逐项 `core.cloud_download` 入默认保存目录，汇总 Toast 成功 N / 失败 M。
/// 无登录态 / 单项失败均以 200 + toast 文案回包（与站内其它动作端点风格一致）。
async fn api_drive_download_batch(
    State(state): State<Arc<AppState>>,
    Form(form): Form<DriveBatchForm>,
) -> Response {
    let platform = form.platform.trim().to_string();
    if platform.is_empty() {
        return toast_only("缺少平台参数，无法批量下载", "error");
    }
    let items: Vec<DriveBatchItem> = match serde_json::from_str::<Vec<DriveBatchItem>>(&form.items) {
        Ok(v) => v.into_iter().filter(|i| !i.fid.trim().is_empty()).collect(),
        Err(_) => Vec::new(),
    };
    if items.is_empty() {
        return toast_only("请先勾选要下载的文件", "warning");
    }
    let dir = match safe_dir(&state, "").await {
        Ok(d) => d,
        Err(e) => return toast_only(&e, "error"),
    };
    let total = items.len();
    let core = state.runtime.core.clone();
    let p = platform.clone();
    let d = dir.clone();
    let (ok, fail, first_err) = tokio::task::spawn_blocking(move || {
        let mut ok = 0usize;
        let mut fail = 0usize;
        let mut first_err = String::new();
        for it in items {
            let f = yunx_core::ShareFile {
                fid: it.fid.trim().to_string(),
                fname: it.fname.trim().to_string(),
                fsize: it.fsize,
                fid_token: it.fid_token,
                ..Default::default()
            };
            match core.cloud_download(&p, &f, &d) {
                Ok(v) if json_ok(&v) => ok += 1,
                Ok(v) => {
                    fail += 1;
                    if first_err.is_empty() {
                        first_err = json_error(&v);
                    }
                }
                Err(e) => {
                    fail += 1;
                    if first_err.is_empty() {
                        first_err = e.to_string();
                    }
                }
            }
        }
        (ok, fail, first_err)
    })
    .await
    .unwrap_or_else(|e| (0usize, total, e.to_string()));
    if fail == 0 && ok == total {
        toast_only(&format!("批量下载：成功 {ok} / 失败 0"), "success")
    } else if ok > 0 {
        toast_only(&format!("批量下载：成功 {ok} / 失败 {fail}"), "warning")
    } else if first_err.is_empty() {
        toast_only(&format!("批量下载：成功 0 / 失败 {fail}"), "error")
    } else {
        toast_only(
            &format!("批量下载：成功 0 / 失败 {fail}（{first_err}）"),
            "error",
        )
    }
}

#[derive(Deserialize)]
struct DriveDeleteForm {
    platform: String,
    #[serde(default)]
    dir_fid: String,
    fid: String,
    fname: String,
    #[serde(default)]
    isdir: String,
    #[serde(default)]
    cf: Vec<String>,
    #[serde(default)]
    cn: Vec<String>,
    #[serde(default)]
    path: String,
}

async fn api_drive_delete(
    State(state): State<Arc<AppState>>,
    Form(form): Form<DriveDeleteForm>,
) -> Response {
    let (dir_fid, crumbs) = resolve_drive_nav(&form.dir_fid, &form.path, &form.cf, &form.cn);
    let f = yunx_core::ShareFile {
        fid: form.fid,
        fname: form.fname,
        isdir: form.isdir == "1",
        ..Default::default()
    };
    let core = state.runtime.core.clone();
    let p = form.platform.clone();
    let _ = tokio::task::spawn_blocking(move || core.cloud_delete(&p, &[f])).await;
    let ctx = build_drive_ctx(&state, &form.platform, &dir_fid, crumbs).await;
    render_html_toast(&state, "partials/drive_files.html", &ctx, "已删除", "info")
}

#[derive(Deserialize)]
struct DriveRenameForm {
    platform: String,
    fid: String,
    fname: String,
    #[serde(default)]
    isdir: String,
    #[serde(default)]
    fid_token: String,
    #[serde(default)]
    new_name: String,
    #[serde(default)]
    dir_fid: String,
    #[serde(default)]
    cf: Vec<String>,
    #[serde(default)]
    cn: Vec<String>,
    #[serde(default)]
    path: String,
}

/// 重命名（对齐核心 cloud_rename：platform/fid/fname/isdir/fidToken/newName）。
/// 回包刷新列表（保留当前面包屑链路）；错误路径 200 + error toast 文案。
async fn api_drive_rename(
    State(state): State<Arc<AppState>>,
    Form(form): Form<DriveRenameForm>,
) -> Response {
    let (dir_fid, crumbs) = resolve_drive_nav(&form.dir_fid, &form.path, &form.cf, &form.cn);
    let new_name = form.new_name.trim().to_string();
    let fname = form.fname.clone();
    let res: Result<Value, String> = if new_name.is_empty() {
        Err("新名称不能为空".to_string())
    } else if new_name == fname.trim() {
        Ok(json!({"renamed": true}))
    } else {
        let f = yunx_core::ShareFile {
            fid: form.fid,
            fname: fname.clone(),
            isdir: form.isdir == "1",
            fid_token: form.fid_token,
            ..Default::default()
        };
        let core = state.runtime.core.clone();
        let p = form.platform.clone();
        let nn = new_name.clone();
        match tokio::task::spawn_blocking(move || core.cloud_rename(&p, &f, &nn)).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(e.to_string()),
            Err(e) => Err(e.to_string()),
        }
    };
    let ctx = build_drive_ctx(&state, &form.platform, &dir_fid, crumbs).await;
    match res {
        Ok(v) if json_ok(&v) => render_html_toast(
            &state,
            "partials/drive_files.html",
            &ctx,
            &format!("已重命名为 {new_name}"),
            "success",
        ),
        Ok(v) => render_html_toast(&state, "partials/drive_files.html", &ctx, &json_error(&v), "error"),
        Err(e) => render_html_toast(&state, "partials/drive_files.html", &ctx, &e, "error"),
    }
}

#[derive(Deserialize)]
struct DriveShareForm {
    platform: String,
    #[serde(default)]
    fid: String,
    #[serde(default)]
    fname: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    passcode: String,
    #[serde(default)]
    expired_type: i32,
}

/// 创建分享（对齐核心 cloud_share：platform/fids/title/passcode/expiredType）。
/// 回包为分享结果卡（drive_files.html 的 share_view 分支），落入弹窗内的结果区；
/// 错误路径同样 200 + 卡片内 error 文案。
async fn api_drive_share(
    State(state): State<Arc<AppState>>,
    Form(form): Form<DriveShareForm>,
) -> Response {
    let mut ctx = TeraCtx::new();
    ctx.insert("share_view", &true);
    let fid = form.fid.trim().to_string();
    let fname = form.fname.clone();
    if fid.is_empty() {
        ctx.insert("share_error", "缺少文件 ID，无法创建分享");
        return render_html(&state, "partials/drive_files.html", &ctx);
    }
    // 有效期：UI 中性码（1=永久 2=1天 3=7天 4=30天），非法值兜底为永久
    let expired = if (1..=4).contains(&form.expired_type) {
        form.expired_type
    } else {
        1
    };
    let title = if form.title.trim().is_empty() {
        fname
    } else {
        form.title.trim().to_string()
    };
    let passcode = form.passcode.trim().to_string();
    let core = state.runtime.core.clone();
    let platform = form.platform.clone();
    let fids = vec![fid];
    let t = title.clone();
    let pc = passcode.clone();
    let res = tokio::task::spawn_blocking(move || {
        core.cloud_share(&platform, &fids, &t, &pc, Some(expired))
    })
    .await;
    match res {
        Ok(Ok(v)) if json_ok(&v) => {
            let url = v
                .get("shareUrl")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let copy_all = if passcode.is_empty() {
                url.clone()
            } else {
                format!("{url}\n提取码：{passcode}")
            };
            ctx.insert("share_error", &Option::<String>::None);
            ctx.insert("share_url", &url);
            ctx.insert("share_title", &title);
            ctx.insert("share_passcode", &passcode);
            ctx.insert("share_copy_all", &copy_all);
            render_html_toast(&state, "partials/drive_files.html", &ctx, "分享链接已生成", "success")
        }
        Ok(Ok(v)) => {
            ctx.insert("share_error", &json_error(&v));
            render_html(&state, "partials/drive_files.html", &ctx)
        }
        Ok(Err(e)) => {
            ctx.insert("share_error", &e.to_string());
            render_html(&state, "partials/drive_files.html", &ctx)
        }
        Err(e) => {
            ctx.insert("share_error", &e.to_string());
            render_html(&state, "partials/drive_files.html", &ctx)
        }
    }
}

// ---- Video API ----

#[derive(Deserialize)]
struct VideoParseForm {
    url: String,
    #[serde(default)]
    mode: String,
}

async fn api_video_parse(
    State(state): State<Arc<AppState>>,
    Form(form): Form<VideoParseForm>,
) -> Response {
    let core = state.runtime.core.clone();
    let u = form.url.clone();
    let res = tokio::task::spawn_blocking(move || core.video_parse(&u, "").map_err(|e| e.to_string()))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    let mut ctx = TeraCtx::new();
    ctx.insert("url", &form.url);
    ctx.insert("mode", if form.mode.is_empty() { "merge" } else { &form.mode });
    ctx.insert("default_dir", &safe_dir(&state, "").await.unwrap_or_default());
    match res {
        Ok(v) if v.ok => {
            let medias: Vec<Value> = v
                .medias
                .iter()
                .map(|m| {
                    json!({
                        "media_type": m.media_type,
                        "url": m.url,
                        "label": m.label,
                        "isHls": m.is_hls,
                        "size_text": if m.size > 0 { fmt_bytes(m.size) } else { "大小未知".into() },
                    })
                })
                .collect();
            ctx.insert("error", &Option::<String>::None);
            ctx.insert(
                "video",
                &json!({
                    "platform": v.platform,
                    "title": v.title,
                    "author": v.author,
                    "content": v.content,
                    "publishTime": v.publish_time,
                    "qualities": v.qualities,
                    "medias": medias,
                }),
            );
        }
        Ok(v) => {
            ctx.insert("error", &v.error.unwrap_or_else(|| "视频解析失败".into()));
        }
        Err(e) => {
            ctx.insert("error", &e);
        }
    }
    render_html(&state, "partials/video_result.html", &ctx)
}

#[derive(Deserialize)]
struct VideoDlForm {
    url: String,
    #[serde(default)]
    quality_id: String,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    save_dir: String,
}

async fn api_video_download(
    State(state): State<Arc<AppState>>,
    Form(form): Form<VideoDlForm>,
) -> Response {
    let dir = match safe_dir(&state, &form.save_dir).await {
        Ok(d) => d,
        Err(e) => return toast_only(&e, "error"),
    };
    let core = state.runtime.core.clone();
    let res = tokio::task::spawn_blocking(move || {
        core.video_download(&form.url, &form.quality_id, &dir, &form.mode)
    })
    .await;
    match res {
        Ok(Ok(v)) if json_ok(&v) => toast_only("视频下载任务已入队", "success"),
        Ok(Ok(v)) => toast_only(&json_error(&v), "error"),
        _ => toast_only("提交失败", "error"),
    }
}

// ---- Accounts & Remote CDP Login API ----

#[derive(Deserialize)]
struct RemoteLoginStartForm {
    platform: String,
    #[serde(default)]
    new_account: String,
}

async fn api_remote_login_start(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<RemoteLoginStartForm>,
) -> Response {
    let (is_video, plat) = if let Some(rest) = form.platform.strip_prefix("video:") {
        (true, rest.to_string())
    } else {
        (false, form.platform.clone())
    };
    let new_account = form.new_account == "1";
    let entry = state.auth.create_once_token(&plat, is_video, new_account);

    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1:8787");
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("http");
    let server_url = format!("{scheme}://{host}");

    let extra = format!(
        "{}{}",
        if is_video { " --video" } else { "" },
        if new_account { " --new-account" } else { "" }
    );
    let cmd_local = format!(
        "./yunx-cli remote-login --server {server_url} --token {} --platform {}{extra}",
        entry.token, entry.platform
    );
    let cfg = state.config.clone();
    let has_cli = tokio::task::spawn_blocking(move || !cfg.resolve_cli_downloads().is_empty())
        .await
        .unwrap_or(false);
    let cmd_oneliner = if has_cli {
        format!(
            "curl -fsSL '{server_url}/downloads/yunx-cli?token={}' -o /tmp/yunx-cli && chmod +x /tmp/yunx-cli && /tmp/yunx-cli remote-login --server {server_url} --token {} --platform {}{extra}",
            entry.token, entry.token, entry.platform
        )
    } else {
        String::new()
    };

    let mut ctx = TeraCtx::new();
    ctx.insert("state", "pending");
    ctx.insert("token", &entry.token);
    ctx.insert("platform", &entry.platform);
    ctx.insert("cmd_local", &cmd_local);
    ctx.insert("cmd_oneliner", &cmd_oneliner);
    render_html(&state, "partials/remote_login_status.html", &ctx)
}

async fn api_remote_login_status(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
) -> Response {
    let mut ctx = TeraCtx::new();
    match state.auth.get_once_token(&token) {
        Some(entry) => match entry.state {
            OnceTokenState::Pending => {
                ctx.insert("state", "pending");
                ctx.insert("token", &entry.token);
                ctx.insert("platform", &entry.platform);
                ctx.insert("cmd_local", "（请在终端保持执行刚才生成的命令）");
                ctx.insert("cmd_oneliner", "");
            }
            OnceTokenState::Success(msg) => {
                ctx.insert("state", "success");
                ctx.insert("message", &msg);
            }
            OnceTokenState::Failed(err) => {
                ctx.insert("state", "failed");
                ctx.insert("message", &err);
            }
        },
        None => {
            ctx.insert("state", "failed");
            ctx.insert("message", "一次性登录 Token 已过期，请重新生成");
        }
    }
    render_html(&state, "partials/remote_login_status.html", &ctx)
}

async fn api_remote_login_callback(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
    Json(payload): Json<CredentialExportFile>,
) -> Response {
    let Some(entry) = state.auth.consume_once_token(&token) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"ok": false, "error": "Token 无效、已使用或已过期"})),
        )
            .into_response();
    };
    if payload.format != CRED_EXPORT_FORMAT || payload.credential.trim().is_empty() {
        let msg = "凭证 JSON 格式无效".to_string();
        state.auth.finish_once_token(&token, Err(msg.clone()));
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": msg}))).into_response();
    }
    let core = state.runtime.core.clone();
    let res = tokio::task::spawn_blocking(move || {
        if entry.is_video {
            core.video_login_cookie(&entry.platform, &payload.credential)
        } else {
            core.account_login_cookie(&entry.platform, &payload.credential, entry.new_account)
        }
    })
    .await;

    match res {
        Ok(Ok(v)) if json_ok(&v) => {
            let msg = format!("{} 账号已通过本机 CLI 成功授权并保存", token_label(&state, &token));
            state.auth.finish_once_token(&token, Ok(msg.clone()));
            Json(json!({"ok": true, "message": msg})).into_response()
        }
        Ok(Ok(v)) => {
            let err = json_error(&v);
            state.auth.finish_once_token(&token, Err(err.clone()));
            (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": err}))).into_response()
        }
        Ok(Err(e)) => {
            let err = e.to_string();
            state.auth.finish_once_token(&token, Err(err.clone()));
            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": err}))).into_response()
        }
        Err(e) => {
            let err = e.to_string();
            state.auth.finish_once_token(&token, Err(err.clone()));
            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": err}))).into_response()
        }
    }
}

fn token_label(state: &AppState, token: &str) -> String {
    state
        .auth
        .get_once_token(token)
        .map(|e| e.platform)
        .unwrap_or_default()
}

async fn api_accounts_import_file(
    State(state): State<Arc<AppState>>,
    mut mp: Multipart,
) -> Response {
    let mut bytes = Vec::new();
    let mut force_new = false;
    while let Ok(Some(field)) = mp.next_field().await {
        match field.name().unwrap_or_default() {
            "file" => bytes = field.bytes().await.unwrap_or_default().to_vec(),
            "new_account" => {
                force_new = matches!(field.text().await.unwrap_or_default().as_str(), "1" | "on" | "true");
            }
            _ => {}
        }
    }
    let parsed: CredentialExportFile = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            let ctx = build_accounts_ctx(&state).await;
            return render_html_toast(
                &state,
                "partials/accounts_list.html",
                &ctx,
                &format!("解析凭证文件失败: {e}"),
                "error",
            );
        }
    };
    if parsed.format != CRED_EXPORT_FORMAT || parsed.credential.trim().is_empty() {
        let ctx = build_accounts_ctx(&state).await;
        return render_html_toast(
            &state,
            "partials/accounts_list.html",
            &ctx,
            "不是有效的 yunx-cred-v1 凭证文件",
            "error",
        );
    }
    let new_acct = force_new || parsed.new_account;
    let core = state.runtime.core.clone();
    let res = tokio::task::spawn_blocking(move || {
        if parsed.is_video {
            core.video_login_cookie(&parsed.platform, &parsed.credential)
        } else {
            core.account_login_cookie(&parsed.platform, &parsed.credential, new_acct)
        }
    })
    .await;
    let ctx = build_accounts_ctx(&state).await;
    match res {
        Ok(Ok(v)) if json_ok(&v) => render_html_toast(
            &state,
            "partials/accounts_list.html",
            &ctx,
            "凭证文件导入成功",
            "success",
        ),
        Ok(Ok(v)) => render_html_toast(
            &state,
            "partials/accounts_list.html",
            &ctx,
            &json_error(&v),
            "error",
        ),
        _ => render_html_toast(
            &state,
            "partials/accounts_list.html",
            &ctx,
            "凭证导入失败",
            "error",
        ),
    }
}

#[derive(Deserialize)]
struct CookieLoginForm {
    platform: String,
    credential: String,
    #[serde(default)]
    new_account: String,
}

async fn api_accounts_cookie(
    State(state): State<Arc<AppState>>,
    Form(form): Form<CookieLoginForm>,
) -> Response {
    let (is_video, plat) = if let Some(rest) = form.platform.strip_prefix("video:") {
        (true, rest.to_string())
    } else {
        (false, form.platform)
    };
    let new_acct = form.new_account == "1";
    let core = state.runtime.core.clone();
    let res = tokio::task::spawn_blocking(move || {
        if is_video {
            core.video_login_cookie(&plat, &form.credential)
        } else {
            core.account_login_cookie(&plat, &form.credential, new_acct)
        }
    })
    .await;
    let ctx = build_accounts_ctx(&state).await;
    match res {
        Ok(Ok(v)) if json_ok(&v) => {
            render_html_toast(&state, "partials/accounts_list.html", &ctx, "凭证已保存", "success")
        }
        Ok(Ok(v)) => render_html_toast(
            &state,
            "partials/accounts_list.html",
            &ctx,
            &json_error(&v),
            "error",
        ),
        _ => render_html_toast(&state, "partials/accounts_list.html", &ctx, "保存失败", "error"),
    }
}

#[derive(Deserialize)]
struct PasswordLoginForm {
    platform: String,
    account: String,
    password: String,
}

async fn api_accounts_password(
    State(state): State<Arc<AppState>>,
    Form(form): Form<PasswordLoginForm>,
) -> Response {
    let core = state.runtime.core.clone();
    let res = tokio::task::spawn_blocking(move || {
        core.account_login_password(&form.platform, &form.account, &form.password)
    })
    .await;
    let ctx = build_accounts_ctx(&state).await;
    match res {
        Ok(Ok(v)) if json_ok(&v) => {
            render_html_toast(&state, "partials/accounts_list.html", &ctx, "登录成功", "success")
        }
        Ok(Ok(v)) => render_html_toast(
            &state,
            "partials/accounts_list.html",
            &ctx,
            &json_error(&v),
            "error",
        ),
        _ => render_html_toast(&state, "partials/accounts_list.html", &ctx, "登录失败", "error"),
    }
}

#[derive(Deserialize)]
struct AccountIdForm {
    platform: String,
    id: String,
}

async fn api_accounts_primary(
    State(state): State<Arc<AppState>>,
    Form(form): Form<AccountIdForm>,
) -> Response {
    let core = state.runtime.core.clone();
    let _ = tokio::task::spawn_blocking(move || core.account_set_primary(&form.platform, &form.id)).await;
    let ctx = build_accounts_ctx(&state).await;
    render_html_toast(&state, "partials/accounts_list.html", &ctx, "已切换主账号", "success")
}

async fn api_accounts_remove(
    State(state): State<Arc<AppState>>,
    Form(form): Form<AccountIdForm>,
) -> Response {
    let core = state.runtime.core.clone();
    let _ = tokio::task::spawn_blocking(move || core.account_remove(&form.platform, &form.id)).await;
    let ctx = build_accounts_ctx(&state).await;
    render_html_toast(&state, "partials/accounts_list.html", &ctx, "已移除账号", "info")
}

async fn api_accounts_backup_import(
    State(state): State<Arc<AppState>>,
    mut mp: Multipart,
) -> Response {
    let mut bytes = Vec::new();
    let mut password = String::new();
    while let Ok(Some(field)) = mp.next_field().await {
        match field.name().unwrap_or_default() {
            "file" => bytes = field.bytes().await.unwrap_or_default().to_vec(),
            "password" => password = field.text().await.unwrap_or_default(),
            _ => {}
        }
    }
    let tmp = state
        .runtime
        .data_dir
        .join(format!("import-backup-{}.enc", chrono::Utc::now().timestamp_millis()));
    let _ = tokio::fs::write(&tmp, &bytes).await;
    let core = state.runtime.core.clone();
    let path_str = tmp.to_string_lossy().into_owned();
    let res = tokio::task::spawn_blocking(move || core.auth_import(&path_str, &password)).await;
    let _ = tokio::fs::remove_file(&tmp).await;
    let ctx = build_accounts_ctx(&state).await;
    match res {
        Ok(Ok(v)) if json_ok(&v) => render_html_toast(
            &state,
            "partials/accounts_list.html",
            &ctx,
            "备份导入成功",
            "success",
        ),
        Ok(Ok(v)) => render_html_toast(
            &state,
            "partials/accounts_list.html",
            &ctx,
            &json_error(&v),
            "error",
        ),
        _ => render_html_toast(&state, "partials/accounts_list.html", &ctx, "导入失败", "error"),
    }
}

#[derive(Deserialize)]
struct BackupExportForm {
    password: String,
}

async fn api_accounts_backup_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<BackupExportForm>,
) -> Response {
    let tmp = state
        .runtime
        .data_dir
        .join(format!("export-backup-{}.enc", chrono::Utc::now().timestamp_millis()));
    let core = state.runtime.core.clone();
    let p_str = tmp.to_string_lossy().into_owned();
    let res = tokio::task::spawn_blocking(move || core.auth_export(&p_str, &form.password)).await;
    match res {
        Ok(Ok(v)) if json_ok(&v) => {
            // 流式下载临时备份文件；响应体流结束时由 CleanupStream drop 清理（跨平台安全）
            stream_file_download_opts(&tmp, "yunx-auth-backup.enc", &headers, Some(tmp.clone())).await
        }
        _ => {
            let _ = tokio::fs::remove_file(&tmp).await;
            (StatusCode::INTERNAL_SERVER_ERROR, "导出备份失败").into_response()
        }
    }
}

// ---- Settings & Plugins API ----

/// 字节/秒 → MB/s 显示文本（去掉尾随零；0 表示不限速）。
fn speed_limit_mb_text(bytes: i64) -> String {
    if bytes <= 0 {
        return "0".to_string();
    }
    let mb = bytes as f64 / 1048576.0;
    format!("{mb:.2}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}

#[derive(Deserialize)]
struct SettingsForm {
    #[serde(default)]
    download_dir: String,
    #[serde(default)]
    download_threads: String,
    #[serde(default)]
    speed_limit: String,
    #[serde(default)]
    baidu_engine: String,
    #[serde(default)]
    max_concurrent: String,
    #[serde(default)]
    proxy_mode: String,
    #[serde(default)]
    proxy_host: String,
    #[serde(default)]
    proxy_port: String,
    #[serde(default)]
    ignore_ssl: String,
    #[serde(default)]
    bt_dht: String,
    #[serde(default)]
    http2: String,
    #[serde(default)]
    aria2_path: Option<String>,
    #[serde(default)]
    ffmpeg_path: Option<String>,
    #[serde(default)]
    ffplay_path: Option<String>,
    #[serde(default)]
    browser_path: Option<String>,
    #[serde(default)]
    bt_trackers: String,
}

async fn api_settings_save(
    State(state): State<Arc<AppState>>,
    Form(form): Form<SettingsForm>,
) -> Response {
    let dl_dir = match safe_dir(&state, &form.download_dir).await {
        Ok(d) => d,
        Err(e) => return toast_only(&e, "error"),
    };
    let ignore_ssl = matches!(form.ignore_ssl.as_str(), "1" | "on" | "true");
    let bt_dht = matches!(form.bt_dht.as_str(), "1" | "on" | "true");
    let http2 = matches!(form.http2.as_str(), "1" | "on" | "true");
    let rt = state.runtime.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = rt.core.settings_set("downloadDirUri", &dl_dir);
        if !form.download_threads.is_empty() {
            let _ = rt.core.settings_set("downloadThreads", &form.download_threads);
        }
        // 全局下载限速：表单单位 MB/s（0 为不限速），落库换算为字节/秒。
        // 随后 apply_global_options 会把该值映射为 aria2 的 max-overall-download-limit，
        // FTP 引擎也通过 settings 钩子读取同一份数值，无需改核心。
        if !form.speed_limit.trim().is_empty() {
            let mb: f64 = form.speed_limit.trim().parse().unwrap_or(0.0);
            let bytes = (mb.max(0.0) * 1048576.0).round() as i64;
            let _ = rt.core.settings_set("downloadSpeedLimit", &bytes.to_string());
        }
        if !form.baidu_engine.trim().is_empty() {
            let _ = rt.core.settings_set("baiduEngine", form.baidu_engine.trim());
        }
        if !form.max_concurrent.is_empty() {
            let _ = rt.core.settings_set("maxConcurrentDownloads", &form.max_concurrent);
        }
        let _ = rt.core.settings_set("ignoreSslCert", if ignore_ssl { "true" } else { "false" });
        rt.sync_ignore_ssl(ignore_ssl);
        let _ = rt.core.settings_set("btDhtEnabled", if bt_dht { "true" } else { "false" });
        let _ = rt.core.settings_set("http2Enabled", if http2 { "true" } else { "false" });
        let _ = rt.core.settings_set("btTrackers", &form.bt_trackers);
        if let Some(ap) = form.aria2_path.as_deref() {
            let trimmed = ap.trim();
            let _ = rt.core.kv_put("settings.aria2Path", trimmed);
            let _ = rt.core.kv_put("aria2.binPath", "");
        }
        if let Some(fp) = form.ffmpeg_path.as_deref() {
            let _ = yunx_host::set_ffmpeg(&rt.core, fp.trim());
        }
        if let Some(fpp) = form.ffplay_path.as_deref() {
            let _ = yunx_host::set_ffplay(&rt.core, fpp.trim());
        }
        if let Some(bp) = form.browser_path.as_deref() {
            let trimmed = bp.trim();
            let _ = rt.core.kv_put("settings.browserPath", trimmed);
            if let Ok(mut g) = rt.browser_path.write() {
                *g = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
        }
        let port: i32 = form.proxy_port.trim().parse().unwrap_or(0);
        let _ = yunx_host::set_proxy(&rt.core, &form.proxy_mode, &form.proxy_host, port);
        // 工具路径（aria2/ffmpeg/浏览器）保存后立即失效外部探测缓存，
        // 让下一次 host_status 读取反映新配置（不被 30s TTL 拖住）。
        yunx_host::invalidate_host_status_cache();
        let _ = rt.normal_dl.apply_global_options();
    })
    .await;
    toast_only("设置已保存并立即生效", "success")
}

async fn api_settings_fetch_trackers() -> Response {
    let res = tokio::task::spawn_blocking(|| {
        yunx_host::fetch_url("https://cf.trackerslist.com/best.txt")
            .map(|b| yunx_downloadd::manager::normalize_tracker_list(&b))
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(list) => (StatusCode::OK, list).into_response(),
        Err(e) => toast_only(&format!("拉取 Tracker 失败: {e}"), "error"),
    }
}

fn render_plugins_html(state: &AppState) -> Response {
    let list = state
        .runtime
        .plugins
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .list()
        .0;
    let mut html = String::new();
    for p in list {
        let name = tera::escape_html(&p.name);
        let ver = tera::escape_html(&p.version);
        let id_esc = tera::escape_html(&p.id);
        let matches = tera::escape_html(&p.matches.join(", "));
        let id_json = serde_json::to_string(&p.id).unwrap_or_else(|_| "\"\"".into());
        let next_en = if p.enabled { "0" } else { "1" };
        let btn_cls = if p.enabled { "btn-success" } else { "btn-outline" };
        let btn_txt = if p.enabled { "已启用" } else { "已停用" };
        html.push_str(&format!(
            r##"<div class="flex items-center justify-between p-3 rounded-lg" style="background: oklch(var(--b2));"><div class="min-w-0"><div class="font-medium text-sm">{name} <span class="badge badge-xs">v{ver}</span></div><div class="text-xs opacity-60 mono truncate">{matches}</div></div><div class="flex gap-2 shrink-0"><button type="button" class="btn btn-xs {btn_cls}" hx-post="/api/plugins/toggle" hx-vals='{{"id":{id_json},"enabled":"{next_en}"}}' hx-target="#plugins-box" title="{id_esc}">{btn_txt}</button><button type="button" class="btn btn-xs btn-ghost text-error" hx-post="/api/plugins/delete" hx-vals='{{"id":{id_json}}}' hx-target="#plugins-box">删除</button></div></div>"##
        ));
    }
    Html(html).into_response()
}

#[derive(Deserialize)]
struct PluginUrlForm {
    url: String,
}

async fn api_plugins_install_url(
    State(state): State<Arc<AppState>>,
    Form(form): Form<PluginUrlForm>,
) -> Response {
    let pm = state.runtime.plugins.clone();
    let res = tokio::task::spawn_blocking(move || {
        let body = yunx_host::fetch_url(&form.url)?;
        pm.lock().unwrap_or_else(|e| e.into_inner()).install("", &body)
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    let mut resp = render_plugins_html(&state);
    match res {
        Ok(p) => attach_toast(&mut resp, &format!("已安装插件：{}", p.name), "success"),
        Err(e) => attach_toast(&mut resp, &format!("安装失败：{e}"), "error"),
    }
    resp
}

async fn api_plugins_install_file(
    State(state): State<Arc<AppState>>,
    mut mp: Multipart,
) -> Response {
    let mut stem = String::new();
    let mut body = String::new();
    while let Ok(Some(field)) = mp.next_field().await {
        if field.name() == Some("file") {
            stem = field
                .file_name()
                .unwrap_or("plugin")
                .trim_end_matches(".user.js")
                .trim_end_matches(".js")
                .to_string();
            body = field.text().await.unwrap_or_default();
        }
    }
    let pm = state.runtime.plugins.clone();
    let res = pm.lock().unwrap_or_else(|e| e.into_inner()).install(&stem, &body);
    let mut resp = render_plugins_html(&state);
    match res {
        Ok(p) => attach_toast(&mut resp, &format!("已安装插件：{}", p.name), "success"),
        Err(e) => attach_toast(&mut resp, &format!("安装失败：{e}"), "error"),
    }
    resp
}

#[derive(Deserialize)]
struct PluginToggleForm {
    id: String,
    enabled: String,
}

async fn api_plugins_toggle(
    State(state): State<Arc<AppState>>,
    Form(form): Form<PluginToggleForm>,
) -> Response {
    let _ = state
        .runtime
        .plugins
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .set_enabled(&form.id, form.enabled == "1");
    render_plugins_html(&state)
}

#[derive(Deserialize)]
struct PluginDeleteForm {
    id: String,
}

async fn api_plugins_delete(
    State(state): State<Arc<AppState>>,
    Form(form): Form<PluginDeleteForm>,
) -> Response {
    let _ = state
        .runtime
        .plugins
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .delete(&form.id);
    let mut resp = render_plugins_html(&state);
    attach_toast(&mut resp, "已删除插件", "info");
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_compile_and_render_smoke() {
        let tera = crate::templates::build_tera().expect("build tera");
        let must_render = |tpl: &str, ctx: &TeraCtx| -> String {
            match tera.render(tpl, ctx) {
                Ok(s) => s,
                Err(e) => {
                    let mut msg = format!("{e}");
                    let mut src = std::error::Error::source(&e);
                    while let Some(c) = src {
                        msg.push_str(&format!("\n  caused by: {c}"));
                        src = c.source();
                    }
                    panic!("failed to render {tpl}: {msg}");
                }
            }
        };

        let make_base = |nav: &str| {
            let mut ctx = TeraCtx::new();
            ctx.insert("version", "1.3.4");
            ctx.insert("nav", nav);
            ctx.insert("auth_required", &true);
            ctx.insert("ignore_ssl", &false);
            ctx
        };

        // login.html
        let mut ctx = make_base("login");
        ctx.insert("error", &Option::<String>::None);
        let html = must_render("login.html", &ctx);
        assert!(html.contains("云析"));
        assert!(!html.contains("云析 YunX"));
        assert!(html.contains("/assets/daisyui.min.css"));

        // resolve.html
        let mut ctx = make_base("resolve");
        ctx.insert("default_dir", "/downloads");
        ctx.insert("prefill_input", "");
        ctx.insert("prefill_pwd", "");
        ctx.insert(
            "history",
            &vec![yunx_core::LinkHistoryItem {
                id: 1,
                url: "https://pan.quark.cn/s/abc".into(),
                title: "测试分享".into(),
                platform: "quark".into(),
                pwd: "1234".into(),
                create_time: 0,
            }],
        );
        must_render("resolve.html", &ctx);

        // downloads.html (+ partials/downloads_panel.html)
        let mut ctx = make_base("downloads");
        ctx.insert("default_dir", "/downloads");
        ctx.insert("filter", "all");
        ctx.insert("q", "");
        ctx.insert("active_count", &1usize);
        ctx.insert("done_count", &1usize);
        ctx.insert("count_all", &2usize);
        ctx.insert("count_active", &1usize);
        ctx.insert("count_done", &1usize);
        ctx.insert("count_failed", &0usize);
        ctx.insert("fail_count", &0usize);
        ctx.insert("total_speed_text", "1.2 MB/s");
        ctx.insert(
            "aria2",
            &yunx_downloadd::Aria2StatusInfo {
                running: true,
                version: "1.37".into(),
                port: 6800,
                bin_path: "/usr/bin/aria2c".into(),
                found: true,
            },
        );
        ctx.insert(
            "rows",
            &vec![json!({
                "is_cloud": false,
                "id": 1,
                "name": "test.iso",
                "path": "/downloads/test.iso",
                "source_tag": "ftps",
                "status_group": 1,
                "status_label": "下载中",
                "percent": 42,
                "downloaded_text": "42 MB",
                "total_text": "100 MB",
                "speed_text": "1.2 MB/s",
                "error": "",
            })],
        );
        // #6-web 快捷限速 + #8-web 磁盘徽章（注入 fake 值验证渲染）
        ctx.insert("speed_limit_bytes", &(2i64 * 1048576));
        ctx.insert("speed_limit_mb_text", "2");
        ctx.insert("speed_limit_presets", &speed_limit_presets(2 * 1048576));
        ctx.insert("speed_limit_is_custom", &false);
        ctx.insert("disk_free_text", "磁盘可用 128.4 GB");
        ctx.insert("disk_free_low", &false);
        let dhtml = must_render("downloads.html", &ctx);
        // W3：删除确认弹窗与批量输入区在页面模板中
        assert!(dhtml.contains("del-dl-dialog"), "删除确认弹窗应存在");
        assert!(dhtml.contains("yunxAskDelete"), "删除按钮应挂接确认逻辑");
        assert!(dhtml.contains("yunxDlPollFast"), "智能轮询控制脚本应存在");
        assert!(dhtml.contains("name=\"q\""), "任务名搜索框应存在");
        let phtml = must_render("partials/downloads_panel.html", &ctx);
        assert!(phtml.contains("yunxAskDelete"), "任务行删除按钮应挂接确认逻辑");
        assert!(phtml.contains("data-active-count"), "面板根节点应携带 data-active-count 供前端轮询调速");
        assert!(!phtml.contains("重试失败"), "无失败任务时不应出现重试失败按钮");
        // #6-web 快捷限速控制栏：档位齐全、当前档位高亮、指向新路由
        assert!(phtml.contains("/api/downloads/speed-limit"), "限速档位按钮应指向新路由");
        let mb_s = |n: &str| {
            let raw = format!("{n} MB/s");
            let esc = format!("{n} MB&#x2F;s");
            phtml.contains(&raw) || phtml.contains(&esc)
        };
        assert!(phtml.contains("不限"), "限速档位应包含 不限");
        for n in ["2", "5", "10"] {
            assert!(mb_s(n), "限速档位应包含 {n} MB/s");
        }
        assert!(phtml.contains("btn-primary"), "当前命中的档位应高亮（btn-primary）");
        assert!(phtml.contains("id=\"speed-limit-current\""), "应显示当前限速状态");
        // #8-web 磁盘可用空间徽章
        assert!(phtml.contains("磁盘可用 128.4 GB"), "磁盘徽章应显示可用空间");
        assert!(phtml.contains("id=\"disk-free-badge\""), "磁盘徽章应带稳定节点 id");
        let ok_badge_line = phtml
            .lines()
            .find(|l| l.contains("id=\"disk-free-badge\""))
            .expect("磁盘徽章节点应存在");
        assert!(!ok_badge_line.contains("badge-warning"), "非低空间场景不应高亮警告");
        // 低空间场景：<5GiB 高亮 warning
        ctx.insert("disk_free_text", "磁盘可用 2.0 GB");
        ctx.insert("disk_free_low", &true);
        let lowhtml = must_render("partials/downloads_panel.html", &ctx);
        assert!(lowhtml.contains("磁盘可用 2.0 GB"), "低空间徽章文本应渲染");
        let badge_line = lowhtml
            .lines()
            .find(|l| l.contains("id=\"disk-free-badge\""))
            .expect("磁盘徽章节点应存在");
        assert!(badge_line.contains("badge-warning"), "低空间徽章应高亮 warning：{badge_line}");
        // 自定义限速值回显
        ctx.insert("speed_limit_bytes", &1572864i64);
        ctx.insert("speed_limit_mb_text", "1.5");
        ctx.insert("speed_limit_presets", &speed_limit_presets(1572864));
        ctx.insert("speed_limit_is_custom", &true);
        let custom_html = must_render("partials/downloads_panel.html", &ctx);
        assert!(
            custom_html.contains("1.5 MB/s") || custom_html.contains("1.5 MB&#x2F;s"),
            "自定义限速值应显示实际 MB/s"
        );
        assert!(custom_html.contains("自定义"), "自定义限速应给出提示");
        ctx.insert("speed_limit_bytes", &(2i64 * 1048576));
        ctx.insert("speed_limit_mb_text", "2");
        ctx.insert("speed_limit_presets", &speed_limit_presets(2 * 1048576));
        ctx.insert("speed_limit_is_custom", &false);
        ctx.insert("disk_free_text", "磁盘可用 128.4 GB");
        ctx.insert("disk_free_low", &false);

        // 失败任务场景：重试失败按钮可见、计数徽标渲染
        ctx.insert("count_all", &1usize);
        ctx.insert("count_active", &0usize);
        ctx.insert("count_done", &0usize);
        ctx.insert("count_failed", &1usize);
        ctx.insert("fail_count", &1usize);
        ctx.insert(
            "rows",
            &vec![json!({
                "is_cloud": false,
                "id": 9,
                "name": "bad.iso",
                "path": "/downloads/bad.iso",
                "source_tag": "aria2",
                "status_group": 4,
                "status_label": "失败",
                "percent": 0,
                "downloaded_text": "0 B",
                "total_text": "—",
                "speed_text": "—",
                "error": "HTTP 404",
            })],
        );
        let fhtml = must_render("partials/downloads_panel.html", &ctx);
        assert!(fhtml.contains("重试失败"), "存在失败任务时应出现重试失败按钮");
        assert!(fhtml.contains("retry_failed"), "重试失败按钮应指向 retry_failed 动作");
        assert!(fhtml.contains("全部 1") || fhtml.contains("全部(1)"), "筛选标签应带真实计数");
        assert!(fhtml.contains("复制错误"), "失败任务行应提供复制错误按钮");
        assert!(fhtml.contains("yunxCopyErr"), "复制错误按钮应挂接安全复制函数");

        // 已完成任务行应展示本地路径并提供「复制路径」
        ctx.insert(
            "rows",
            &vec![json!({
                "is_cloud": false,
                "id": 10,
                "name": "ok.iso",
                "path": "/downloads/ok.iso",
                "source_tag": "aria2",
                "status_group": 3,
                "status_label": "已完成",
                "percent": 100,
                "downloaded_text": "10 MB",
                "total_text": "10 MB",
                "speed_text": "—",
                "error": "",
            })],
        );
        let done_html = must_render("partials/downloads_panel.html", &ctx);
        assert!(done_html.contains("复制路径"), "已完成任务行应提供复制路径按钮");
        assert!(
            done_html.contains("/downloads/ok.iso") || done_html.contains("&#x2F;downloads&#x2F;ok.iso"),
            "已完成任务行应展示本地路径"
        );

        // 带搜索词渲染：筛选链接与动作回包都应保留 q
        ctx.insert("q", "bad");
        let qhtml = must_render("partials/downloads_panel.html", &ctx);
        assert!(qhtml.contains("q=bad"), "筛选标签链接应保留搜索词 q");
        assert!(qhtml.contains("&quot;bad&quot;") || qhtml.contains("\"bad\""), "动作按钮 hx-vals 应携带 q");
        ctx.insert("q", "");

        // drive.html
        let mut ctx = make_base("drive");
        ctx.insert("active_platform", "quark");
        ctx.insert(
            "platforms",
            &vec![json!({ "key": "quark", "name": "夸克网盘", "short": "夸克", "logged": true })],
        );
        let drive_page_html = must_render("drive.html", &ctx);
        assert!(drive_page_html.contains("data-drive-plat=\"quark\""), "网盘平台按钮应携带 data-drive-plat");
        assert!(drive_page_html.contains("yunxDriveSetActivePlatform"), "切平台按钮应同步高亮状态");

        // partials/drive_files.html with real share_files_json output
        let sample_files = vec![
            yunx_core::ShareFile {
                fid: "d1".into(),
                fname: "Movies".into(),
                fsize: 0,
                isdir: true,
                fid_token: "".into(),
                modify_time: "".into(),
                source_fid: "".into(),
            },
            yunx_core::ShareFile {
                fid: "f1".into(),
                fname: "movie.mkv".into(),
                fsize: 2048,
                isdir: false,
                fid_token: "tok123".into(),
                modify_time: "1786063494742".into(),
                source_fid: "".into(),
            },
        ];
        let mut dctx = TeraCtx::new();
        dctx.insert("platform", "quark");
        dctx.insert("platform_name", "夸克网盘");
        dctx.insert("dir_fid", "d2");
        dctx.insert("quota_text", "10 GB / 100 GB");
        let nav_crumbs: Vec<(String, String)> =
            vec![("d1".into(), "影视".into()), ("d2".into(), "纪录片".into())];
        dctx.insert("crumbs", &nav_crumbs);
        dctx.insert("crumb_navs", &crumb_navs(&nav_crumbs));
        dctx.insert("path_json", &crumbs_to_json(&nav_crumbs));
        dctx.insert("parent_path", &crumbs_to_json(&nav_crumbs[..1]));
        dctx.insert("error", &Option::<String>::None);
        dctx.insert("files", &share_files_json(&sample_files));
        let dhtml = must_render("partials/drive_files.html", &dctx);
        // 修改时间列：毫秒时间戳归一为年月日时分秒，空值渲染「—」
        assert!(dhtml.contains("修改时间"), "文件表应有修改时间列");
        assert!(!dhtml.contains("1786063494742"), "原始毫秒时间戳不得直接渲染");
        let expect_mtime = chrono::DateTime::from_timestamp_millis(1_786_063_494_742)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        assert!(dhtml.contains(&expect_mtime), "修改时间应渲染为 {expect_mtime}");
        assert!(dhtml.contains("—"), "无时间条目应渲染占位符");
        assert!(dhtml.contains("data-sort-col=\"name\""), "文件名表头应可点击排序");
        assert!(dhtml.contains("data-sort-col=\"size\""), "大小表头应可点击排序");
        assert!(dhtml.contains("data-sort-col=\"mtime\""), "修改时间表头应可点击排序");
        assert!(dhtml.contains("yunxDriveSort('name')"), "文件名表头应绑定自然排序事件");
        assert!(dhtml.contains(&format!("data-mtime=\"{expect_mtime}\"")), "文件行应输出归一排序时间戳");
        assert!(dhtml.contains("data-isdir=\"1\""), "目录行应输出目录标记供排序置顶");
        assert!(dhtml.contains("tok123"));
        assert!(dhtml.contains("根目录"), "面包屑应提供返回根目录入口");
        assert!(dhtml.contains("影视"), "面包屑应渲染上级目录名");
        assert!(dhtml.contains("纪录片"), "面包屑应渲染当前目录名");
        assert!(dhtml.contains("yunxDriveRename"), "任务行应提供重命名按钮");
        assert!(dhtml.contains("yunxDriveShare"), "任务行应提供分享按钮");
        assert!(dhtml.contains("hx-confirm"), "云盘删除按钮应带二次确认");
        // #8-web 批量下载：非目录行复选框 + 表头全选 + 批量按钮 + 平台标记
        assert!(dhtml.contains("data-platform=\"quark\""), "根卡片应输出当前平台供批量下载取值");
        assert!(dhtml.contains("id=\"drive-sel-all\""), "表头应有全选复选框");
        assert!(dhtml.contains("drive-sel\"") || dhtml.contains("drive-sel "), "非目录文件行应有复选框");
        assert!(dhtml.contains("批量下载已选"), "应有批量下载按钮");
        assert!(dhtml.contains("/api/drive/download-batch"), "批量按钮应指向新路由");
        assert!(dhtml.contains("yunxDriveBatchVals"), "批量按钮应挂接 selection 组装函数");
        assert!(dhtml.contains("id=\"drive-filter-input\""), "网盘列表应提供客户端筛选框");
        assert!(dhtml.contains("id=\"drive-count-text\""), "网盘列表应展示项目计数");

        // partials/drive_files.html 的 share_view 分支（POST /api/drive/share 的回包卡）
        let mut sctx2 = TeraCtx::new();
        sctx2.insert("share_view", &true);
        sctx2.insert("share_error", &Option::<String>::None);
        sctx2.insert("share_url", "https://pan.quark.cn/s/abc123");
        sctx2.insert("share_title", "分享标题");
        sctx2.insert("share_passcode", "x9k2");
        sctx2.insert("share_copy_all", "https://pan.quark.cn/s/abc123\n提取码：x9k2");
        let shhtml = must_render("partials/drive_files.html", &sctx2);
        assert!(shhtml.contains("pan.quark.cn"), "分享结果卡应展示链接（斜杠被 Tera 转义为 &#x2F; 属预期）");
        assert!(shhtml.contains("提取码"));
        assert!(shhtml.contains("复制链接"));
        assert!(shhtml.contains("一键复制"));
        // share_view 错误分支
        let mut sctx3 = TeraCtx::new();
        sctx3.insert("share_view", &true);
        sctx3.insert("share_error", "缺少文件 ID，无法创建分享");
        let sherr = must_render("partials/drive_files.html", &sctx3);
        assert!(sherr.contains("缺少文件 ID"));

        // video.html (+ partials/video_result.html)
        let mut vctx = make_base("video");
        vctx.insert("prefill_url", "https://www.bilibili.com/video/BV1test");
        let vhtml = must_render("video.html", &vctx);
        assert!(vhtml.contains("BV1test"), "视频页应预填 URL 查询参数");
        let mut vrctx = TeraCtx::new();
        vrctx.insert("error", &Option::<String>::None);
        vrctx.insert("url", "https://www.bilibili.com/video/BV1xx");
        vrctx.insert("mode", "merge");
        vrctx.insert("default_dir", "/downloads");
        vrctx.insert(
            "video",
            &json!({
                "platform": "BILIBILI",
                "title": "示例视频",
                "author": "UP",
                "content": "简介",
                "publishTime": "2026-01-01",
                "qualities": vec![yunx_core::VideoQuality { id: "80".into(), label: "1080P".into() }],
                "medias": vec![json!({ "media_type": "video", "url": "https://x/v.mp4", "label": "1080P", "isHls": false, "size_text": "10 MB" })],
            }),
        );
        must_render("partials/video_result.html", &vrctx);

        // accounts.html (+ partials/accounts_list.html) with real CliDownloadEntry & AccountEntry
        let mut actx = make_base("accounts");
        actx.insert(
            "cdp_cloud_platforms",
            &vec![json!({ "key": "quark", "name": "夸克网盘" })],
        );
        actx.insert(
            "cdp_video_platforms",
            &vec![json!({ "key": "BILIBILI", "name": "哔哩哔哩" })],
        );
        actx.insert(
            "cli_downloads",
            &vec![crate::config::CliDownloadEntry {
                name: "yunx-cli".into(),
                path: std::path::PathBuf::from("/tmp/yunx-cli"),
                size: 1024,
                size_text: "1.0 KB".into(),
            }],
        );
        actx.insert(
            "cloud_accounts",
            &vec![yunx_core::AccountEntry {
                platform: "quark".into(),
                id: "u1".into(),
                nickname: "张三".into(),
                remark: "".into(),
                is_primary: true,
                updated_at: 0,
            }],
        );
        actx.insert(
            "video_accounts",
            &vec![yunx_core::VideoAccount {
                platform: "BILIBILI".into(),
                id: "b1".into(),
                nickname: "B站号".into(),
                is_primary: true,
                remark: "".into(),
            }],
        );
        let ahtml = must_render("accounts.html", &actx);
        assert!(ahtml.contains("1.0 KB"));
        must_render("partials/accounts_list.html", &actx);

        // settings.html with real AppSettings, Plugin, BookmarkItem
        let mut sctx = make_base("settings");
        sctx.insert("settings", &yunx_core::AppSettings::default());
        sctx.insert("speed_limit_mb", "0");
        sctx.insert("download_dir", "/downloads");
        sctx.insert("aria2_ok", &true);
        sctx.insert("aria2_path_val", "/usr/bin/aria2-next");
        sctx.insert("ffmpeg_ok", &true);
        sctx.insert("ffmpeg_path_val", "/usr/bin/ffmpeg");
        sctx.insert("ffplay_ok", &true);
        sctx.insert("ffplay_path_val", "/usr/bin/ffplay");
        sctx.insert("browser_ok", &true);
        sctx.insert("browser_path_val", "/usr/bin/chromium");
        sctx.insert(
            "plugins",
            &vec![yunx_pluginsys::Plugin {
                id: "p1".into(),
                name: "dytt8899".into(),
                namespace: "ns".into(),
                version: "1.0".into(),
                matches: vec!["*://dytt8899.com/*".into()],
                enabled: true,
                file: "dytt8899.user.js".into(),
                source: String::new(),
            }],
        );
        let sample_bookmarks = vec![yunx_core::BookmarkItem {
            id: 1,
            link: "https://example.com".into(),
            title: String::new(),
            platform: "quark".into(),
            pwd: "abcd".into(),
            category: "分享".into(),
            create_time: 0,
        }];
        sctx.insert("bookmarks", &sample_bookmarks);
        sctx.insert("bookmarks_total", &sample_bookmarks.len());
        sctx.insert("bookmarks_filtered_count", &sample_bookmarks.len());
        sctx.insert(
            "bookmark_cats",
            &bookmark_categories(&sample_bookmarks, ""),
        );
        sctx.insert("bookmark_q", "");
        sctx.insert("bookmark_cat", "");
        let shtml = must_render("settings.html", &sctx);
        assert!(shtml.contains("example.com") && shtml.contains("abcd"));
        // W4：全局下载限速输入框存在且单位为 MB/s
        assert!(shtml.contains("name=\"speed_limit\""), "限速输入框应存在");
        assert!(shtml.contains("MB/s"), "限速输入框应标注 MB/s 单位");
        assert!(shtml.contains("name=\"ffplay_path\""), "ffplay 路径输入框应存在");
        // WebUI 弹窗统一右上角 ✕ 关闭按钮与点击遮罩关闭
        assert!(shtml.contains("yunx-modal-close"), "WebUI 弹窗应含右上角关闭按钮");
        assert!(shtml.contains("modal-backdrop"), "WebUI 弹窗应支持点击遮罩关闭");
        // #7 收藏夹闭环：搜索框 + 分类胶囊 + 手动添加表单 + 行内改分类 + 删除确认 + 去解析透传 pwd
        assert!(shtml.contains("/api/bookmarks/partial"), "收藏夹应含局部搜索路由");
        assert!(shtml.contains("/api/bookmarks/create"), "收藏夹应含手动添加表单路由");
        assert!(shtml.contains("/api/bookmarks/category"), "收藏夹应含行内改分类表单路由");
        assert!(shtml.contains("/api/bookmarks/delete"), "收藏夹应含删除路由");
        assert!(shtml.contains("hx-confirm"), "收藏删除应带二次确认");
        assert!(shtml.contains("pwd=abcd"), "去解析链接应透传提取码 pwd");
        assert!(shtml.contains("id=\"bookmarks-box\""), "收藏夹局部容器应存在");

        // partials/bookmarks_list.html 独立渲染 + 空筛选态
        let mut bctx = TeraCtx::new();
        bctx.insert("bookmarks", &sample_bookmarks);
        bctx.insert("bookmarks_total", &1usize);
        bctx.insert("bookmarks_filtered_count", &1usize);
        bctx.insert("bookmark_cats", &bookmark_categories(&sample_bookmarks, "分享"));
        bctx.insert("bookmark_q", "");
        bctx.insert("bookmark_cat", "分享");
        let bhtml = must_render("partials/bookmarks_list.html", &bctx);
        assert!(bhtml.contains("收藏夹（1）"));
        assert!(bhtml.contains("example.com"));
        assert!(bhtml.contains("btn-primary"), "当前分类胶囊应高亮");
        let mut bempty = TeraCtx::new();
        bempty.insert("bookmarks", &Vec::<yunx_core::BookmarkItem>::new());
        bempty.insert("bookmarks_total", &0usize);
        bempty.insert("bookmarks_filtered_count", &0usize);
        bempty.insert(
            "bookmark_cats",
            &bookmark_categories(&sample_bookmarks, ""),
        );
        bempty.insert("bookmark_q", "nomatch");
        bempty.insert("bookmark_cat", "");
        let ehtml = must_render("partials/bookmarks_list.html", &bempty);
        assert!(ehtml.contains("没有匹配的收藏条目"), "筛选无结果应展示空态");

        // partials/remote_login_status.html (all 3 states)
        for (st, msg) in [
            ("pending", ""),
            ("success", "授权成功"),
            ("failed", "已过期"),
        ] {
            let mut rctx = TeraCtx::new();
            rctx.insert("state", st);
            rctx.insert("token", "tok");
            rctx.insert("platform", "quark");
            rctx.insert("cmd_local", "./yunx-cli remote-login ...");
            rctx.insert("cmd_oneliner", "curl ...");
            rctx.insert("message", msg);
            must_render("partials/remote_login_status.html", &rctx);
        }

        // partials/dir_picker.html
        let mut pctx = TeraCtx::new();
        pctx.insert("target", "resolve-save-dir");
        pctx.insert("current", "/downloads");
        pctx.insert("parent", &Some("/".to_string()));
        pctx.insert("error", &Option::<String>::None);
        pctx.insert(
            "entries",
            &vec![crate::path_guard::DirEntryInfo {
                name: "movies".into(),
                path: "/downloads/movies".into(),
            }],
        );
        must_render("partials/dir_picker.html", &pctx);

        // partials/resolve_result.html (share, github, plugin with omitted optional fields, magnet, video_redirect, message, history, error)
        let mut rctx = TeraCtx::new();
        rctx.insert("error", &Option::<String>::None);
        rctx.insert("kind", "share");
        rctx.insert("raw_url", "https://pan.quark.cn/s/abc");
        rctx.insert("pwd", "1234");
        rctx.insert("save_dir", "/downloads");
        rctx.insert("crumbs", &vec![("d1".to_string(), "目录".to_string())]);
        rctx.insert(
            "detail",
            &yunx_core::ShareDetail {
                ok: true,
                error: None,
                platform: "quark".into(),
                title: "分享标题".into(),
                share_id: "abc".into(),
                guest: true,
                dir_fid: "0".into(),
                files: sample_files.clone(),
            },
        );
        rctx.insert("files", &share_files_json(&sample_files));
        let share_res_html = must_render("partials/resolve_result.html", &rctx);
        assert!(share_res_html.contains("id=\"share-sel-all\""), "分享结果表应支持全选");
        assert!(share_res_html.contains("id=\"share-filter-input\""), "分享结果表应提供筛选框");
        assert!(share_res_html.contains("data-sort-th=\"name\""), "分享结果表应支持表头排序");
        assert!(share_res_html.contains("⬆ 上级"), "分享子目录应提供返回上级按钮");

        let mut p_res = TeraCtx::new();
        p_res.insert("error", &Option::<String>::None);
        p_res.insert("kind", "plugin");
        p_res.insert("plugin_name", "dytt8899");
        p_res.insert("save_dir", "/downloads");
        p_res.insert(
            "plugin",
            &yunx_pluginsys::ParseResult {
                ok: true,
                title: String::new(), // omitted by skip_serializing_if
                links: vec![yunx_pluginsys::Link {
                    url: "magnet:?xt=urn:btih:123".into(),
                    name: String::new(),
                    size: String::new(),
                }],
                error: String::new(),
            },
        );
        must_render("partials/resolve_result.html", &p_res);

        let mut g_res = TeraCtx::new();
        g_res.insert("error", &Option::<String>::None);
        g_res.insert("kind", "github");
        g_res.insert("save_dir", "/downloads");
        g_res.insert("github", &json!({ "repo": "a/b", "tag": "v1.0", "assets": [{ "name": "app.tar.gz", "url": "https://x/a", "size_text": "5 MB" }] }));
        must_render("partials/resolve_result.html", &g_res);

        let mut m_res = TeraCtx::new();
        m_res.insert("error", &Option::<String>::None);
        m_res.insert("kind", "magnet");
        m_res.insert("save_dir", "/downloads");
        m_res.insert("magnet", &json!({ "resolveId": "r1", "name": "tor", "files": [{ "index": 0, "path": "a.mp4", "size_text": "50 MB" }] }));
        must_render("partials/resolve_result.html", &m_res);

        for kind in ["video_redirect", "message", "history"] {
            let mut kctx = TeraCtx::new();
            kctx.insert("error", &Option::<String>::None);
            kctx.insert("kind", kind);
            kctx.insert("message", "已提交");
            must_render("partials/resolve_result.html", &kctx);
        }
        let mut vr_redir = TeraCtx::new();
        vr_redir.insert("error", &Option::<String>::None);
        vr_redir.insert("kind", "video_redirect");
        vr_redir.insert("raw_url", "https://www.bilibili.com/video/BV1xx?p=2");
        let vr_redir_html = must_render("partials/resolve_result.html", &vr_redir);
        assert!(vr_redir_html.contains("/video?url="), "视频跳转链接应携带原始 URL 参数");
        let mut ectx = TeraCtx::new();
        ectx.insert("error", "出错了");
        must_render("partials/resolve_result.html", &ectx);
    }

    #[test]
    fn cred_export_schema_compatible_with_cli() {
        let raw = r#"{"format":"yunx-cred-v1","platform":"quark","isVideo":false,"newAccount":true,"credential":"__pus=x","createdAt":123}"#;
        let parsed: CredentialExportFile = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed.format, CRED_EXPORT_FORMAT);
        assert_eq!(parsed.platform, "quark");
        assert!(parsed.new_account);
    }

    #[test]
    fn download_rows_sort_active_paused_failed_then_done_desc_id() {
        let mut rows = vec![
            json!({"id": 1, "status_group": 3}),
            json!({"id": 5, "status_group": 1}),
            json!({"id": 3, "status_group": 4}),
            json!({"id": 2, "status_group": 2}),
            json!({"id": 7, "status_group": 1}),
            json!({"id": 4, "status_group": 3}),
            json!({"id": 6, "status_group": 2}),
        ];
        sort_download_rows(&mut rows);
        let got: Vec<(i64, i64)> = rows
            .iter()
            .map(|r| {
                (
                    r["status_group"].as_i64().unwrap_or(0),
                    r["id"].as_i64().unwrap_or(0),
                )
            })
            .collect();
        // 下载中(1) → 暂停(2) → 失败(4) → 已完成(3)，同组 ID 倒序
        assert_eq!(
            got,
            vec![(1, 7), (1, 5), (2, 6), (2, 2), (4, 3), (3, 4), (3, 1)]
        );
    }

    #[test]
    fn speed_limit_mb_text_trims_trailing_zeros() {
        assert_eq!(speed_limit_mb_text(0), "0");
        assert_eq!(speed_limit_mb_text(-5), "0");
        assert_eq!(speed_limit_mb_text(1048576), "1");
        assert_eq!(speed_limit_mb_text(1572864), "1.5");
        assert_eq!(speed_limit_mb_text(2097152), "2");
        assert_eq!(speed_limit_mb_text(104857), "0.1");
    }

    /// 网盘面包屑链路解析：path(JSON) 优先，cf/cn 重复键兜底，脏段过滤
    #[test]
    fn drive_crumbs_parse_prefers_json_path_and_filters_dirty_segments() {
        let cf = vec!["d1".to_string(), "".to_string(), "d2".to_string()];
        let cn = vec!["影视".to_string(), "脏段".to_string(), "纪录片".to_string()];
        let crumbs = parse_drive_crumbs("", &cf, &cn);
        assert_eq!(
            crumbs,
            vec![
                ("d1".to_string(), "影视".to_string()),
                ("d2".to_string(), "纪录片".to_string())
            ]
        );
        // path JSON 优先（hx-vals 按钮通道）
        let crumbs2 = parse_drive_crumbs(r#"[["d9","新目录"]]"#, &cf, &cn);
        assert_eq!(crumbs2, vec![("d9".to_string(), "新目录".to_string())]);
        // 非法 JSON 落回 cf/cn
        let crumbs3 = parse_drive_crumbs("not-json", &cf, &cn);
        assert_eq!(crumbs3.len(), 2);
    }

    /// 面包屑导航解析：链尾 fid 即当前目录；无链路时显式 dir_fid 兜底，缺省根 "0"
    #[test]
    fn resolve_drive_nav_tail_wins_then_explicit_fid_then_root() {
        let cf = vec!["d1".to_string(), "d2".to_string()];
        let cn = vec!["a".to_string(), "b".to_string()];
        let (dir, crumbs) = resolve_drive_nav("whatever", "", &cf, &cn);
        assert_eq!(dir, "d2");
        assert_eq!(crumbs.len(), 2);
        let (dir2, crumbs2) = resolve_drive_nav("d7", "", &[], &[]);
        assert_eq!(dir2, "d7");
        assert!(crumbs2.is_empty());
        let (dir3, _) = resolve_drive_nav("  ", "", &[], &[]);
        assert_eq!(dir3, "0");
        // 逐级 crumb_navs：第 i 项 path 截断到第 i 层
        let navs = crumb_navs(&crumbs);
        assert_eq!(navs.len(), 2);
        assert_eq!(navs[0]["path"].as_str().unwrap(), r#"[["d1","a"]]"#);
        assert_eq!(
            navs[1]["path"].as_str().unwrap(),
            r#"[["d1","a"],["d2","b"]]"#
        );
    }

    /// #8-web 磁盘可用空间格式化纯函数：GB/MB 换算、None 态与 <5GiB 低空间标志
    #[test]
    fn disk_free_format_and_low_threshold() {
        const GIB: u64 = 1024 * 1024 * 1024;
        const MIB: u64 = 1024 * 1024;
        assert_eq!(fmt_disk_free(Some(128 * GIB)), "磁盘可用 128.0 GB");
        // 128.4 GiB 近似：137_868_410_163 字节 → 128.4 GB
        assert_eq!(
            fmt_disk_free(Some(137_868_410_163)),
            "磁盘可用 128.4 GB"
        );
        assert_eq!(fmt_disk_free(Some(512 * MIB)), "磁盘可用 512.0 MB");
        assert_eq!(fmt_disk_free(Some(1536 * MIB)), "磁盘可用 1.5 GB");
        assert_eq!(fmt_disk_free(Some(2048)), "磁盘可用 2.0 KB");
        assert_eq!(fmt_disk_free(Some(0)), "磁盘可用 0 B");
        assert_eq!(fmt_disk_free(None), "磁盘可用空间未知");

        assert!(disk_free_is_low(Some(0)), "0 字节应视为低空间");
        assert!(disk_free_is_low(Some(4 * GIB)), "4 GiB < 5 GiB 应告警");
        assert!(!disk_free_is_low(Some(5 * GIB)), "恰好 5 GiB 不告警");
        assert!(!disk_free_is_low(Some(128 * GIB)));
        assert!(!disk_free_is_low(None), "未知状态不误报低空间");
    }

    /// #6-web 快捷限速预设高亮与自定义值判定
    #[test]
    fn speed_limit_presets_highlight_active_and_custom() {
        let unlimited = speed_limit_presets(0);
        assert_eq!(unlimited.len(), 4);
        assert_eq!(unlimited[0]["label"], "不限");
        assert_eq!(unlimited[0]["active"], true);
        assert!(unlimited[1..].iter().all(|p| p["active"] == false));
        assert!(!speed_limit_is_custom(0));

        let two = speed_limit_presets(2 * 1048576);
        assert_eq!(two[1]["label"], "2 MB/s");
        assert_eq!(two[1]["active"], true);
        assert_eq!(two[0]["active"], false);
        assert!(!speed_limit_is_custom(2 * 1048576));

        let custom_bytes = 3 * 1048576 / 2; // 1.5 MB/s
        let custom = speed_limit_presets(custom_bytes);
        assert!(custom.iter().all(|p| p["active"] == false), "自定义值不应命中任何预设");
        assert!(speed_limit_is_custom(custom_bytes));
        assert_eq!(speed_limit_mb_text(custom_bytes), "1.5");
    }

    /// #7 收藏筛选纯函数：分类精确匹配 + 标题/链接大小写不敏感搜索
    #[test]
    fn filter_bookmarks_matches_case_insensitively_and_by_category() {
        let all = vec![
            yunx_core::BookmarkItem {
                id: 1,
                link: "https://pan.quark.cn/s/Alpha".into(),
                title: "电影合集".into(),
                platform: "quark".into(),
                pwd: "1234".into(),
                category: "影视".into(),
                create_time: 1,
            },
            yunx_core::BookmarkItem {
                id: 2,
                link: "https://pan.baidu.com/s/Beta".into(),
                title: "工具软件".into(),
                platform: "baidu".into(),
                pwd: "".into(),
                category: "工具".into(),
                create_time: 2,
            },
        ];
        assert_eq!(filter_bookmarks(&all, "", "").len(), 2);
        assert_eq!(filter_bookmarks(&all, "alpha", "").len(), 1);
        assert_eq!(filter_bookmarks(&all, "ALPHA", "").len(), 1);
        assert_eq!(filter_bookmarks(&all, "工具", "").len(), 1);
        assert_eq!(filter_bookmarks(&all, "", "影视").len(), 1);
        assert_eq!(filter_bookmarks(&all, "", "影视")[0].id, 1);
        assert!(filter_bookmarks(&all, "nomatch", "").is_empty());
        assert!(filter_bookmarks(&all, "", "不存在").is_empty());
        // 分类胶囊：全部 + 去重有序分类
        let cats = bookmark_categories(&all, "影视");
        assert_eq!(cats.len(), 3);
        assert_eq!(cats[0]["label"], "全部");
        assert_eq!(cats[0]["count"], 2);
        assert_eq!(cats[0]["active"], false);
        assert_eq!(cats[1]["label"], "影视");
        assert_eq!(cats[1]["active"], true);
    }

    /// #2 流式下载 ETag 协商匹配与派生稳定性
    #[test]
    fn file_etag_and_if_none_match_matching() {
        let etag = file_etag(4096, 1_700_000_000);
        assert!(etag.starts_with('"') && etag.ends_with('"'));
        assert_ne!(etag, file_etag(4097, 1_700_000_000));
        assert_ne!(etag, file_etag(4096, 1_700_000_001));

        let mut headers = HeaderMap::new();
        assert!(!etag_matches(&headers, &etag));
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&etag).unwrap());
        assert!(etag_matches(&headers, &etag));
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_str("*").unwrap());
        assert!(etag_matches(&headers, &etag));
        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&format!("W/{etag}")).unwrap(),
        );
        assert!(etag_matches(&headers, &etag));
        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("\"stale\""),
        );
        assert!(!etag_matches(&headers, &etag));
    }
}
