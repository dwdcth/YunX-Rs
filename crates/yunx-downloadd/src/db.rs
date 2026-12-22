use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

pub const STATUS_PENDING: &str = "pending";
pub const STATUS_ACTIVE: &str = "active";
pub const STATUS_PAUSED: &str = "paused";
pub const STATUS_DONE: &str = "done";
pub const STATUS_ERROR: &str = "error";

pub const ENGINE_ARIA2: &str = "aria2";
pub const ENGINE_FTP: &str = "ftp";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: i64,
    pub engine: String,
    pub gid: String,
    pub url: String,
    pub name: String,
    pub save_dir: String,
    pub save_path: String,
    pub size: i64,
    pub downloaded: i64,
    pub progress: i32,
    pub speed: i64,
    pub status: String,
    pub err: String,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Task {
    pub fn is_terminal(&self) -> bool {
        self.status == STATUS_DONE || self.status == STATUS_ERROR
    }
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS normal_task (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    engine     TEXT    NOT NULL DEFAULT '',
    gid        TEXT    NOT NULL DEFAULT '',
    url        TEXT    NOT NULL DEFAULT '',
    name       TEXT    NOT NULL DEFAULT '',
    save_dir   TEXT    NOT NULL DEFAULT '',
    save_path  TEXT    NOT NULL DEFAULT '',
    size       INTEGER NOT NULL DEFAULT 0,
    downloaded INTEGER NOT NULL DEFAULT 0,
    progress   INTEGER NOT NULL DEFAULT 0,
    speed      INTEGER NOT NULL DEFAULT 0,
    status     TEXT    NOT NULL DEFAULT 'pending',
    err        TEXT    NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_normal_task_created ON normal_task(created_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_normal_task_engine_status ON normal_task(engine, status);
"#;

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub struct Db {
    conn: std::sync::Mutex<Connection>,
}

impl Db {
    pub fn open(data_dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(data_dir).map_err(|e| format!("创建数据目录失败: {e}"))?;
        let db_path = data_dir.join("downloads.db");
        let conn = Connection::open(&db_path).map_err(|e| format!("打开任务库失败: {e}"))?;
        conn.execute_batch(
            "PRAGMA busy_timeout=5000; PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;",
        )
        .map_err(|e| format!("配置 SQLite PRAGMA 失败: {e}"))?;
        conn.execute_batch(SCHEMA)
            .map_err(|e| format!("建表失败: {e}"))?;
        Ok(Self {
            conn: std::sync::Mutex::new(conn),
        })
    }

    pub fn insert_task(&self, t: &mut Task) -> Result<(), String> {
        if t.status.is_empty() {
            t.status = STATUS_PENDING.to_string();
        }
        let now = now_unix();
        t.created_at = now;
        t.updated_at = now;
        let conn = self.conn.lock().map_err(|_| "DB 锁损坏".to_string())?;
        conn.execute(
            "INSERT INTO normal_task (engine, gid, url, name, save_dir, save_path, size, downloaded, progress, speed, status, err, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            params![
                t.engine, t.gid, t.url, t.name, t.save_dir, t.save_path,
                t.size, t.downloaded, t.progress, t.speed, t.status, t.err,
                t.created_at, t.updated_at,
            ],
        )
        .map_err(|e| format!("插入任务失败: {e}"))?;
        t.id = conn.last_insert_rowid();
        Ok(())
    }

    pub fn get_task(&self, id: i64) -> Result<Option<Task>, String> {
        let conn = self.conn.lock().map_err(|_| "DB 锁损坏".to_string())?;
        conn.query_row(
            "SELECT id, engine, gid, url, name, save_dir, save_path, size, downloaded, progress, speed, status, err, created_at, updated_at
             FROM normal_task WHERE id = ?1",
            params![id],
            row_to_task,
        )
        .optional()
        .map_err(|e| format!("查询任务失败: {e}"))
    }

    pub fn list_tasks(&self) -> Result<Vec<Task>, String> {
        let conn = self.conn.lock().map_err(|_| "DB 锁损坏".to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT id, engine, gid, url, name, save_dir, save_path, size, downloaded, progress, speed, status, err, created_at, updated_at
                 FROM normal_task ORDER BY created_at DESC, id DESC",
            )
            .map_err(|e| format!("准备列表查询失败: {e}"))?;
        let rows = stmt
            .query_map([], row_to_task)
            .map_err(|e| format!("执行列表查询失败: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("读取任务行失败: {e}"))?);
        }
        Ok(out)
    }

    pub fn update_task(&self, t: &Task) -> Result<(), String> {
        let now = now_unix();
        let conn = self.conn.lock().map_err(|_| "DB 锁损坏".to_string())?;
        conn.execute(
            "UPDATE normal_task SET engine=?1, gid=?2, url=?3, name=?4, save_dir=?5, save_path=?6, size=?7, downloaded=?8, progress=?9, speed=?10, status=?11, err=?12, updated_at=?13 WHERE id=?14",
            params![
                t.engine, t.gid, t.url, t.name, t.save_dir, t.save_path,
                t.size, t.downloaded, t.progress, t.speed, t.status, t.err,
                now, t.id,
            ],
        )
        .map_err(|e| format!("更新任务失败: {e}"))?;
        Ok(())
    }

    pub fn set_status(&self, id: i64, status: &str, err: &str) -> Result<(), String> {
        let now = now_unix();
        let conn = self.conn.lock().map_err(|_| "DB 锁损坏".to_string())?;
        let speed_reset = matches!(status, STATUS_PAUSED | STATUS_DONE | STATUS_ERROR);
        if speed_reset {
            conn.execute(
                "UPDATE normal_task SET status=?1, err=?2, speed=0, updated_at=?3 WHERE id=?4",
                params![status, err, now, id],
            )
            .map_err(|e| format!("更新状态失败: {e}"))?;
        } else {
            conn.execute(
                "UPDATE normal_task SET status=?1, err=?2, updated_at=?3 WHERE id=?4",
                params![status, err, now, id],
            )
            .map_err(|e| format!("更新状态失败: {e}"))?;
        }
        Ok(())
    }

    pub fn update_progress(
        &self,
        id: i64,
        downloaded: i64,
        size: i64,
        speed: i64,
        status: &str,
        save_path: &str,
        name: Option<&str>,
    ) -> Result<(), String> {
        let now = now_unix();
        let progress = if size > 0 {
            ((downloaded as f64 / size as f64) * 100.0).round().clamp(0.0, 100.0) as i32
        } else if status == STATUS_DONE {
            100
        } else {
            0
        };
        let conn = self.conn.lock().map_err(|_| "DB 锁损坏".to_string())?;
        if let Some(n) = name.filter(|s| !s.is_empty()) {
            conn.execute(
                "UPDATE normal_task SET downloaded=?1, size=?2, progress=?3, speed=?4, status=?5, save_path=?6, name=?7, updated_at=?8 WHERE id=?9",
                params![downloaded, size, progress, speed, status, save_path, n, now, id],
            )
            .map_err(|e| format!("更新进度失败: {e}"))?;
        } else {
            conn.execute(
                "UPDATE normal_task SET downloaded=?1, size=?2, progress=?3, speed=?4, status=?5, save_path=?6, updated_at=?7 WHERE id=?8",
                params![downloaded, size, progress, speed, status, save_path, now, id],
            )
            .map_err(|e| format!("更新进度失败: {e}"))?;
        }
        Ok(())
    }

    pub fn delete_task(&self, id: i64) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|_| "DB 锁损坏".to_string())?;
        conn.execute("DELETE FROM normal_task WHERE id=?1", params![id])
            .map_err(|e| format!("删除任务失败: {e}"))?;
        Ok(())
    }
}

fn row_to_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<Task> {
    Ok(Task {
        id: row.get(0)?,
        engine: row.get(1)?,
        gid: row.get(2)?,
        url: row.get(3)?,
        name: row.get(4)?,
        save_dir: row.get(5)?,
        save_path: row.get(6)?,
        size: row.get(7)?,
        downloaded: row.get(8)?,
        progress: row.get(9)?,
        speed: row.get(10)?,
        status: row.get(11)?,
        err: row.get(12)?,
        created_at: row.get(13)?,
        updated_at: row.get(14)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_crud_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path()).unwrap();
        let mut t = Task {
            engine: ENGINE_ARIA2.into(),
            gid: "abc".into(),
            url: "https://example.com/a.zip".into(),
            name: "a.zip".into(),
            save_dir: "/tmp".into(),
            ..Default::default()
        };
        db.insert_task(&mut t).unwrap();
        assert!(t.id > 0);
        db.update_progress(t.id, 50, 100, 10, STATUS_ACTIVE, "/tmp/a.zip", None)
            .unwrap();
        let got = db.get_task(t.id).unwrap().unwrap();
        assert_eq!(got.progress, 50);
        assert_eq!(got.status, STATUS_ACTIVE);
        assert_eq!(db.list_tasks().unwrap().len(), 1);
        db.delete_task(t.id).unwrap();
        assert!(db.get_task(t.id).unwrap().is_none());
    }
}
