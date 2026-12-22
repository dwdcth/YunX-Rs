use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::aria2::Aria2Status;
use crate::bencode::torrent_info;
pub use crate::bencode::TorrentFile;
use crate::db::{ENGINE_ARIA2, STATUS_PENDING, Task};
use crate::manager::{Manager, SubmitResult};

const MAGNET_RESOLVE_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MagnetInfo {
    pub resolve_id: String,
    pub name: String,
    pub files: Vec<TorrentFile>,
    pub total_length: i64,
    pub single_file: bool,
}

#[derive(Clone)]
struct CacheEntry {
    magnet: String,
    info: MagnetInfo,
    data: Vec<u8>,
    at: Instant,
}

fn cache() -> &'static Mutex<HashMap<String, CacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_put(id: String, entry: CacheEntry) {
    if let Ok(mut m) = cache().lock() {
        m.retain(|_, v| v.at.elapsed() <= Duration::from_secs(600));
        m.insert(id, entry);
    }
}

fn cache_get(id: &str) -> Option<CacheEntry> {
    let m = cache().lock().ok()?;
    let e = m.get(id)?;
    if e.at.elapsed() > Duration::from_secs(600) {
        None
    } else {
        Some(e.clone())
    }
}

pub fn sanitize_magnet(magnet: &str) -> String {
    let Some((prefix, q)) = magnet.split_once('?') else {
        return magnet.to_string();
    };
    let kept: Vec<&str> = q
        .split('&')
        .filter(|kv| !kv.is_empty() && !kv.to_ascii_lowercase().starts_with("tr="))
        .collect();
    if kept.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}?{}", kept.join("&"))
    }
}

pub fn info_hash_of(magnet: &str) -> String {
    let lower = magnet.to_ascii_lowercase();
    let Some(idx) = lower.find("urn:btih:") else {
        return String::new();
    };
    let rest = &magnet[idx + 9..];
    rest.split('&').next().unwrap_or_default().trim().to_string()
}

fn dn_of(magnet: &str) -> String {
    crate::classify::name_from_magnet(magnet)
}

fn meta_ready(st: Option<&Aria2Status>) -> bool {
    let Some(s) = st else { return false };
    if s.status == "complete" && !s.files.is_empty() {
        return true;
    }
    let total: i64 = s.total_length.parse().unwrap_or(0);
    total > 0 && !s.files.is_empty()
}

fn info_from_files(st: &Aria2Status, meta_dir: &Path, magnet: &str) -> Option<MagnetInfo> {
    if st.files.is_empty() {
        return None;
    }
    let prefix = format!("{}/", meta_dir.to_string_lossy().replace('\\', "/"));
    let mut files = Vec::new();
    let mut total = 0i64;
    for (i, f) in st.files.iter().enumerate() {
        if f.path.is_empty() {
            continue;
        }
        let norm = f.path.replace('\\', "/");
        let rel = norm.strip_prefix(&prefix).unwrap_or(&norm);
        if rel.is_empty() || rel.starts_with("../") || rel.starts_with('/') {
            continue;
        }
        let length: i64 = f.length.parse().unwrap_or(0);
        files.push(TorrentFile {
            index: (i + 1) as i32,
            path: rel.to_string(),
            length,
        });
        total += length;
    }
    if files.is_empty() {
        return None;
    }
    if files.len() == 1 && !files[0].path.contains('/') {
        return Some(MagnetInfo {
            resolve_id: String::new(),
            name: files[0].path.clone(),
            files,
            total_length: total,
            single_file: true,
        });
    }
    let root = files[0].path.split('/').next().unwrap_or_default().to_string();
    let same_root = !root.is_empty()
        && files.iter().all(|f| f.path.starts_with(&format!("{root}/")));
    let name = if same_root {
        let strip = format!("{root}/");
        for f in &mut files {
            if let Some(rest) = f.path.strip_prefix(&strip) {
                f.path = rest.to_string();
            }
        }
        root
    } else {
        let dn = dn_of(magnet);
        if dn.is_empty() {
            "未命名种子".to_string()
        } else {
            dn
        }
    };
    Some(MagnetInfo {
        resolve_id: String::new(),
        name,
        files,
        total_length: total,
        single_file: false,
    })
}

impl Manager {
    pub fn magnet_resolve(&self, magnet: &str) -> Result<MagnetInfo, String> {
        let mag = magnet.trim();
        if !mag.to_ascii_lowercase().starts_with("magnet:") {
            return Err("不是磁力链接".to_string());
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let meta_dir = self.data_dir.join("cache").join(format!("magnet-meta-{ts}"));
        std::fs::create_dir_all(&meta_dir).map_err(|e| format!("建元数据目录失败: {e}"))?;

        let opts = json!({
            "dir": meta_dir.to_string_lossy(),
            "follow-torrent": false,
            "auto-file-renaming": false,
            "allow-overwrite": true,
        });
        let gid = self.re_add_magnet(mag, || self.aria2.add_uri(&[mag.to_string()], opts.clone()))?;

        let deadline = Instant::now() + MAGNET_RESOLVE_TIMEOUT;
        let mut last_st: Option<Aria2Status> = None;
        while Instant::now() < deadline {
            if let Ok(st) = self.aria2.tell_status(&gid) {
                if st.status == "error" {
                    let _ = self.aria2.remove(&gid);
                    let msg = if st.error_message.is_empty() {
                        format!("errorCode={}", st.error_code)
                    } else {
                        st.error_message
                    };
                    return Err(format!("元数据获取失败: {msg}"));
                }
                let ready = meta_ready(Some(&st));
                last_st = Some(st);
                if ready {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }

        if !meta_ready(last_st.as_ref()) {
            let _ = self.aria2.remove(&gid);
            return Err("元数据获取超时（3 分钟），磁力可能无源".to_string());
        }
        let st = last_st.unwrap();
        let _ = self.aria2.remove(&gid);
        let hash = info_hash_of(mag);
        let quit_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < quit_deadline {
            if self.aria2.find_by_info_hash(&hash).is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
        }

        let meta_dir_bg = meta_dir.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            let _ = std::fs::remove_dir_all(meta_dir_bg);
        });

        let id = format!("mg{ts}");
        if st.files.len() == 1
            && st.files[0].path.ends_with(".torrent")
            && let Ok(data) = std::fs::read(&st.files[0].path)
            && let Ok((name, files, total)) = torrent_info(&data)
            && !files.is_empty()
        {
            let info = MagnetInfo {
                resolve_id: id.clone(),
                name,
                single_file: files.len() == 1,
                files,
                total_length: total,
            };
            cache_put(
                id,
                CacheEntry {
                    magnet: mag.to_string(),
                    info: info.clone(),
                    data,
                    at: Instant::now(),
                },
            );
            return Ok(info);
        }

        let mut info = info_from_files(&st, &meta_dir, mag)
            .ok_or_else(|| "元数据已获取但文件清单为空".to_string())?;
        info.resolve_id = id.clone();
        cache_put(
            id,
            CacheEntry {
                magnet: mag.to_string(),
                info: info.clone(),
                data: Vec::new(),
                at: Instant::now(),
            },
        );
        Ok(info)
    }

    pub fn magnet_submit(
        &self,
        resolve_id: &str,
        save_dir: &str,
        selected: &[i32],
        new_name: &str,
    ) -> Result<SubmitResult, String> {
        let entry = cache_get(resolve_id)
            .ok_or_else(|| "解析结果已过期（10 分钟），请重新解析".to_string())?;
        let dir = if save_dir.is_empty() {
            self.default_dir()
        } else {
            save_dir.to_string()
        };
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建保存目录失败: {e}"))?;

        let check_cert = if self.ignore_ssl() { "false" } else { "true" };
        let mut opts = json!({ "dir": dir, "check-certificate": check_cert });
        if !selected.is_empty() && selected.len() < entry.info.files.len() {
            let joined = selected
                .iter()
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(",");
            opts["select-file"] = json!(joined);
        }
        let mut display = entry.info.name.clone();
        if entry.info.single_file && !new_name.is_empty() {
            opts["out"] = json!(new_name);
            display = new_name.to_string();
        }

        let gid = if !entry.data.is_empty() {
            let b64 = base64::engine::general_purpose::STANDARD.encode(&entry.data);
            self.re_add_magnet(&entry.magnet, || self.aria2.add_torrent(&b64, opts.clone()))?
        } else {
            self.re_add_magnet(&entry.magnet, || {
                self.aria2.add_uri(&[entry.magnet.clone()], opts.clone())
            })?
        };
        self.apply_options_once();
        let mut t = Task {
            engine: ENGINE_ARIA2.to_string(),
            gid,
            url: entry.magnet,
            name: display.clone(),
            save_dir: dir,
            status: STATUS_PENDING.to_string(),
            ..Default::default()
        };
        self.db.insert_task(&mut t)?;
        Ok(SubmitResult {
            task_id: t.id,
            task_ids: vec![t.id],
            engine: ENGINE_ARIA2.to_string(),
            name: display,
            ..Default::default()
        })
    }

    fn re_add_magnet<F>(&self, magnet: &str, mut add: F) -> Result<String, String>
    where
        F: FnMut() -> Result<String, String>,
    {
        let mut last_err = match add() {
            Ok(g) => return Ok(g),
            Err(e) => e,
        };
        if !last_err.contains("already being downloaded") {
            return Err(last_err);
        }
        let hash = info_hash_of(magnet);
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            let old = self.aria2.find_by_info_hash(&hash);
            if !old.is_empty() {
                let _ = self.aria2.remove(&old);
            } else {
                match add() {
                    Ok(g) => return Ok(g),
                    Err(e) if e.contains("already being downloaded") => last_err = e,
                    Err(e) => return Err(e),
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        Err(last_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_trackers_and_extracts_hash() {
        let m = "magnet:?xt=urn:btih:0123456789ABCDEF&dn=Demo&tr=http://bad1&tr=udp://bad2";
        assert_eq!(
            sanitize_magnet(m),
            "magnet:?xt=urn:btih:0123456789ABCDEF&dn=Demo"
        );
        assert_eq!(info_hash_of(m), "0123456789ABCDEF");
    }
}
