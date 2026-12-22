use std::path::{Component, Path, PathBuf};

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirEntryInfo {
    pub name: String,
    pub path: String,
}

/// Validates and resolves a requested save directory against an optional `download_root` jail.
/// Rejects `..` traversal components and ensures the resolved path stays inside `download_root`.
pub fn resolve_safe_save_dir(
    requested: &str,
    download_root: Option<&Path>,
    fallback_default: &str,
) -> Result<String, String> {
    let trimmed = requested.trim();
    if let Some(root) = download_root {
        let root_canon = canonical_or_create(root)?;
        let candidate = if trimmed.is_empty() {
            root_canon.clone()
        } else {
            let p = Path::new(trimmed);
            if has_parent_dir(p) {
                return Err("路径不允许包含 '..'".to_string());
            }
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                root_canon.join(p)
            }
        };
        let resolved = canonical_prefix(&candidate, &root_canon)?;
        if !resolved.starts_with(&root_canon) {
            return Err(format!(
                "不允许写入下载根目录之外: {}",
                root_canon.display()
            ));
        }
        return Ok(resolved.to_string_lossy().into_owned());
    }

    if trimmed.is_empty() {
        return Ok(fallback_default.to_string());
    }
    let p = Path::new(trimmed);
    if has_parent_dir(p) {
        return Err("路径不允许包含 '..'".to_string());
    }
    Ok(trimmed.to_string())
}

pub fn list_subdirs(
    requested: &str,
    download_root: Option<&Path>,
    fallback_default: &str,
) -> Result<(String, Option<String>, Vec<DirEntryInfo>), String> {
    let current = resolve_safe_save_dir(requested, download_root, fallback_default)?;
    let cur_path = PathBuf::from(&current);
    let parent = if let Some(root) = download_root {
        let root_canon = canonical_or_create(root)?;
        cur_path
            .parent()
            .filter(|p| p.starts_with(&root_canon))
            .map(|p| p.to_string_lossy().into_owned())
    } else {
        cur_path.parent().map(|p| p.to_string_lossy().into_owned())
    };

    let mut entries = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&cur_path) {
        for ent in rd.flatten() {
            let p = ent.path();
            if !p.is_dir() {
                continue;
            }
            let name = ent.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            entries.push(DirEntryInfo {
                name,
                path: p.to_string_lossy().into_owned(),
            });
        }
    }
    entries.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok((current, parent, entries))
}

fn has_parent_dir(p: &Path) -> bool {
    p.components().any(|c| matches!(c, Component::ParentDir))
}

fn canonical_or_create(root: &Path) -> Result<PathBuf, String> {
    if !root.exists() {
        std::fs::create_dir_all(root)
            .map_err(|e| format!("创建下载根目录失败({}): {e}", root.display()))?;
    }
    std::fs::canonicalize(root).map_err(|e| format!("解析下载根目录失败: {e}"))
}

fn canonical_prefix(target: &Path, root_canon: &Path) -> Result<PathBuf, String> {
    if target.exists() {
        return std::fs::canonicalize(target).map_err(|e| format!("解析目录失败: {e}"));
    }
    // Walk upward until an existing ancestor is found, canonicalize it, then append missing tail.
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = target;
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            return Ok(root_canon.to_path_buf());
        };
        missing.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return Ok(root_canon.to_path_buf());
        };
        cur = parent;
    }
    let mut out = std::fs::canonicalize(cur).map_err(|e| format!("解析目录失败: {e}"))?;
    for seg in missing.into_iter().rev() {
        out.push(seg);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_download_root_jail_and_blocks_traversal() {
        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join("movies");
        std::fs::create_dir_all(&sub).unwrap();

        let ok = resolve_safe_save_dir("movies/4k", Some(root.path()), "/tmp").unwrap();
        assert!(ok.starts_with(&root.path().canonicalize().unwrap().to_string_lossy().into_owned()));

        assert!(resolve_safe_save_dir("../etc", Some(root.path()), "/tmp").is_err());
        assert!(resolve_safe_save_dir("/etc", Some(root.path()), "/tmp").is_err());

        let (cur, parent, entries) = list_subdirs("", Some(root.path()), "/tmp").unwrap();
        assert!(parent.is_none());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "movies");
        assert_eq!(cur, root.path().canonicalize().unwrap().to_string_lossy());
    }
}
