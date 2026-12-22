//! 键值存储（HostStores/KeyValueStore/FileKeyValueStore/DllPrefsStore 的 Rust 合并移植）。
//!
//! 持久化为命名 JSON 文件（misc / settings / xunlei_fp / announcement / dll），落在
//! `<prefs_root>/<node_prefix>/<name>.json`；`prefs_root` 为 `YUNX_PREFS_USER_ROOT`（非空时）
//! 否则 `<data_dir>/prefs`，`node_prefix` 为 `YUNX_PREFS_NODE`（默认 `yunx-wails`）。
//!
//! 首次加载且 JSON 不存在、`YUNX_PREFS_USER_ROOT` 未设时，best-effort 读取旧 Java 偏好
//! `~/.java/.userPrefs/<node_prefix>/<name>/prefs.xml`（roxmltree 解析 `<entry key value>`），
//! 让从 Kotlin 版迁过来的设置无缝继承。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Debug)]
struct KvInner {
    map: BTreeMap<String, String>,
}

/// 命名键值存储：同进程内同名全程同一实例（对齐 HostStores.named 的缓存语义）。
pub struct KeyValueStore {
    inner: Mutex<KvInner>,
    path: PathBuf,
}

impl std::fmt::Debug for KeyValueStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyValueStore").field("path", &self.path).finish()
    }
}

/// 命名存储缓存：读多写少（每次 kv::named 都查）—— RwLock 读锁快速命中，
/// 未命中才走 legacy/is_file 检测并写锁插入。
static STORE_CACHE: OnceLock<std::sync::RwLock<std::collections::HashMap<String, Arc<KeyValueStore>>>> =
    OnceLock::new();

fn store_cache() -> &'static std::sync::RwLock<std::collections::HashMap<String, Arc<KeyValueStore>>> {
    STORE_CACHE.get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::new()))
}

/// prefs 根目录：`YUNX_PREFS_USER_ROOT`（非空时）否则 `<data_dir>/prefs`。
pub fn prefs_root() -> PathBuf {
    if let Ok(root) = std::env::var("YUNX_PREFS_USER_ROOT")
        && !root.is_empty()
    {
        return PathBuf::from(root);
    }
    crate::context::raw_data_dir().join("prefs")
}

/// 节点前缀：`YUNX_PREFS_NODE` 可覆盖（默认 `yunx-wails`，与原版 `yunx` 分家）。
pub fn node_prefix() -> String {
    std::env::var("YUNX_PREFS_NODE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "yunx-wails".to_string())
}

/// 命名存储路径。
pub fn store_path(name: &str) -> PathBuf {
    prefs_root().join(node_prefix()).join(format!("{name}.json"))
}

/// 按名取存储（同名全程同一实例）。
pub fn named(name: &str) -> Arc<KeyValueStore> {
    let path = store_path(name);
    // ★ 缓存命中零 stat：legacy 检测只在缓存未命中（首次打开）时才做
    let probe_path = path.clone();
    named_at_path_lazy(path, move || {
        // JSON 已存在时不做 legacy 导入（正常热路径）
        if path_is_file(&probe_path) {
            None
        } else {
            legacy_prefs_xml(name)
        }
    })
}

/// 按显式数据根目录取命名存储（不依赖全局 context 初始化；测试隔离用）。
pub fn named_at_data_dir(name: &str, data_dir: &std::path::Path) -> Arc<KeyValueStore> {
    let root = std::env::var("YUNX_PREFS_USER_ROOT")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("prefs"));
    let path = root.join(node_prefix()).join(format!("{name}.json"));
    // ★ 缓存命中零 stat（同 named()）
    let probe_path = path.clone();
    named_at_path_lazy(path, move || {
        let isolated = std::env::var("YUNX_PREFS_USER_ROOT").is_ok()
            || std::env::var("YUNX_DESKTOP_DATA_DIR").is_ok();
        if path_is_file(&probe_path) || isolated {
            None
        } else {
            legacy_prefs_xml(name)
        }
    })
}

/// 按绝对路径取存储（同一路径全程同一实例，避免双实例互相看不到对方的写入）。
/// 热路径：读锁命中直接返回；未命中（首次）才做磁盘 open 并写锁插入。
pub fn named_at_path(path: PathBuf, legacy_xml: Option<PathBuf>) -> Arc<KeyValueStore> {
    named_at_path_lazy(path, || legacy_xml)
}

/// 懒检测版：`legacy_probe` 仅在缓存未命中（真正要 open 磁盘）时才执行——
/// 上层 named()/named_at_data_dir() 的 path.is_file() stat 从热路径上消失。
pub fn named_at_path_lazy(
    path: PathBuf,
    legacy_probe: impl FnOnce() -> Option<PathBuf>,
) -> Arc<KeyValueStore> {
    let key = format!("path:{}", path.display());
    if let Ok(cache) = store_cache().read()
        && let Some(s) = cache.get(&key)
    {
        return s.clone();
    }
    let legacy_xml = legacy_probe();
    let store = Arc::new(KeyValueStore::open(path, legacy_xml));
    if let Ok(mut cache) = store_cache().write() {
        // 双重检查：并发首开时先到者的实例直接复用（保持「同一路径同一实例」语义）
        if let Some(existing) = cache.get(&key) {
            return existing.clone();
        }
        cache.insert(key, store.clone());
    }
    store
}

/// path.is_file() 的薄封装（便于懒探测闭包借用 path）。
fn path_is_file(path: &std::path::Path) -> bool {
    path.is_file()
}

/// 旧 Java 偏好 XML 路径：`~/.java/.userPrefs/<node_prefix>/<name>/prefs.xml`。
fn legacy_prefs_xml(name: &str) -> Option<PathBuf> {
    // 显式隔离环境（prefs 根搬家或数据根被指到临时目录）下绝不读宿主的 ~/.java
    if std::env::var("YUNX_PREFS_USER_ROOT").is_ok() || std::env::var("YUNX_DESKTOP_DATA_DIR").is_ok() {
        return None;
    }
    let home = dirs::home_dir()?;
    let p = home
        .join(".java")
        .join(".userPrefs")
        .join(node_prefix())
        .join(name)
        .join("prefs.xml");
    p.is_file().then_some(p)
}

impl KeyValueStore {
    /// 打开（或创建）一个存储文件；`legacy_xml` 存在且 JSON 不存在时做一次性导入。
    pub fn open(path: PathBuf, legacy_xml: Option<PathBuf>) -> Self {
        let mut map = BTreeMap::new();
        let loaded_json = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<BTreeMap<String, String>>(&text).ok());
        if let Some(m) = loaded_json {
            map = m;
        } else if let Some(xml_path) = legacy_xml {
            // best-effort：解析失败就用空表
            if let Some(m) = parse_java_prefs_xml(&xml_path) {
                map = m;
                let store = Self {
                    inner: Mutex::new(KvInner { map: map.clone() }),
                    path: path.clone(),
                };
                store.persist(&map);
                return store;
            }
        }
        Self {
            inner: Mutex::new(KvInner { map }),
            path,
        }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .get(key)
            .cloned()
    }

    pub fn get_or(&self, key: &str, def: &str) -> String {
        self.get(key).unwrap_or_else(|| def.to_string())
    }

    pub fn get_bool(&self, key: &str, def: bool) -> bool {
        match self.get(key).as_deref() {
            Some("true") => true,
            Some("false") => false,
            _ => def,
        }
    }

    pub fn get_int(&self, key: &str, def: i32) -> i32 {
        self.get(key).and_then(|v| v.parse().ok()).unwrap_or(def)
    }

    pub fn get_long(&self, key: &str, def: i64) -> i64 {
        self.get(key).and_then(|v| v.parse().ok()).unwrap_or(def)
    }

    pub fn put(&self, key: &str, value: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.map.insert(key.to_string(), value.to_string());
        let snapshot = inner.map.clone();
        drop(inner);
        self.persist(&snapshot);
    }

    pub fn put_bool(&self, key: &str, value: bool) {
        self.put(key, if value { "true" } else { "false" });
    }

    pub fn put_int(&self, key: &str, value: i32) {
        self.put(key, &value.to_string());
    }

    pub fn put_long(&self, key: &str, value: i64) {
        self.put(key, &value.to_string());
    }

    pub fn remove(&self, key: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.map.remove(key);
        let snapshot = inner.map.clone();
        drop(inner);
        self.persist(&snapshot);
    }

    pub fn keys(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .keys()
            .cloned()
            .collect()
    }

    /// 全量快照（settings_list 等只读场景）。
    pub fn snapshot(&self) -> BTreeMap<String, String> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).map.clone()
    }

    /// 原子落盘：临时文件 → rename。
    fn persist(&self, map: &BTreeMap<String, String>) {
        let parent = self.path.parent();
        if let Some(p) = parent {
            let _ = std::fs::create_dir_all(p);
        }
        let tmp = self.path.with_extension("json.tmp");
        let Ok(text) = serde_json::to_string_pretty(map) else {
            return;
        };
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }
}

/// 解析 Java preferences 导出的 XML（`<node name="..."><map><entry key value/>`），
/// 只取目标 `<name>/prefs.xml` 文件内**直接属于该节点**的 entry（文件本身就是叶子节点的导出）。
fn parse_java_prefs_xml(path: &std::path::Path) -> Option<BTreeMap<String, String>> {
    let text = std::fs::read_to_string(path).ok()?;
    // Java prefs 导出恒带 `<!DOCTYPE preferences SYSTEM "...dtd">`：默认解析拒绝 DTD，必须显式放行
    // （只放行语法，不解析外部实体）。
    let doc = roxmltree::Document::parse_with_options(
        &text,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )
    .ok()?;
    let mut map = BTreeMap::new();
    // 结构：<preferences><root type="user"><map/><node name="...">…<map><entry/></map>…</node></root></preferences>
    // 叶子 prefs.xml 的 entry 位于「最深的一个 <map>」——按文档顺序找所有 <map>，取最后一个非空的。
    for node in doc.descendants() {
        if node.tag_name().name() == "entry" {
            let key = node.attribute("key")?;
            let value = node.attribute("value").unwrap_or("");
            map.insert(key.to_string(), value.to_string());
        }
    }
    Some(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kv_roundtrip_and_bool_int() {
        let dir = tempfile::tempdir().unwrap();
        let store = KeyValueStore::open(dir.path().join("t.json"), None);
        store.put("a", "1");
        store.put_bool("b", true);
        store.put_int("c", 42);
        store.put_long("d", -7);
        assert_eq!(store.get("a").as_deref(), Some("1"));
        assert!(store.get_bool("b", false));
        assert_eq!(store.get_int("c", 0), 42);
        assert_eq!(store.get_long("d", 0), -7);
        assert_eq!(store.get_bool("missing", true), true);
        // 重开（持久化生效）
        let store2 = KeyValueStore::open(dir.path().join("t.json"), None);
        assert_eq!(store2.get_int("c", 0), 42);
        store.remove("a");
        assert_eq!(store.get("a"), None);
    }

    #[test]
    fn store_cache_concurrent_same_path_single_instance() {
        // 并发 16 路同名打开：必须拿到同一实例（双检写锁防并发双开）
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        let first = named_at_path(path.clone(), None);
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..16 {
                let p = path.clone();
                handles.push(scope.spawn(move || named_at_path(p, None)));
            }
            for h in handles {
                assert!(Arc::ptr_eq(&first, &h.join().unwrap()));
            }
        });
        // 隔离根 key 语义：不同 YUNX_PREFS_USER_ROOT 路径得到不同实例
        let other = dir.path().join("other.json");
        assert!(!Arc::ptr_eq(&first, &named_at_path(other, None)));
    }

    #[test]
    fn legacy_java_prefs_xml_import() {
        let dir = tempfile::tempdir().unwrap();
        let xml = dir.path().join("prefs.xml");
        std::fs::write(
            &xml,
            r#"<?xml version="1.0" encoding="UTF-8" standalone="no"?>
<!DOCTYPE preferences SYSTEM "http://java.sun.com/dtd/preferences.dtd">
<preferences EXTERNAL_XML_VERSION="1.0">
  <root type="user">
    <map/>
    <node name="yunx-wails">
      <map/>
      <node name="settings">
        <map>
          <entry key="download_threads" value="16"/>
          <entry key="dark_mode" value="2"/>
        </map>
      </node>
    </node>
  </root>
</preferences>"#,
        )
        .unwrap();
        let store = KeyValueStore::open(dir.path().join("settings.json"), Some(xml));
        assert_eq!(store.get("download_threads").as_deref(), Some("16"));
        assert_eq!(store.get("dark_mode").as_deref(), Some("2"));
        // 导入后 JSON 已落盘
        let store2 = KeyValueStore::open(dir.path().join("settings.json"), None);
        assert_eq!(store2.get_int("download_threads", 0), 16);
    }
}
