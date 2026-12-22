use std::path::{Path, PathBuf};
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

    let src_prefs = prefs_user_root().join("yunx");
    let node = prefs_node_name();
    let dst_prefs = prefs_user_root().join(&node);
    if !src_prefs.is_dir() {
        res.prefs_skip_reason = format!("原版 prefs 不存在（源: {}）", src_prefs.display());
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
