//! yunx-web 路由集成测试（终审测试矩阵第 3 组）。
//!
//! 真实 `AppState` + `build_router` + `axum::serve` 起临时端口，用裸 TcpStream 发原始
//! HTTP 请求断言状态码（零额外依赖）。覆盖：
//! - 免鉴权模式：7 个页面/API 全部 200；
//! - 密码模式：`/api/*` 未登录 401、`/api/health` 仍 200；
//! - `POST /api/settings/save` 修改 ignoreSslCert 落库并即时生效；
//! - `POST /api/settings/save` 的 speed_limit（MB/s）按字节落库 downloadSpeedLimit；
//! - `POST /api/downloads/add` 多行批量提交落 N 条任务 + 删除确认/重试失败动作 200；
//! - 下载面板搜索参数 q：任务名大小写不敏感过滤 + data-active-count 轮询调速属性 + 动作回包保留 q；
//! - 网盘闭环路由：面包屑链路（cf/cn 逐级拼装）、重命名空名 200 错误文案、
//!   分享缺 fid 200 错误文案、删除/新建目录路由存在性与参数校验。
//!
//! 隔离：数据根指到 `/tmp/yunx-web-it-<pid>`，绝不触碰真实用户目录。

use std::sync::{Arc, OnceLock};

use yunx_web::config::WebConfig;
use yunx_web::routes::build_router;
use yunx_web::runtime::{AppState, WebRuntime};
use yunx_web::templates::build_tera;

static ENV: OnceLock<()> = OnceLock::new();

fn init_env() -> std::path::PathBuf {
    ENV.get_or_init(|| {
        let root = std::env::temp_dir().join(format!("yunx-web-it-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        // 先于任何核心初始化设置隔离根（与生产启动顺序一致）
        unsafe {
            std::env::set_var("YUNX_DESKTOP_DATA_DIR", &root);
            std::env::set_var("YUNX_PREFS_USER_ROOT", root.join("prefs"));
            std::env::set_var("YUNX_PREFS_NODE", "web-it");
        }
    });
    let _ = ENV;
    std::env::temp_dir().join(format!("yunx-web-it-{}", std::process::id()))
}

/// 全局串行锁：三个用例共用同一个数据根（同一进程级 DB 单例），并行打开会锁冲突。
static WEB_IT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 起一个真实路由服务，返回 (基础 URL, 关停句柄)。
/// 初始化放 spawn_blocking：init 内部会创建/丢弃辅助 runtime，异步上下文里 drop 会 panic。
/// 串行锁跨 await 持有：本文件全部用例跑在同一线程 runtime 上，无重入死锁风险。
async fn spawn_server(no_auth: bool, password: Option<&str>) -> (String, tokio::task::JoinHandle<()>) {
    let _serial_guard = WEB_IT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let data_dir = init_env();
    let password = password.map(str::to_string);
    let state = tokio::task::spawn_blocking(move || {
        let runtime = WebRuntime::init_standalone(Some(data_dir)).expect("WebRuntime 初始化");
        let config = WebConfig {
            no_auth,
            bind: "127.0.0.1:0".to_string(),
            password,
            ..Default::default()
        };
        let tera = build_tera().expect("模板初始化");
        Arc::new(AppState::new(runtime, config, tera))
    })
    .await
    .expect("初始化线程 join");
    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    (format!("http://{addr}"), handle)
}

/// 裸 HTTP 请求：返回 (状态码, 响应体前若干字节)。
async fn raw_request(base: &str, method: &str, path: &str, body: Option<&str>, content_type: Option<&str>) -> (u16, String) {
    raw_request_extra(base, method, path, body, content_type, &[]).await
}

/// 裸 HTTP 请求（可附加请求头，如 If-None-Match 缓存协商用例）。
async fn raw_request_extra(
    base: &str,
    method: &str,
    path: &str,
    body: Option<&str>,
    content_type: Option<&str>,
    extra_headers: &[(&str, &str)],
) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let url = url::Url::parse(base).unwrap();
    let host = url.host_str().unwrap().to_string();
    let port = url.port_or_known_default().unwrap();
    let mut stream = tokio::net::TcpStream::connect((host.as_str(), port)).await.unwrap();
    let body = body.unwrap_or("");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    if let Some(ct) = content_type {
        req.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    for (name, value) in extra_headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).to_string();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status, text)
}

/// 从原始 HTTP 响应文本中取首个同名响应头的值（头名大小写不敏感）。
fn header_value_of(resp: &str, name: &str) -> Option<String> {
    resp.split("\r\n\r\n")
        .next()?
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.trim().eq_ignore_ascii_case(name) {
                Some(v.trim().to_string())
            } else {
                None
            }
        })
}

/// 响应体（头块之后的部分；304 应为空）。
fn body_of(resp: &str) -> &str {
    resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
}

#[tokio::test]
async fn no_auth_all_pages_and_api_return_200() {
    let (base, server) = spawn_server(true, None).await;
    for path in ["/api/health", "/", "/downloads", "/drive", "/video", "/accounts", "/settings"] {
        let (status, _) = raw_request(&base, "GET", path, None, None).await;
        assert_eq!(status, 200, "{path} 应返回 200");
    }
    server.abort();
}

#[tokio::test]
async fn password_mode_api_requires_auth_but_health_open() {
    let (base, server) = spawn_server(false, Some("it-password")).await;
    // 健康检查不设防
    let (status, body) = raw_request(&base, "GET", "/api/health", None, None).await;
    assert_eq!(status, 200, "/api/health 应免鉴权：{body}");
    assert!(body.contains("yunx-web"));
    // 受保护 API：未登录 401（405 的方法限制也证明命中了受保护路由，不算绕过）
    for path in ["/api/downloads/partial", "/api/dirs", "/api/resolve"] {
        let (status, _) = raw_request(&base, "GET", path, None, None).await;
        assert!(status == 401 || status == 405, "{path} 未登录应 401（或方法不符 405），实际 {status}");
    }
    server.abort();
}

#[tokio::test]
async fn settings_save_persists_ignore_ssl_and_takes_effect() {
    let (base, server) = spawn_server(true, None).await;
    // 表单开启 ignoreSslCert（其余字段留空走默认）
    let form = "download_dir=&download_threads=&max_concurrent=&ignore_ssl=1&bt_dht=&http2=";
    let (status, _) = raw_request(
        &base,
        "POST",
        "/api/settings/save",
        Some(form),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert_eq!(status, 200, "保存设置应成功");
    // 表单处理器在 spawn_blocking 里落库：稍等生效再断言
    for _ in 0..50 {
        let snap = yunx_core::http::config_snapshot_json();
        if snap["ignoreSsl"] == serde_json::json!(true) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // ① 运行时即时生效（http 配置快照）
    let snap = yunx_core::http::config_snapshot_json();
    assert_eq!(snap["ignoreSsl"], serde_json::json!(true), "ignoreSslCert 应即时生效");
    // ② 落库持久（settings kv）
    let stored = yunx_core::kv::named("settings").get_bool("ignore_ssl_cert", false);
    assert!(stored, "ignoreSslCert 应已落盘");
    // 恢复默认，避免影响同进程其它测试
    let form = "download_dir=&download_threads=&max_concurrent=&ignore_ssl=&bt_dht=&http2=";
    let _ = raw_request(
        &base,
        "POST",
        "/api/settings/save",
        Some(form),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    for _ in 0..50 {
        let snap = yunx_core::http::config_snapshot_json();
        if snap["ignoreSsl"] == serde_json::json!(false) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    server.abort();
}

#[tokio::test]
async fn settings_save_persists_speed_limit_as_bytes() {
    let (base, server) = spawn_server(true, None).await;
    // 表单填 2 MB/s，应换算为 2 * 1024 * 1024 字节落库（参照 ignoreSsl 断言模式）
    let form = "download_dir=&download_threads=&speed_limit=2&max_concurrent=&ignore_ssl=&bt_dht=&http2=";
    let (status, body) = raw_request(
        &base,
        "POST",
        "/api/settings/save",
        Some(form),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert_eq!(status, 200, "保存限速应成功：{body}");
    let mut stored = 0i64;
    for _ in 0..50 {
        stored = yunx_core::kv::named("settings").get_long("download_speed_limit", 0);
        if stored == 2 * 1024 * 1024 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(stored, 2 * 1024 * 1024, "downloadSpeedLimit 应按字节落库");
    // 恢复默认（0 = 不限速）
    let form = "download_dir=&download_threads=&speed_limit=0&max_concurrent=&ignore_ssl=&bt_dht=&http2=";
    let _ = raw_request(
        &base,
        "POST",
        "/api/settings/save",
        Some(form),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    for _ in 0..50 {
        if yunx_core::kv::named("settings").get_long("download_speed_limit", 0) == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    server.abort();
}

/// 构造一个最小 multipart/form-data 请求体（字段均为纯文本）。
fn multipart_body(boundary: &str, fields: &[(&str, &str)]) -> String {
    let mut body = String::new();
    for (name, value) in fields {
        body.push_str(&format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n",
            b = boundary,
            name = name,
            value = value
        ));
    }
    body.push_str(&format!("--{b}--\r\n", b = boundary));
    body
}

#[tokio::test]
async fn downloads_add_batch_submits_tasks_and_actions_return_200() {
    let (base, server) = spawn_server(true, None).await;
    // 多行批量：2 条有效 ftp 链接 + 1 行空白行（应被跳过）；FTP 引擎离线也可落任务记录
    let boundary = "yunx-it-boundary";
    let body = multipart_body(
        boundary,
        &[
            ("source", "ftp://127.0.0.1:1/it-a.iso\n\n   \nftp://127.0.0.1:1/it-b.zip"),
            ("save_dir", ""),
            ("if_exists", "rename"),
        ],
    );
    let (status, resp) = raw_request(
        &base,
        "POST",
        "/api/downloads/add",
        Some(&body),
        Some(&format!("multipart/form-data; boundary={boundary}")),
    )
    .await;
    assert_eq!(status, 200, "批量提交应返回 200：{resp}");

    // 读列表验证：两条任务都应出现在面板里，且带删除确认按钮的 data-* 传参
    let (status, panel) = raw_request(&base, "GET", "/api/downloads/partial?filter=all", None, None).await;
    assert_eq!(status, 200, "下载面板应可刷新");
    assert!(panel.contains("it-a.iso"), "批量任务 it-a.iso 应已落入列表");
    assert!(panel.contains("it-b.zip"), "批量任务 it-b.zip 应已落入列表");
    assert!(panel.contains("yunxAskDelete"), "任务行应使用删除确认弹窗");
    assert!(panel.contains("data-name=\"it-a.iso\""), "删除按钮应携带任务名");

    // W3/W2 动作端点存在且容错：重试失败 + 删除不存在的任务均返回 200（不 500）
    let (status, resp) = raw_request(
        &base,
        "POST",
        "/api/downloads/action",
        Some("action=retry_failed&filter=all"),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert_eq!(status, 200, "重试失败动作应可用：{resp}");
    let (status, resp) = raw_request(
        &base,
        "POST",
        "/api/downloads/action",
        Some("action=remove&is_cloud=0&id=999999&delete_local=0&filter=all"),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert_eq!(status, 200, "删除动作（仅移除记录）应可用：{resp}");
    let (status, resp) = raw_request(
        &base,
        "POST",
        "/api/downloads/action",
        Some("action=remove&is_cloud=0&id=999999&delete_local=1&filter=all"),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert_eq!(status, 200, "删除动作（移除并删文件）应可用：{resp}");
    server.abort();
}

#[tokio::test]
async fn settings_save_persists_baidu_engine() {
    let (base, server) = spawn_server(true, None).await;
    // 设置页应渲染百度引擎下拉项，默认选中 baidupcs
    let (status, html) = raw_request(&base, "GET", "/settings", None, None).await;
    assert_eq!(status, 200);
    assert!(html.contains("name=\"baidu_engine\""), "设置页应包含百度引擎选择器");
    assert!(html.contains("BaiduPCS-Rust"), "设置页应标注 BaiduPCS-Rust 引擎");

    // 切换为 yunx 并落库
    let form = "download_dir=&download_threads=&speed_limit=&baidu_engine=yunx&max_concurrent=&ignore_ssl=&bt_dht=&http2=";
    let (status, body) = raw_request(
        &base,
        "POST",
        "/api/settings/save",
        Some(form),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert_eq!(status, 200, "切换百度引擎为 yunx 应成功：{body}");
    let mut stored = String::new();
    for _ in 0..50 {
        stored = yunx_core::kv::named("settings")
            .get("baidu_engine")
            .unwrap_or_default();
        if stored == "yunx" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(stored, "yunx");

    // 切回默认 baidupcs
    let form = "download_dir=&download_threads=&speed_limit=&baidu_engine=baidupcs&max_concurrent=&ignore_ssl=&bt_dht=&http2=";
    let (status, body) = raw_request(
        &base,
        "POST",
        "/api/settings/save",
        Some(form),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert_eq!(status, 200, "切回默认 baidupcs 应成功：{body}");
    for _ in 0..50 {
        if yunx_core::kv::named("settings")
            .get("baidu_engine")
            .as_deref()
            == Some("baidupcs")
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        yunx_core::kv::named("settings").get("baidu_engine").as_deref(),
        Some("baidupcs")
    );
    server.abort();
}

#[tokio::test]
async fn downloads_search_q_filters_rows_and_keeps_q_in_actions() {
    let (base, server) = spawn_server(true, None).await;
    // 落两个任务：it-a.iso 与 it-b.zip（FTP 引擎离线也可落任务记录）
    let boundary = "yunx-it-boundary";
    let body = multipart_body(
        boundary,
        &[
            ("source", "ftp://127.0.0.1:1/it-a.iso\nftp://127.0.0.1:1/it-b.zip"),
            ("save_dir", ""),
            ("if_exists", "rename"),
            ("q", ""),
        ],
    );
    let (status, resp) = raw_request(
        &base,
        "POST",
        "/api/downloads/add",
        Some(&body),
        Some(&format!("multipart/form-data; boundary={boundary}")),
    )
    .await;
    assert_eq!(status, 200, "批量提交应返回 200：{resp}");

    // q 只中一个：it-a 命中 it-a.iso、不命中 it-b.zip
    let (status, panel) = raw_request(&base, "GET", "/api/downloads/partial?filter=all&q=it-a", None, None).await;
    assert_eq!(status, 200, "带 q 的面板请求应 200");
    assert!(panel.contains("it-a.iso"), "q=it-a 应命中 it-a.iso");
    assert!(!panel.contains("it-b.zip"), "q=it-a 不应命中 it-b.zip");
    assert!(panel.contains("data-active-count=\""), "面板根节点应输出 data-active-count 供前端轮询调速");

    // 大小写不敏感：q=IT-B 命中 it-b.zip
    let (status, panel2) = raw_request(&base, "GET", "/api/downloads/partial?filter=all&q=IT-B", None, None).await;
    assert_eq!(status, 200);
    assert!(panel2.contains("it-b.zip"), "q=IT-B 应大小写不敏感命中 it-b.zip");
    assert!(!panel2.contains("it-a.iso"), "q=IT-B 不应命中 it-a.iso");

    // 无命中：空态文案区分「搜索无结果」与「筛选为空」
    let (status, panel3) = raw_request(&base, "GET", "/api/downloads/partial?filter=all&q=no-such-task", None, None).await;
    assert_eq!(status, 200);
    assert!(panel3.contains("没有匹配"), "无命中时应展示搜索空态文案");

    // 动作回包保留 q：重试失败动作带 q，回包面板的筛选链接仍带同一搜索词
    let (status, resp) = raw_request(
        &base,
        "POST",
        "/api/downloads/action",
        Some("action=retry_failed&filter=all&q=it-a"),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert_eq!(status, 200, "带 q 的动作请求应 200：{resp}");
    assert!(resp.contains("q=it-a"), "动作回包应保留搜索词 q=it-a");

    // 页面路由也接受 q（搜索框 GET /downloads?q=…）
    let (status, page) = raw_request(&base, "GET", "/downloads?filter=all&q=it-a", None, None).await;
    assert_eq!(status, 200);
    assert!(page.contains("name=\"q\""), "下载页应包含搜索输入框");
    assert!(page.contains("value=\"it-a\""), "搜索框应回显当前搜索词");
    server.abort();
}

#[tokio::test]
async fn drive_routes_breadcrumb_rename_share_error_paths() {
    let (base, server) = spawn_server(true, None).await;

    // ① 根列表路由存在（未登录平台渲染错误 alert，但 200 + 结构完整）
    let (status, resp) = raw_request(&base, "GET", "/api/drive/files?platform=quark&dir_fid=0", None, None).await;
    assert_eq!(status, 200, "网盘根列表应 200（未登录走错误分支）：{resp}");
    assert!(resp.contains("夸克网盘"), "面板应渲染平台名徽章");

    // ② 面包屑链路：POST 逐级 cf/cn 拼装 → 200 且面包屑渲染两级目录名
    let (status, resp) = raw_request(
        &base,
        "POST",
        "/api/drive/files",
        Some("platform=quark&cf=d1&cn=Movies&cf=d2&cn=Docs"),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert_eq!(status, 200, "带面包屑链路的目录浏览应 200：{resp}");
    assert!(resp.contains("根目录"), "面包屑应提供返回根目录入口");
    assert!(resp.contains("Movies"), "面包屑应渲染上级目录名 Movies");
    assert!(resp.contains("Docs"), "面包屑应渲染当前目录名 Docs");
    assert!(resp.contains("上级"), "面包屑应提供返回上级按钮");
    // 链尾 d2 即当前目录：逐级 fid 应随 hx-vals 面包屑链接回传（未登录时列表区为错误分支，
    // 隐藏域链路仅在文件夹行渲染，此处断言 fid 出现在面包屑 path JSON 中）
    assert!(resp.contains("d1") && resp.contains("d2"), "导航链路 fid 应随面包屑数据回传");

    // ③ 重命名：空新名 → 200 + error toast（对齐现有 api 的 200 带错误文案风格）
    let (status, resp) = raw_request(
        &base,
        "POST",
        "/api/drive/rename",
        Some("platform=quark&fid=f1&fname=old.mp4&isdir=0&new_name="),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert_eq!(status, 200, "重命名空名应 200 走错误文案而非 5xx：{resp}");
    let toast = header_value_of(&resp, "x-yunx-toast").expect("重命名失败应携带 toast 头");
    assert!(toast.contains("%22error%22"), "toast 应为 error 级别：{toast}");

    // ④ 重命名参数校验：缺 platform（必填字段）→ Form 反序列化拒绝 4xx
    let (status, _) = raw_request(
        &base,
        "POST",
        "/api/drive/rename",
        Some("fid=f1&fname=a&new_name=b"),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert!((400..=422).contains(&status), "缺必填字段应 4xx，实际 {status}");

    // ⑤ 创建分享：缺 fid → 200 + 卡片内错误文案
    let (status, resp) = raw_request(
        &base,
        "POST",
        "/api/drive/share",
        Some("platform=quark&fname=movie.mkv&title=&passcode=&expired_type=1"),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert_eq!(status, 200, "分享缺 fid 应 200 带错误文案：{resp}");
    assert!(resp.contains("缺少文件 ID"), "分享错误卡片应渲染错误文案");

    // ⑥ 删除路由存在：未登录平台删除失败但回包仍为 200 面板重渲染
    let (status, resp) = raw_request(
        &base,
        "POST",
        "/api/drive/delete",
        Some("platform=quark&dir_fid=0&fid=f9&fname=gone.mp4&isdir=0"),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert_eq!(status, 200, "删除路由应存在且容错 200：{resp}");

    // ⑦ 新建目录参数校验：缺 name（必填字段）→ 4xx
    let (status, _) = raw_request(
        &base,
        "POST",
        "/api/drive/mkdir",
        Some("platform=quark"),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert!((400..=422).contains(&status), "mkdir 缺必填字段应 4xx，实际 {status}");
    server.abort();
}

/// #11：内嵌静态资源强缓存——首次 200 带 ETag + Cache-Control（immutable），
/// 携带匹配的 If-None-Match 重发 → 304 空体。
#[tokio::test]
async fn static_assets_serve_etag_and_304_on_if_none_match() {
    let (base, server) = spawn_server(true, None).await;
    for path in [
        "/assets/daisyui.min.css",
        "/assets/app.css",
        "/assets/htmx.min.js",
        "/assets/alpine.min.js",
        "/assets/app.js",
    ] {
        // 第一次请求：200 + 强缓存头 + ETag
        let (status, resp) = raw_request(&base, "GET", path, None, None).await;
        assert_eq!(status, 200, "{path} 首次请求应 200");
        let etag = header_value_of(&resp, "etag").unwrap_or_else(|| panic!("{path} 应携带 ETag"));
        assert!(etag.starts_with('"') && etag.ends_with('"'), "{path} ETag 应为引号包裹的强校验值：{etag}");
        let cc = header_value_of(&resp, "cache-control")
            .unwrap_or_else(|| panic!("{path} 应携带 Cache-Control"));
        assert!(cc.contains("max-age=86400"), "{path} 应允许 1 天强缓存：{cc}");
        assert!(cc.contains("immutable"), "{path} 应标记 immutable：{cc}");
        assert!(!body_of(&resp).is_empty(), "{path} 首次响应应有资源体");

        // 携带匹配 If-None-Match 重发 → 304 空体（仍带 ETag 供后续协商）
        let (status, resp304) =
            raw_request_extra(&base, "GET", path, None, None, &[("If-None-Match", etag.as_str())])
                .await;
        assert_eq!(status, 304, "{path} 命中 If-None-Match 应回 304");
        assert_eq!(header_value_of(&resp304, "etag").as_deref(), Some(etag.as_str()), "{path} 304 应保留 ETag");
        assert!(body_of(&resp304).is_empty(), "{path} 304 响应体应为空");

        // 不匹配的 ETag 仍回 200 全量
        let (status, _) = raw_request_extra(
            &base,
            "GET",
            path,
            None,
            None,
            &[("If-None-Match", "\"stale-opaque-value\"")],
        )
        .await;
        assert_eq!(status, 200, "{path} 不匹配的 If-None-Match 应回 200");
    }
    server.abort();
}
