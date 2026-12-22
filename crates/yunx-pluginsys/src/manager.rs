use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rquickjs::{Context, Function, Runtime};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::dom::{DOM_PRELUDE_JS, DomStore};
use crate::fetch::{FetchResult, http_fetch_with_options};

pub const PLUGIN_DIR_NAME: &str = "plugins";
const BUILTIN_DYTT_JS: &str = include_str!("../../../plugins/dytt8899.user.js");
const BUILTIN_DEVELOP_MD: &str = include_str!("../../../plugins/DEVELOP.md");

pub type FetcherFn = Arc<dyn Fn(&str) -> Result<FetchResult, String> + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plugin {
    pub id: String,
    pub name: String,
    pub namespace: String,
    pub version: String,
    #[serde(rename = "match")]
    pub matches: Vec<String>,
    pub enabled: bool,
    pub file: String,
    #[serde(skip)]
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Link {
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub size: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ParseResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

pub struct Manager {
    data_dir: PathBuf,
    fetcher: FetcherFn,
    ignore_ssl: Arc<AtomicBool>,
    timeout: Duration,
}

impl Manager {
    pub fn new(data_dir: PathBuf) -> Self {
        let ignore_ssl = Arc::new(AtomicBool::new(false));
        let ssl_c = ignore_ssl.clone();
        let mgr = Self {
            data_dir,
            fetcher: Arc::new(move |url| {
                http_fetch_with_options(url, ssl_c.load(Ordering::Relaxed))
            }),
            ignore_ssl,
            timeout: Duration::from_secs(30),
        };
        mgr.install_builtins();
        mgr
    }

    pub fn set_ignore_ssl(&self, ignore: bool) {
        self.ignore_ssl.store(ignore, Ordering::Relaxed);
    }

    pub fn set_fetcher(&mut self, fetcher: FetcherFn) {
        self.fetcher = fetcher;
    }

    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    pub fn plugin_dir(&self) -> PathBuf {
        self.data_dir.join(PLUGIN_DIR_NAME)
    }

    fn install_builtins(&self) {
        let dir = self.plugin_dir();
        let dev_dst = dir.join("DEVELOP.md");
        if !dev_dst.exists() {
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(&dev_dst, BUILTIN_DEVELOP_MD);
        }
        let js_dst = dir.join("dytt8899.user.js");
        let off_dst = dir.join("dytt8899.user.js.off");
        if !js_dst.exists() && !off_dst.exists() {
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(&js_dst, BUILTIN_DYTT_JS);
        }
    }

    pub fn list(&self) -> (Vec<Plugin>, Vec<String>) {
        let dir = self.plugin_dir();
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return (Vec::new(), Vec::new());
        };
        let mut plugins = Vec::new();
        let mut warnings = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let fname = entry.file_name().to_string_lossy().into_owned();
            let (enabled, id_opt) = if let Some(stem) = fname.strip_suffix(".user.js") {
                (true, Some(stem.to_string()))
            } else if let Some(stem) = fname.strip_suffix(".user.js.off") {
                (false, Some(stem.to_string()))
            } else {
                (false, None)
            };
            let Some(id) = id_opt else { continue };
            match std::fs::read_to_string(&path) {
                Ok(source) => match parse_plugin_meta(&id, &source, &path, enabled) {
                    Ok(p) => plugins.push(p),
                    Err(e) => warnings.push(format!("{fname}: {e}")),
                },
                Err(e) => warnings.push(format!("{fname}: 读取失败: {e}")),
            }
        }
        plugins.sort_by(|a, b| a.id.cmp(&b.id));
        (plugins, warnings)
    }

    pub fn install(&self, id: &str, content: &str) -> Result<Plugin, String> {
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Err("插件内容为空".to_string());
        }
        let temp_id = if id.trim().is_empty() {
            extract_meta_values(trimmed, "name")
                .into_iter()
                .next()
                .unwrap_or_else(|| "plugin".to_string())
        } else {
            id.trim().to_string()
        };
        let safe_id = sanitize_id(&temp_id);
        let dir = self.plugin_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建插件目录失败: {e}"))?;
        let dst = dir.join(format!("{safe_id}.user.js"));
        let plugin = parse_plugin_meta(&safe_id, content, &dst, true)?;
        let _ = std::fs::remove_file(dir.join(format!("{safe_id}.user.js.off")));
        std::fs::write(&dst, content).map_err(|e| format!("写入插件失败: {e}"))?;
        Ok(plugin)
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<(), String> {
        let dir = self.plugin_dir();
        let on_path = dir.join(format!("{id}.user.js"));
        let off_path = dir.join(format!("{id}.user.js.off"));
        if enabled {
            if off_path.exists() {
                std::fs::rename(&off_path, &on_path)
                    .map_err(|e| format!("启用插件失败: {e}"))?;
            } else if !on_path.exists() {
                return Err(format!("插件不存在: {id}"));
            }
        } else if on_path.exists() {
            std::fs::rename(&on_path, &off_path)
                .map_err(|e| format!("禁用插件失败: {e}"))?;
        } else if !off_path.exists() {
            return Err(format!("插件不存在: {id}"));
        }
        Ok(())
    }

    pub fn delete(&self, id: &str) -> Result<(), String> {
        let dir = self.plugin_dir();
        let on_path = dir.join(format!("{id}.user.js"));
        let off_path = dir.join(format!("{id}.user.js.off"));
        let mut removed = false;
        if on_path.exists() {
            std::fs::remove_file(&on_path).map_err(|e| format!("删除插件失败: {e}"))?;
            removed = true;
        }
        if off_path.exists() {
            std::fs::remove_file(&off_path).map_err(|e| format!("删除插件失败: {e}"))?;
            removed = true;
        }
        if !removed {
            return Err(format!("插件不存在: {id}"));
        }
        Ok(())
    }

    pub fn parse(&self, plugin_id: &str, url: &str) -> Result<ParseResult, String> {
        let (plugins, _) = self.list();
        let plugin = plugins
            .into_iter()
            .find(|p| p.id == plugin_id)
            .ok_or_else(|| format!("插件不存在: {plugin_id}"))?;
        if !plugin.enabled {
            return Err(format!("插件已禁用: {plugin_id}"));
        }
        self.exec_plugin(&plugin, url)
    }

    fn exec_plugin(&self, plugin: &Plugin, url: &str) -> Result<ParseResult, String> {
        let rt = Runtime::new().map_err(|e| format!("初始化 JS 引擎失败: {e}"))?;
        let started = Instant::now();
        let limit = self.timeout;
        rt.set_interrupt_handler(Some(Box::new(move || started.elapsed() > limit)));

        let ctx = Context::full(&rt).map_err(|e| format!("创建 JS 上下文失败: {e}"))?;
        let dom = Arc::new(Mutex::new(DomStore::new()));
        let fetcher = self.fetcher.clone();
        let pid = plugin.id.clone();

        let raw_json: String = ctx.with(|js| -> Result<String, String> {
            let globals = js.globals();

            let d1 = dom.clone();
            globals
                .set(
                    "__dom_parse",
                    Function::new(js.clone(), move |html: String| -> i32 {
                        d1.lock().unwrap_or_else(|e| e.into_inner()).parse(&html)
                    })
                    .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;

            let d2 = dom.clone();
            globals
                .set(
                    "__dom_query",
                    Function::new(js.clone(), move |h: i32, sel: String| -> Vec<i32> {
                        d2.lock().unwrap_or_else(|e| e.into_inner()).query(h, &sel)
                    })
                    .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;

            let d3 = dom.clone();
            globals
                .set(
                    "__dom_text",
                    Function::new(js.clone(), move |h: i32| -> Option<String> {
                        d3.lock().unwrap_or_else(|e| e.into_inner()).text(h)
                    })
                    .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;

            let d4 = dom.clone();
            globals
                .set(
                    "__dom_html",
                    Function::new(js.clone(), move |h: i32| -> Option<String> {
                        d4.lock().unwrap_or_else(|e| e.into_inner()).html(h)
                    })
                    .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;

            let d5 = dom.clone();
            globals
                .set(
                    "__dom_attr",
                    Function::new(js.clone(), move |h: i32, name: String| -> Option<String> {
                        d5.lock().unwrap_or_else(|e| e.into_inner()).attr(h, &name)
                    })
                    .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;

            let d6 = dom.clone();
            globals
                .set(
                    "__dom_tag",
                    Function::new(js.clone(), move |h: i32| -> Option<String> {
                        d6.lock().unwrap_or_else(|e| e.into_inner()).tag(h)
                    })
                    .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;

            let d7 = dom.clone();
            globals
                .set(
                    "__dom_title",
                    Function::new(js.clone(), move |h: i32| -> String {
                        d7.lock().unwrap_or_else(|e| e.into_inner()).title(h)
                    })
                    .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;

            globals
                .set(
                    "__yunx_fetch_raw",
                    Function::new(js.clone(), move |target: String| -> String {
                        match fetcher(&target) {
                            Ok(r) => serde_json::to_string(&r).unwrap_or_else(|_| "{}".to_string()),
                            Err(e) => json!({ "status": 0, "headers": {}, "body": "", "error": e })
                                .to_string(),
                        }
                    })
                    .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;

            globals
                .set(
                    "__yunx_log_raw",
                    Function::new(js.clone(), move |msg: String| {
                        eprintln!("[pluginsys] [{pid}] {msg}");
                    })
                    .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;

            let loc_json = json!({ "href": url }).to_string();
            js.eval::<(), _>(format!("var location = {loc_json};"))
                .map_err(|e| format!("初始化 location 失败: {e}"))?;
            js.eval::<(), _>(DOM_PRELUDE_JS)
                .map_err(|e| format!("加载 DOM 预置层失败: {e}"))?;
            js.eval::<(), _>(plugin.source.as_str())
                .map_err(|e| format!("插件脚本语法/执行错误: {e}"))?;

            let url_lit = serde_json::to_string(url).unwrap_or_else(|_| "\"\"".to_string());
            let call_js = format!(
                "(function(){{ if (typeof yunx_parse !== 'function') return JSON.stringify({{ok:false,error:'缺少 yunx_parse(url) 函数'}}); var r = yunx_parse({url_lit}); return typeof r === 'string' ? r : JSON.stringify(r); }})()"
            );
            js.eval::<String, _>(call_js)
                .map_err(|e| format!("执行 yunx_parse 失败: {e}"))
        })?;

        let mut res: ParseResult = serde_json::from_str(&raw_json)
            .map_err(|e| format!("插件返回值不是合法 JSON: {e} ({raw_json})"))?;
        res.links.retain(|l| is_allowed_download_link(&l.url));
        Ok(res)
    }
}

fn is_allowed_download_link(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("magnet:")
        || lower.starts_with("ftp://")
        || lower.starts_with("ftps://")
        || lower.starts_with("sftp://")
        || lower.starts_with("ed2k:")
        || lower.starts_with("thunder://")
        || lower.starts_with("flashget://")
        || lower.starts_with("qqdl://")
        || lower.contains(".torrent")
}

fn parse_plugin_meta(id: &str, source: &str, path: &Path, enabled: bool) -> Result<Plugin, String> {
    let name = extract_meta_values(source, "name")
        .into_iter()
        .next()
        .ok_or_else(|| "缺少 @name 元数据".to_string())?;
    let mut matches = extract_meta_values(source, "match");
    matches.extend(extract_meta_values(source, "include"));
    if matches.is_empty() {
        return Err("缺少 @match 元数据".to_string());
    }
    let namespace = extract_meta_values(source, "namespace")
        .into_iter()
        .next()
        .unwrap_or_default();
    let version = extract_meta_values(source, "version")
        .into_iter()
        .next()
        .unwrap_or_else(|| "0.0.0".to_string());
    Ok(Plugin {
        id: id.to_string(),
        name,
        namespace,
        version,
        matches,
        enabled,
        file: path.to_string_lossy().into_owned(),
        source: source.to_string(),
    })
}

fn extract_meta_values(source: &str, key: &str) -> Vec<String> {
    let mut in_block = false;
    let mut out = Vec::new();
    let prefix = format!("@{key}");
    for line in source.lines() {
        let t = line.trim();
        if t.contains("==UserScript==") {
            in_block = true;
            continue;
        }
        if t.contains("==/UserScript==") {
            break;
        }
        if !in_block {
            continue;
        }
        let body = t.trim_start_matches("//").trim();
        if let Some(rest) = body.strip_prefix(&prefix)
            && rest.starts_with(char::is_whitespace)
        {
            let val = rest.trim();
            if !val.is_empty() {
                out.push(val.to_string());
            }
        }
    }
    out
}

fn sanitize_id(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = s.trim_matches('-');
    if trimmed.is_empty() {
        "plugin".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn glob_match(pattern: &str, url: &str) -> bool {
    let pat = pattern.as_bytes();
    let txt = url.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < txt.len() {
        if pi < pat.len() && (pat[pi] == b'*') {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if pi < pat.len() && pat[pi].eq_ignore_ascii_case(&txt[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::decode_to_utf8;
    use std::collections::HashMap;

    #[test]
    fn parses_dytt_utf8_and_gb2312() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = Manager::new(dir.path().to_path_buf());
        let html_utf8 = include_str!("../testdata/dytt.html").to_string();
        let html_gb = decode_to_utf8(
            include_bytes!("../testdata/dytt_gb2312.html"),
            "text/html; charset=gb2312",
        );

        let u_clone = html_utf8.clone();
        mgr.set_fetcher(Arc::new(move |_| {
            Ok(FetchResult {
                status: 200,
                headers: HashMap::new(),
                body: u_clone.clone(),
            })
        }));
        let r1 = mgr
            .parse("dytt8899", "https://www.dytt8899.com/i/119283.html")
            .unwrap();
        assert!(r1.ok, "utf8 failed: {:?}", r1);
        assert!(!r1.title.is_empty());
        assert!(!r1.links.is_empty());

        let g_clone = html_gb.clone();
        mgr.set_fetcher(Arc::new(move |_| {
            Ok(FetchResult {
                status: 200,
                headers: HashMap::new(),
                body: g_clone.clone(),
            })
        }));
        let r2 = mgr
            .parse("dytt8899", "https://www.dytt8899.com/i/119283.html")
            .unwrap();
        assert!(r2.ok, "gb2312 failed: {:?}", r2);
        assert!(!r2.links.is_empty());
    }

    #[test]
    fn timeout_interrupts_infinite_loop() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = Manager::new(dir.path().to_path_buf());
        mgr.set_timeout(Duration::from_millis(120));
        let script = r#"
// ==UserScript==
// @name Loop Test
// @match *://loop.test/*
// ==/UserScript==
function yunx_parse(url) { while (true) {} }
"#;
        let p = mgr.install("loop-test", script).unwrap();
        let res = mgr.parse(&p.id, "https://loop.test/x");
        assert!(res.is_err(), "infinite loop must be interrupted");
    }

    #[test]
    fn manage_enable_disable_delete() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = Manager::new(dir.path().to_path_buf());
        let (list, _) = mgr.list();
        assert!(list.iter().any(|p| p.id == "dytt8899" && p.enabled));
        mgr.set_enabled("dytt8899", false).unwrap();
        let (list, _) = mgr.list();
        assert!(list.iter().any(|p| p.id == "dytt8899" && !p.enabled));
        mgr.set_enabled("dytt8899", true).unwrap();
        mgr.delete("dytt8899").unwrap();
        let (list, _) = mgr.list();
        assert!(!list.iter().any(|p| p.id == "dytt8899"));
    }
}
