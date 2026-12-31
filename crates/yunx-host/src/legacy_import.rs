use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use yunx_core::ImportGate;

const DECISION_MARKER: &str = ".import-decided";
const FILES_DIR_COPY_LIMIT: u64 = 64 << 20;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ImportStatus {
    pub available: bool,
    pub asked: bool,
    pub source_dir: String,
    pub target_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ImportResult {
    pub ok: bool,
    pub imported: bool,
    pub copied: Vec<String>,
    pub skipped_files: Vec<String>,
    pub prefs_copied: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prefs_skip_reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(default)]
    pub partial: bool,
}

pub fn legacy_source_dir() -> PathBuf {
    dirs::home_dir()
        .map(|h| h.join(".yunx-desktop"))
        .unwrap_or_default()
}

pub fn data_dir_target() -> PathBuf {
    crate::hostenv::default_data_dir()
}

fn prefs_user_root() -> PathBuf {
    if let Ok(v) = std::env::var("YUNX_PREFS_USER_ROOT")
        && !v.trim().is_empty()
    {
        return PathBuf::from(v.trim());
    }
    dirs::home_dir()
        .map(|h| h.join(".java").join(".userPrefs"))
        .unwrap_or_default()
}

fn prefs_node_name() -> String {
    std::env::var("YUNX_PREFS_NODE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "yunx-wails".to_string())
}

pub fn legacy_import_status(gate: Option<&ImportGate>) -> ImportStatus {
    let source = legacy_source_dir();
    let target = data_dir_target();
    let asked = target.join(DECISION_MARKER).is_file();
    let available =
        !asked && source.join("yunx.db").is_file() && !target.join("yunx.db").is_file();
    if !available
        && let Some(g) = gate
    {
        g.release();
    }
    ImportStatus {
        available,
        asked,
        source_dir: source.to_string_lossy().into_owned(),
        target_dir: target.to_string_lossy().into_owned(),
    }
}

pub fn arm_import_gate_if_needed(gate: &ImportGate) {
    if legacy_import_status(None).available {
        gate.arm();
    }
}

pub fn legacy_import_decide(do_import: bool, gate: Option<&ImportGate>) -> ImportResult {
    let target = data_dir_target();
    if let Err(e) = std::fs::create_dir_all(&target) {
        return ImportResult {
            ok: false,
            error: format!("创建数据目录失败: {e}"),
            ..Default::default()
        };
    }
    let st = legacy_import_status(gate);
    if !st.available {
        if let Some(g) = gate {
            g.release();
        }
        return ImportResult {
            ok: false,
            error: "当前无可导入数据（原版数据不存在 / 已导入过 / 已决定跳过）".to_string(),
            ..Default::default()
        };
    }
    if !do_import {
        if let Err(e) = write_decision(&target, "skipped") {
            return ImportResult {
                ok: false,
                error: format!("写入决定标记失败: {e}"),
                ..Default::default()
            };
        }
        if let Some(g) = gate {
            g.release();
        }
        return ImportResult {
            ok: true,
            imported: false,
            ..Default::default()
        };
    }

    let source = legacy_source_dir();
    let mut res = run_import(&source, &target);
    if !res.ok {
        res.partial = true;
        return res;
    }
    if let Err(e) = write_decision(&target, &format!("imported from {}", source.display())) {
        res.ok = false;
        res.partial = true;
        res.error = format!("导入完成但写决定标记失败: {e}");
        return res;
    }
    if let Some(g) = gate {
        g.release();
    }
    res.imported = true;
    res
}

fn run_import(source_dir: &Path, target_dir: &Path) -> ImportResult {
    let mut res = ImportResult {
        ok: true,
        ..Default::default()
    };

    for name in ["yunx.db", "yunx.db-wal", "yunx.db-shm", "credential.key"] {
        let src = source_dir.join(name);
        if !src.is_file() {
            continue;
        }
        if let Err(e) = copy_file_atomic(&src, &target_dir.join(name)) {
            res.ok = false;
            res.error = format!("拷贝 {name} 失败: {e}");
            return res;
        }
        res.copied.push(name.to_string());
    }

    if let Err(e) = copy_dir(&source_dir.join("kv"), &target_dir.join("kv"), &mut res, 0) {
        res.ok = false;
        res.error = e;
        return res;
    }
    if let Err(e) = copy_dir(
        &source_dir.join("files"),
        &target_dir.join("files"),
        &mut res,
        FILES_DIR_COPY_LIMIT,
    ) {
        res.ok = false;
        res.error = e;
        return res;
    }

    let node = prefs_node_name();
    // 优先尝试原版 v1.3.5+ 的本地 FilePreferences（<source_dir>/prefs/yunx%2F*.properties，只读、绝不覆盖）
    if let PlistImport::Imported(files) = import_file_preferences(source_dir, target_dir, &node) {
        res.copied.extend(files);
        res.prefs_copied = true;
        return res;
    }

    let src_prefs = prefs_user_root().join("yunx");
    let dst_prefs = prefs_user_root().join(&node);
    if !src_prefs.is_dir() {
        // ~/.java/.userPrefs/yunx 不存在：回退尝试 macOS Java prefs plist（只读、绝不覆盖）
        match import_macos_java_plist(target_dir) {
            PlistImport::Imported(files) => {
                res.copied.extend(files);
                res.prefs_copied = true;
            }
            PlistImport::Skipped(reason) => {
                res.prefs_skip_reason = format!(
                    "原版 prefs 不存在（源: {}）；macOS plist 回退未导入: {reason}",
                    src_prefs.display()
                );
            }
        }
    } else if node == "yunx" {
        res.prefs_skip_reason = "prefs 节点未分离（YUNX_PREFS_NODE=yunx），跳过避免覆盖原版".to_string();
    } else if dst_prefs.read_dir().map(|mut d| d.next().is_some()).unwrap_or(false) {
        res.prefs_skip_reason = format!("目标 prefs 节点已存在且非空: {}", dst_prefs.display());
    } else if let Err(e) = copy_dir(&src_prefs, &dst_prefs, &mut res, 0) {
        res.ok = false;
        res.error = e;
        return res;
    } else {
        res.prefs_copied = true;
    }

    res
}

fn copy_dir(src: &Path, dst: &Path, res: &mut ImportResult, size_limit: u64) -> Result<(), String> {
    if !src.is_dir() {
        return Ok(());
    }
    walk_copy(src, src, dst, res, size_limit)
}

fn walk_copy(
    root: &Path,
    cur: &Path,
    dst_root: &Path,
    res: &mut ImportResult,
    size_limit: u64,
) -> Result<(), String> {
    let entries = std::fs::read_dir(cur).map_err(|e| format!("遍历 {} 失败: {e}", cur.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        let rel = path
            .strip_prefix(root)
            .map_err(|e| e.to_string())?;
        let dst = dst_root.join(rel);
        if meta.is_dir() {
            std::fs::create_dir_all(&dst).map_err(|e| e.to_string())?;
            walk_copy(root, &path, dst_root, res, size_limit)?;
        } else if meta.is_file() {
            if size_limit > 0 && meta.len() > size_limit {
                res.skipped_files
                    .push(format!("{}（超过大小上限）", rel.display()));
                continue;
            }
            copy_file_atomic(&path, &dst)
                .map_err(|e| format!("拷贝 {} 失败: {e}", rel.display()))?;
            res.copied.push(rel.to_string_lossy().into_owned());
        }
    }
    Ok(())
}

fn copy_file_atomic(src: &Path, dst: &Path) -> std::io::Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = dst.with_file_name(format!(
        "{}.import-tmp",
        dst.file_name().unwrap_or_default().to_string_lossy()
    ));
    std::fs::copy(src, &tmp)?;
    std::fs::rename(&tmp, dst)
}

fn write_decision(target: &Path, note: &str) -> std::io::Result<()> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    std::fs::write(
        target.join(DECISION_MARKER),
        format!("decidedAt={ts}\nnote={note}\n"),
    )
}

// ---------------------------------------------------------------------------
// 原版 v1.3.5+ FilePreferences (.properties) 只读导入
// ---------------------------------------------------------------------------

/// 解析 Java `.properties` 文本（支持 `#`/`!` 注释、行尾 `\` 续行、`=`/`:`/空白分隔与常见反转义）。
fn parse_java_properties(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut lines = text.lines().peekable();
    while let Some(first) = lines.next() {
        let mut logical = String::from(first.trim_start());
        if logical.is_empty() || logical.starts_with('#') || logical.starts_with('!') {
            continue;
        }
        // 处理行尾奇数个 `\` 的续行
        while logical.chars().rev().take_while(|&c| c == '\\').count() % 2 == 1 {
            logical.pop();
            if let Some(next) = lines.next() {
                logical.push_str(next.trim_start());
            } else {
                break;
            }
        }
        // 分离 key 与 value（忽略被 `\` 转义的分隔符）
        let chars: Vec<char> = logical.chars().collect();
        let mut sep = None;
        let mut escaped = false;
        for (i, &ch) in chars.iter().enumerate() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if matches!(ch, '=' | ':' | ' ' | '\t') {
                sep = Some(i);
                break;
            }
        }
        let (raw_k, raw_v) = match sep {
            Some(i) => {
                let k: String = chars[..i].iter().collect();
                let mut v_start = i;
                while v_start < chars.len() && matches!(chars[v_start], ' ' | '\t') {
                    v_start += 1;
                }
                if v_start < chars.len() && matches!(chars[v_start], '=' | ':') {
                    v_start += 1;
                }
                while v_start < chars.len() && matches!(chars[v_start], ' ' | '\t') {
                    v_start += 1;
                }
                let v: String = chars[v_start..].iter().collect();
                (k, v)
            }
            None => (logical, String::new()),
        };
        let key = unescape_java_property(&raw_k);
        if !key.is_empty() {
            map.insert(key, unescape_java_property(&raw_v));
        }
    }
    map
}

fn unescape_java_property(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some('f') => out.push('\u{000c}'),
            Some('\\') => out.push('\\'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                if hex.len() == 4
                    && let Ok(code) = u16::from_str_radix(&hex, 16)
                {
                    if (0xD800..=0xDBFF).contains(&code) {
                        // UTF-16 高代理：尝试向前合并紧随的 \uDC00..=\uDFFF 低代理（P2-5）
                        let mut lookahead = chars.clone();
                        if lookahead.next() == Some('\\')
                            && lookahead.next() == Some('u')
                        {
                            let lo_hex: String = lookahead.by_ref().take(4).collect();
                            if lo_hex.len() == 4
                                && let Ok(lo) = u16::from_str_radix(&lo_hex, 16)
                                && (0xDC00..=0xDFFF).contains(&lo)
                                && let Some(decoded) = char::from_u32(
                                    0x10000
                                        + ((((code as u32) - 0xD800) << 10)
                                            | ((lo as u32) - 0xDC00)),
                                )
                            {
                                chars = lookahead;
                                out.push(decoded);
                                continue;
                            }
                        }
                        out.push_str("\\u");
                        out.push_str(&hex);
                    } else if let Some(decoded) = char::from_u32(code as u32) {
                        out.push(decoded);
                    } else {
                        out.push_str("\\u");
                        out.push_str(&hex);
                    }
                } else {
                    out.push_str("\\u");
                    out.push_str(&hex);
                }
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

/// 从 `<source_dir>/prefs/yunx%2F{settings,misc,xunlei_fp}.properties`（兼容未编码子目录）
/// 只读导入到 `<dst_dir>/{name}.json`；绝不覆盖已有目标文件。
fn import_file_preferences(source_dir: &Path, target_dir: &Path, node_prefix: &str) -> PlistImport {
    let src_prefs_dir = source_dir.join("prefs");
    if !src_prefs_dir.is_dir() {
        return PlistImport::Skipped("source prefs directory absent".into());
    }
    let dst_dir = match std::env::var("YUNX_PREFS_USER_ROOT") {
        Ok(root) if !root.trim().is_empty() => PathBuf::from(root).join(node_prefix),
        _ => target_dir.join("prefs").join(node_prefix),
    };
    let mut written = Vec::new();
    for name in PLIST_NODES {
        let encoded = src_prefs_dir.join(format!("yunx%2F{name}.properties"));
        let plain = src_prefs_dir.join("yunx").join(format!("{name}.properties"));
        let src = if encoded.is_file() {
            encoded
        } else if plain.is_file() {
            plain
        } else {
            continue;
        };
        let dst = dst_dir.join(format!("{name}.json"));
        if dst.exists() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&src) else {
            continue;
        };
        let map = parse_java_properties(&text);
        if map.is_empty() {
            continue;
        }
        if let Some(parent) = dst.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return plist_import_outcome(written, format!("创建 prefs 目录失败: {e}"));
        }
        let json_text = serde_json::to_string_pretty(&map).unwrap_or_else(|_| "{}".to_string());
        let tmp = dst.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, json_text).and_then(|_| std::fs::rename(&tmp, &dst)) {
            return plist_import_outcome(written, format!("写入 {name}.json 失败: {e}"));
        }
        written.push(format!("prefs/{node_prefix}/{name}.json"));
    }
    plist_import_outcome(written, "no FilePreferences nodes imported".into())
}

// ---------------------------------------------------------------------------
// macOS Java prefs plist 只读导入（~/.java/.userPrefs/yunx 缺失时的回退源）
// ---------------------------------------------------------------------------

/// macOS Java prefs plist 导入结果。
#[derive(Debug)]
enum PlistImport {
    /// 成功导入 ≥1 个节点（值为写入的目标相对路径列表）
    Imported(Vec<String>),
    /// 未导入任何节点的安全跳过（含原因）
    Skipped(String),
}

/// 源 plist 中要提取的 /yunx 子节点（与 kv.rs 命名存储一致）。
const PLIST_NODES: [&str; 3] = ["settings", "misc", "xunlei_fp"];

/// macOS Java prefs plist 源路径：env `YUNX_MACOS_JAVA_PREFS_PLIST` 覆写（跨平台测试用），
/// 默认 `~/Library/Preferences/com.apple.java.util.prefs.plist`。
fn macos_java_prefs_plist_path() -> PathBuf {
    if let Ok(v) = std::env::var("YUNX_MACOS_JAVA_PREFS_PLIST")
        && !v.trim().is_empty()
    {
        return PathBuf::from(v.trim());
    }
    dirs::home_dir()
        .map(|h| {
            h.join("Library")
                .join("Preferences")
                .join("com.apple.java.util.prefs.plist")
        })
        .unwrap_or_default()
}

/// 只读导入 macOS Java prefs plist 到 `<target>/prefs/<node_prefix>/{settings,misc,xunlei_fp}.json`。
/// 目标 JSON 已存在时**绝不覆盖**；输出格式与 `KeyValueStore::persist` 一致
/// （`BTreeMap<String, String>` 的 pretty JSON）。
fn import_macos_java_plist(target_dir: &Path) -> PlistImport {
    import_macos_java_plist_at(&macos_java_prefs_plist_path(), target_dir, &prefs_node_name())
}

/// 显式路径版（供单测注入 plist 源与目标，不读 env）。
fn import_macos_java_plist_at(plist_path: &Path, target_dir: &Path, node_prefix: &str) -> PlistImport {
    if plist_path.as_os_str().is_empty() || !plist_path.is_file() {
        return PlistImport::Skipped(format!("plist 不存在（{}）", plist_path.display()));
    }
    let raw = match std::fs::read(plist_path) {
        Ok(r) => r,
        Err(e) => return PlistImport::Skipped(format!("读取 plist 失败: {e}")),
    };
    let xml = if raw.starts_with(b"bplist") {
        match binary_plist_to_xml(plist_path) {
            Ok(x) => x,
            Err(e) => return PlistImport::Skipped(e),
        }
    } else {
        match String::from_utf8(raw) {
            Ok(s) => s,
            Err(_) => {
                return PlistImport::Skipped("plist 既非 XML 也非可转换的二进制格式".into())
            }
        }
    };
    let Some(nodes) = parse_java_prefs_plist(&xml) else {
        return PlistImport::Skipped("plist 解析失败（非 Apple XML plist 结构）".into());
    };
    if nodes.is_empty() {
        return PlistImport::Skipped("plist 中无 /yunx 节点".into());
    }
    // 与 kv.rs::prefs_root() 同一语义：YUNX_PREFS_USER_ROOT 非空时写入
    // <YUNX_PREFS_USER_ROOT>/<node_prefix>/，否则 <target_dir>/prefs/<node_prefix>/
    let dst_dir = match std::env::var("YUNX_PREFS_USER_ROOT") {
        Ok(root) if !root.trim().is_empty() => std::path::PathBuf::from(root).join(node_prefix),
        _ => target_dir.join("prefs").join(node_prefix),
    };
    let mut written = Vec::new();
    for name in PLIST_NODES {
        let Some(map) = nodes.get(name) else { continue };
        let dst = dst_dir.join(format!("{name}.json"));
        // 绝不覆盖：仅当目标 .json 不存在才写
        if dst.exists() {
            continue;
        }
        if let Some(parent) = dst.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return plist_import_outcome(written, format!("创建 prefs 目录失败: {e}"));
        }
        // BTreeMap<String,String> 序列化不会失败；仍按原子写（tmp → rename）防半成品
        let text = serde_json::to_string_pretty(map).unwrap_or_else(|_| "{}".to_string());
        let tmp = dst.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &dst)) {
            return plist_import_outcome(written, format!("写入 {name}.json 失败: {e}"));
        }
        written.push(format!("prefs/{node_prefix}/{name}.json"));
    }
    plist_import_outcome(
        written,
        format!("目标 prefs JSON 已全部存在（{}），不覆盖", dst_dir.display()),
    )
}

/// 收尾判定：写入了 ≥1 个节点即 Imported；否则 Skipped（附原因）。
fn plist_import_outcome(written: Vec<String>, skip_reason: String) -> PlistImport {
    if written.is_empty() {
        PlistImport::Skipped(skip_reason)
    } else {
        PlistImport::Imported(written)
    }
}

/// 解析 Apple XML plist，提取 `/yunx/{settings,misc,xunlei_fp}` 子树。
/// 兼容两种布局：
/// - A（规范形态）：`<dict><key>yunx</key><dict><key>settings</key><dict>…`
/// - B（Java on macOS 实际形态）：`<dict><key>/</key><dict><key>yunx/</key><dict>
///   <key>settings/</key><dict>…`（键名可能带尾斜杠，根层级键为 `/`）。
///
/// 键名经 roxmltree 已做 XML 实体反转义（容错）。
fn parse_java_prefs_plist(xml: &str) -> Option<BTreeMap<String, BTreeMap<String, String>>> {
    // Apple XML plist 恒带 <!DOCTYPE plist PUBLIC …>：默认解析拒绝 DTD，必须显式放行
    // （只放行语法，不解析外部实体；同 kv.rs 的 prefs.xml 处理）。
    let doc = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )
    .ok()?;
    let root = doc.root_element();
    let top_dict = if root.tag_name().name() == "plist" {
        root.children()
            .find(|n| n.is_element() && n.tag_name().name() == "dict")?
    } else if root.tag_name().name() == "dict" {
        root
    } else {
        return None;
    };
    let yunx = match find_child_dict(&top_dict, "yunx").or_else(|| {
        // 布局 B：先下钻根节点键 "/"（归一化为空串），再找 "yunx/"
        find_child_dict(&find_child_dict(&top_dict, "")?, "yunx")
    }) {
        Some(d) => d,
        // 合法 plist 但无 /yunx 节点：返回空 map（区别于解析失败的 None，调用方按"无节点"跳过）
        None => return Some(BTreeMap::new()),
    };
    let mut nodes = BTreeMap::new();
    for name in PLIST_NODES {
        let Some(dict) = find_child_dict(&yunx, name) else { continue };
        let mut map = BTreeMap::new();
        for (k, v) in dict_entries(&dict) {
            if let Some(val) = plist_value_to_string(&v) {
                map.insert(k.to_string(), val);
            }
        }
        if !map.is_empty() {
            nodes.insert(name.to_string(), map);
        }
    }
    Some(nodes)
}

/// plist 键名容错：去尾部斜杠（macOS Java 布局键名如 `yunx/`、`settings/`，根键 `/`）。
fn norm_plist_key(s: &str) -> &str {
    s.trim_end_matches('/')
}

/// dict 的 (key, value) 对：遍历子元素，`<key>text</key>` 的下一个元素兄弟即值。
fn dict_entries<'a, 'input>(
    dict: &roxmltree::Node<'a, 'input>,
) -> Vec<(&'a str, roxmltree::Node<'a, 'input>)> {
    let elems: Vec<_> = dict.children().filter(|n| n.is_element()).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < elems.len() {
        if elems[i].tag_name().name() == "key"
            && let Some(text) = elems[i].text()
            && i + 1 < elems.len()
        {
            out.push((text, elems[i + 1]));
            i += 2;
            continue;
        }
        i += 1;
    }
    out
}

/// 在 dict 的键值对里找指定名字（归一化后）的子 dict。
fn find_child_dict<'a, 'input>(
    dict: &roxmltree::Node<'a, 'input>,
    name: &str,
) -> Option<roxmltree::Node<'a, 'input>> {
    dict_entries(dict)
        .into_iter()
        .find(|(k, v)| norm_plist_key(k) == name && v.tag_name().name() == "dict")
        .map(|(_, v)| v)
}

/// plist 标量值转 KV 字符串：`<string>/<integer>/<true/>/<false/>`；其余类型（data/date/数组）跳过。
fn plist_value_to_string(v: &roxmltree::Node) -> Option<String> {
    match v.tag_name().name() {
        // 空 <string/> / <string></string> 的 text() 为 None：按空串保留键，绝不丢
        "string" => Some(v.text().unwrap_or_default().to_string()),
        "integer" => v
            .text()
            .and_then(|t| t.trim().parse::<i64>().ok())
            .map(|n| n.to_string()),
        "true" => Some("true".to_string()),
        "false" => Some("false".to_string()),
        _ => None,
    }
}

/// 二进制 plist（`bplist00` 头）→ XML：只在 macOS 经系统 `/usr/bin/plutil` 只读转换
/// （`-o -` 输出到 stdout，不修改源文件）。
/// 子进程审计：plutil 为无界面 CLI；本函数仅在 macOS 编译（cfg 门控），Windows 的
/// CREATE_NO_WINDOW 红线对它不适用——该分支在 Windows 构建中根本不存在。
#[cfg(target_os = "macos")]
fn binary_plist_to_xml(plist_path: &Path) -> Result<String, String> {
    let out = Command::new("/usr/bin/plutil")
        .args(["-convert", "xml1", "-o", "-"])
        .arg(plist_path)
        .output()
        .map_err(|e| format!("启动 plutil 失败: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "plutil 转换失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    String::from_utf8(out.stdout).map_err(|_| "plutil 输出非 UTF-8".to_string())
}

#[cfg(not(target_os = "macos"))]
fn binary_plist_to_xml(_plist_path: &Path) -> Result<String, String> {
    Err("二进制 plist 仅支持在 macOS 上经 plutil 转换".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 触碰进程级 env（YUNX_MACOS_JAVA_PREFS_PLIST / YUNX_PREFS_USER_ROOT）的测试共用一把锁：
    /// cargo test 并行线程下防止 set/remove 互相踩（曾实际复现：A 设值被 B 的 remove 清掉）。
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn import_flow_and_skip_marker_in_isolated_dir() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join(".yunx-desktop");
        let dst = root.path().join(".yunx-wails");
        std::fs::create_dir_all(src.join("kv")).unwrap();
        std::fs::write(src.join("yunx.db"), b"sqlite-data").unwrap();
        std::fs::write(src.join("kv").join("a.properties"), b"k=v").unwrap();

        let res = run_import(&src, &dst);
        assert!(res.ok, "import failed: {:?}", res.error);
        assert_eq!(std::fs::read(dst.join("yunx.db")).unwrap(), b"sqlite-data");
        assert_eq!(
            std::fs::read(dst.join("kv").join("a.properties")).unwrap(),
            b"k=v"
        );
        // Source must stay intact
        assert!(src.join("yunx.db").is_file());
    }

    /// 布局 A（规范形态）：`<dict><key>yunx</key><dict><key>settings</key><dict>…`。
    const PLIST_LAYOUT_A: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>com.apple.AppleFileServer</key>
    <dict/>
    <key>yunx</key>
    <dict>
        <key>settings</key>
        <dict>
            <key>download_threads</key>
            <string>16</string>
            <key>dark_mode</key>
            <integer>2</integer>
            <key>ignore_ssl</key>
            <true/>
            <key>preview_autoplay</key>
            <false/>
            <key>escaped &amp; key</key>
            <string>escaped value</string>
			<key>empty_string_key</key>
			<string/>
            <key>binary_blob</key>
            <data>AAAA</data>
        </dict>
        <key>misc</key>
        <dict>
            <key>announcement_etag</key>
            <string>abc123</string>
        </dict>
    </dict>
</dict>
</plist>"#;

    /// 布局 B（Java on macOS 实际形态）：键名带尾斜杠、根层级键为 `/`。
    const PLIST_LAYOUT_B: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>/</key>
    <dict>
        <key>other/</key>
        <dict/>
        <key>yunx/</key>
        <dict>
            <key>settings/</key>
            <dict>
                <key>download_threads</key>
                <string>8</string>
                <key>proxy_port</key>
                <integer>7890</integer>
            </dict>
            <key>xunlei_fp/</key>
            <dict>
                <key>fp1</key>
                <string>fp-value</string>
            </dict>
        </dict>
    </dict>
</dict>
</plist>"#;

    #[test]
    fn plist_parse_layout_a_direct_yunx_key() {
        let nodes = parse_java_prefs_plist(PLIST_LAYOUT_A).unwrap();
        let settings = nodes.get("settings").expect("settings 节点");
        assert_eq!(settings.get("download_threads").map(String::as_str), Some("16"));
        assert_eq!(settings.get("dark_mode").map(String::as_str), Some("2"));
        assert_eq!(settings.get("ignore_ssl").map(String::as_str), Some("true"));
        assert_eq!(settings.get("preview_autoplay").map(String::as_str), Some("false"));
        // 键名 XML 实体已反转义（容错）
        assert_eq!(
            settings.get("escaped & key").map(String::as_str),
            Some("escaped value")
        );
        // 非标量类型（data）跳过，不产生半截条目
        assert!(!settings.contains_key("binary_blob"));
        assert_eq!(
            nodes["misc"].get("announcement_etag").map(String::as_str),
            Some("abc123")
        );
        assert!(!nodes.contains_key("xunlei_fp"), "缺失节点不产出空 map");
        // 空 <string/>：text() 为 None 也必须保留键（值为空串），绝不丢
        assert_eq!(
            settings.get("empty_string_key").map(String::as_str),
            Some(""),
            "空 <string/> 不应丢键"
        );
    }

    #[test]
    fn plist_parse_layout_b_java_macos_shape() {
        let nodes = parse_java_prefs_plist(PLIST_LAYOUT_B).unwrap();
        let settings = nodes.get("settings").expect("settings/ 节点（尾斜杠键名）");
        assert_eq!(settings.get("download_threads").map(String::as_str), Some("8"));
        assert_eq!(settings.get("proxy_port").map(String::as_str), Some("7890"));
        assert_eq!(
            nodes["xunlei_fp"].get("fp1").map(String::as_str),
            Some("fp-value")
        );
    }

    #[test]
    fn plist_import_writes_json_only_when_absent() {
        // import_macos_java_plist_at 读 YUNX_PREFS_USER_ROOT 决定写入根：与设置该 env 的测试互斥，
        // 防止并发线程把本测试的写入重定向到对方临时目录（曾实际复现断言错位 + ENOENT）
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        let plist = root.path().join("java.prefs.plist");
        std::fs::write(&plist, PLIST_LAYOUT_A).unwrap();
        let target = root.path().join("target");

        // 首次导入：settings + misc 写入（xunlei_fp 缺失不写）
        match import_macos_java_plist_at(&plist, &target, "yunx-wails") {
            PlistImport::Imported(files) => {
                assert!(files.contains(&"prefs/yunx-wails/settings.json".to_string()));
                assert!(files.contains(&"prefs/yunx-wails/misc.json".to_string()));
                assert!(!files.iter().any(|f| f.contains("xunlei_fp")));
            }
            other => panic!("首次导入应成功: {other:?}"),
        }
        // 输出格式与 KeyValueStore::persist 一致：BTreeMap<String,String> JSON
        let settings_path = target.join("prefs/yunx-wails/settings.json");
        let text = std::fs::read_to_string(&settings_path).unwrap();
        let map: BTreeMap<String, String> = serde_json::from_str(&text).unwrap();
        assert_eq!(map.get("download_threads").map(String::as_str), Some("16"));
        assert_eq!(map.get("ignore_ssl").map(String::as_str), Some("true"));

        // 目标已存在：绝不覆盖（保留用户手工内容）
        std::fs::write(&settings_path, r#"{"kept": "1"}"#).unwrap();
        let misc_path = target.join("prefs/yunx-wails/misc.json");
        std::fs::remove_file(&misc_path).unwrap();
        match import_macos_java_plist_at(&plist, &target, "yunx-wails") {
            PlistImport::Imported(files) => {
                assert_eq!(files, ["prefs/yunx-wails/misc.json".to_string()]);
            }
            other => panic!("部分存在时应只补缺失节点: {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(&settings_path).unwrap(),
            r#"{"kept": "1"}"#,
            "已存在的 settings.json 必须原样保留"
        );
        assert!(misc_path.is_file(), "缺失的 misc.json 应补写");

        // 全部存在：整体跳过
        match import_macos_java_plist_at(&plist, &target, "yunx-wails") {
            PlistImport::Skipped(reason) => assert!(reason.contains("不覆盖")),
            other => panic!("全部存在时应 Skipped: {other:?}"),
        }
    }

    #[test]
    fn plist_import_skips_missing_invalid_and_binary_sources() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");

        // 源文件不存在
        match import_macos_java_plist_at(&root.path().join("nope.plist"), &target, "yunx-wails") {
            PlistImport::Skipped(reason) => assert!(reason.contains("plist 不存在")),
            other => panic!("缺失源应 Skipped: {other:?}"),
        }
        // 非 plist 内容
        let bad = root.path().join("bad.plist");
        std::fs::write(&bad, b"definitely not a plist").unwrap();
        match import_macos_java_plist_at(&bad, &target, "yunx-wails") {
            PlistImport::Skipped(_) => {}
            other => panic!("非法内容应 Skipped: {other:?}"),
        }
        // 合法 plist 但无 /yunx 节点
        let no_yunx = root.path().join("other.plist");
        std::fs::write(
            &no_yunx,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>com.other.app</key><dict><key>a</key><string>b</string></dict></dict></plist>"#,
        )
        .unwrap();
        match import_macos_java_plist_at(&no_yunx, &target, "yunx-wails") {
            PlistImport::Skipped(reason) => assert!(reason.contains("无 /yunx")),
            other => panic!("无 yunx 节点应 Skipped: {other:?}"),
        }
        // 二进制 plist 头：非 macOS 上安全跳过（macOS 上才走 plutil）
        let binp = root.path().join("binary.plist");
        std::fs::write(&binp, b"bplist00\x00\x00").unwrap();
        match import_macos_java_plist_at(&binp, &target, "yunx-wails") {
            PlistImport::Skipped(reason) => {
                if cfg!(target_os = "macos") {
                    assert!(reason.contains("plutil"), "macOS 上应尝试 plutil: {reason}");
                } else {
                    assert!(reason.contains("macOS"));
                }
            }
            other => panic!("二进制 plist 应安全跳过: {other:?}"),
        }
        // 全程未在 target 下产出任何文件
        assert!(!target.join("prefs").exists());
    }

    #[test]
    fn env_overridden_plist_path_is_honored_by_import() {
        // env 变量进程级全局：与其它读写该 env 的测试互斥
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        let plist = root.path().join("envtest.plist");
        std::fs::write(&plist, PLIST_LAYOUT_B).unwrap();
        let target = root.path().join("env-target");
        // SAFETY: 测试进程内短暂设置后立即移除
        unsafe {
            std::env::set_var("YUNX_MACOS_JAVA_PREFS_PLIST", &plist);
        }
        let res = import_macos_java_plist(&target);
        unsafe {
            std::env::remove_var("YUNX_MACOS_JAVA_PREFS_PLIST");
        }
        match res {
            PlistImport::Imported(files) => {
                assert!(files.iter().any(|f| f.contains("settings.json")));
                assert!(target.join("prefs").join("yunx-wails").join("settings.json").is_file());
            }
            other => panic!("env 覆写的 plist 源应被采用: {other:?}"),
        }
    }

    #[test]
    fn run_import_falls_back_to_plist_when_user_prefs_missing() {
        // 与其它读写 YUNX_* env 的测试互斥
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // ~/.java/.userPrefs/yunx 不存在 → 回退 macOS plist：两个 env 都指进临时目录，
        // 测试完全隔离（不依赖也不触碰宿主 ~/.java、~/Library）
        let root = tempfile::tempdir().unwrap();
        let plist = root.path().join("fb.plist");
        std::fs::write(&plist, PLIST_LAYOUT_A).unwrap();
        let fake_user_prefs = root.path().join("fake-user-prefs");
        std::fs::create_dir_all(&fake_user_prefs).unwrap();
        let src = root.path().join(".yunx-desktop");
        let dst = root.path().join(".yunx-wails");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("yunx.db"), b"sqlite-data").unwrap();
        // SAFETY: 测试进程内短暂设置后立即移除
        unsafe {
            std::env::set_var("YUNX_PREFS_USER_ROOT", &fake_user_prefs);
            std::env::set_var("YUNX_MACOS_JAVA_PREFS_PLIST", &plist);
        }
        let res = run_import(&src, &dst);
        unsafe {
            std::env::remove_var("YUNX_PREFS_USER_ROOT");
            std::env::remove_var("YUNX_MACOS_JAVA_PREFS_PLIST");
        }
        assert!(res.ok, "import failed: {:?}", res.error);
        assert!(
            res.prefs_copied,
            "plist 回退成功导入节点应置 prefs_copied: {res:?}"
        );
        // 写入路径与 kv::prefs_root() 同语义：YUNX_PREFS_USER_ROOT 非空时落在该根下
        assert!(
            fake_user_prefs.join("yunx-wails").join("settings.json").is_file(),
            "plist 节点应落到 <YUNX_PREFS_USER_ROOT>/<node>/settings.json（与 kv::prefs_root 一致）"
        );
        assert!(
            !dst.join("prefs").join("yunx-wails").join("settings.json").exists(),
            "设置了独立 prefs 根时不应再写 <target>/prefs"
        );
        assert!(res.prefs_skip_reason.is_empty());
    }

    #[test]
    fn java_properties_parsing_handles_escapes_unicode_and_continuations() {
        let text = "\
# comment
! another comment
dark_mode=2
download_dir=C\\:\\\\Users\\\\demo\\\\Downloads
unicode_name=\\u4e91\\u6790
emoji=\\uD83D\\uDE00
lone=\\uD83D
multi_line=hello \\
  world
key\\=with\\:sep:val\\=ue
";
        let map = parse_java_properties(text);
        assert_eq!(map.get("dark_mode").map(String::as_str), Some("2"));
        assert_eq!(
            map.get("download_dir").map(String::as_str),
            Some("C:\\Users\\demo\\Downloads")
        );
        assert_eq!(map.get("unicode_name").map(String::as_str), Some("云析"));
        assert_eq!(map.get("emoji").map(String::as_str), Some("😀"));
        assert_eq!(map.get("lone").map(String::as_str), Some("\\uD83D"));
        assert_eq!(map.get("multi_line").map(String::as_str), Some("hello world"));
        assert_eq!(map.get("key=with:sep").map(String::as_str), Some("val=ue"));
    }

    #[test]
    fn run_import_prefers_v135_file_preferences_without_overwriting() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        let fake_user_prefs = root.path().join("fake-user-prefs");
        std::fs::create_dir_all(&fake_user_prefs).unwrap();
        let src = root.path().join(".yunx-desktop");
        let dst = root.path().join(".yunx-wails");
        std::fs::create_dir_all(src.join("prefs")).unwrap();
        std::fs::write(src.join("yunx.db"), b"sqlite-data").unwrap();
        std::fs::write(
            src.join("prefs").join("yunx%2Fsettings.properties"),
            "# YunX portable preferences\ndark_mode=1\ndownload_threads=16\n",
        )
        .unwrap();
        std::fs::write(
            src.join("prefs").join("yunx%2Fmisc.properties"),
            "onboarding_shown=true\n",
        )
        .unwrap();
        // 预先写入 misc.json 验证绝不覆盖
        let dst_node = fake_user_prefs.join("yunx-wails");
        std::fs::create_dir_all(&dst_node).unwrap();
        std::fs::write(dst_node.join("misc.json"), r#"{"onboarding_shown":"keep"}"#).unwrap();

        unsafe {
            std::env::set_var("YUNX_PREFS_USER_ROOT", &fake_user_prefs);
        }
        let res = run_import(&src, &dst);
        unsafe {
            std::env::remove_var("YUNX_PREFS_USER_ROOT");
        }
        assert!(res.ok, "import failed: {:?}", res.error);
        assert!(res.prefs_copied);
        let settings_text = std::fs::read_to_string(dst_node.join("settings.json")).unwrap();
        let settings_map: BTreeMap<String, String> = serde_json::from_str(&settings_text).unwrap();
        assert_eq!(settings_map.get("dark_mode").map(String::as_str), Some("1"));
        assert_eq!(settings_map.get("download_threads").map(String::as_str), Some("16"));
        // 原有 misc.json 未被覆盖
        let misc_text = std::fs::read_to_string(dst_node.join("misc.json")).unwrap();
        assert!(misc_text.contains("keep"));
    }
}
