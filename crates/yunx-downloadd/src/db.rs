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
            // WAL 下 synchronous=NORMAL 兼顾持久性与写入吞吐；temp_store/cache_size 提升轮询热路径的读性能
            "PRAGMA busy_timeout=5000; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; \
             PRAGMA temp_store=MEMORY; PRAGMA cache_size=-8000; PRAGMA foreign_keys=ON;",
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

    /// 仅取 engine=aria2、非终态（done/error）且已登记 gid 的任务行。
    /// 走 `idx_normal_task_engine_status` 索引，供 aria2 轮询线程使用，替代空闲时的全表 list_tasks()。
    pub fn list_active_aria2_tasks(&self) -> Result<Vec<Task>, String> {
        let conn = self.conn.lock().map_err(|_| "DB 锁损坏".to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT id, engine, gid, url, name, save_dir, save_path, size, downloaded, progress, speed, status, err, created_at, updated_at
                 FROM normal_task
                 WHERE engine = ?1 AND status NOT IN (?2, ?3) AND gid != ''
                 ORDER BY created_at DESC, id DESC",
            )
            .map_err(|e| format!("准备活动任务查询失败: {e}"))?;
        let rows = stmt
            .query_map(params![ENGINE_ARIA2, STATUS_DONE, STATUS_ERROR], row_to_task)
            .map_err(|e| format!("执行活动任务查询失败: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("读取活动任务行失败: {e}"))?);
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

    /// 磁力/种子元数据 gid 接力到 followedBy 派生的新 gid：切换 gid 的同时清空元数据阶段
    /// 落盘的临时进度/路径/名称/错误（如 4KB 元数据文件），并保持任务 ACTIVE，
    /// 等下一轮轮询用新 gid 的真实文件名与进度覆盖。Db 无内存 Task 缓存（每次查询直读表），无需额外刷新。
    pub fn update_gid(&self, id: i64, new_gid: &str) -> Result<(), String> {
        let now = now_unix();
        let conn = self.conn.lock().map_err(|_| "DB 锁损坏".to_string())?;
        conn.execute(
            "UPDATE normal_task SET gid=?1, status=?2, downloaded=0, size=0, progress=0, speed=0, save_path='', name='', err='', updated_at=?3 WHERE id=?4",
            params![new_gid, STATUS_ACTIVE, now, id],
        )
        .map_err(|e| format!("更新 gid 失败: {e}"))?;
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

    #[test]
    fn active_aria2_query_returns_only_nonterminal_with_gid() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path()).unwrap();
        let mk = |engine: &str, gid: &str, status: &str| Task {
            engine: engine.into(),
            gid: gid.into(),
            url: "https://example.com/a".into(),
            status: status.into(),
            ..Default::default()
        };
        for t in [
            mk(ENGINE_ARIA2, "g1", STATUS_ACTIVE),
            mk(ENGINE_ARIA2, "g2", STATUS_PENDING),
            mk(ENGINE_ARIA2, "g3", STATUS_PAUSED),
            // 终态与无 gid 的行不应命中
            mk(ENGINE_ARIA2, "g4", STATUS_DONE),
            mk(ENGINE_ARIA2, "g5", STATUS_ERROR),
            mk(ENGINE_ARIA2, "", STATUS_PENDING),
            // 非 aria2 引擎不应命中
            mk(ENGINE_FTP, "f1", STATUS_ACTIVE),
        ] {
            let mut t = t;
            db.insert_task(&mut t).unwrap();
        }
        let got = db.list_active_aria2_tasks().unwrap();
        let mut gids: Vec<&str> = got.iter().map(|t| t.gid.as_str()).collect();
        gids.sort_unstable();
        assert_eq!(gids, vec!["g1", "g2", "g3"]);
    }

    #[test]
    fn update_gid_resets_metadata_stage_progress_and_keeps_active() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path()).unwrap();
        let mut t = Task {
            engine: ENGINE_ARIA2.into(),
            gid: "meta-gid".into(),
            url: "magnet:?xt=urn:btih:abc".into(),
            name: "meta.torrent".into(),
            save_dir: "/tmp".into(),
            status: STATUS_ACTIVE.into(),
            ..Default::default()
        };
        db.insert_task(&mut t).unwrap();
        // 模拟元数据 active 阶段已落盘的临时进度（4KB 元数据文件路径与名称）
        db.update_progress(t.id, 4096, 4096, 0, STATUS_ACTIVE, "/tmp/meta.torrent", Some("meta.torrent"))
            .unwrap();
        let before = db.get_task(t.id).unwrap().unwrap();
        assert_eq!(before.name, "meta.torrent");

        db.update_gid(t.id, "real-gid").unwrap();
        let got = db.get_task(t.id).unwrap().unwrap();
        assert_eq!(got.gid, "real-gid", "gid 应切换为 followedBy 新 gid");
        assert_eq!(got.status, STATUS_ACTIVE, "接力不应把任务标成完成/终态");
        assert_eq!(got.downloaded, 0, "元数据临时进度应清零");
        assert_eq!(got.size, 0);
        assert_eq!(got.progress, 0);
        assert_eq!(got.speed, 0);
        assert_eq!(got.save_path, "", "元数据临时路径应清空");
        assert_eq!(got.name, "", "元数据临时名称应清空，等新 gid 真实名覆盖");
        assert_eq!(got.err, "");
        // 接力后任务仍应被轮询线程纳入活动集合
        assert!(db
            .list_active_aria2_tasks()
            .unwrap()
            .iter()
            .any(|x| x.gid == "real-gid"));
    }

    #[test]
    fn pragmas_applied_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path()).unwrap();
        let conn = db.conn.lock().unwrap();
        let sync: i64 = conn.query_row("PRAGMA synchronous", [], |r| r.get(0)).unwrap();
        assert_eq!(sync, 1, "synchronous 应为 NORMAL(1)");
        let temp: i64 = conn.query_row("PRAGMA temp_store", [], |r| r.get(0)).unwrap();
        assert_eq!(temp, 2, "temp_store 应为 MEMORY(2)");
        let cache: i64 = conn.query_row("PRAGMA cache_size", [], |r| r.get(0)).unwrap();
        assert_eq!(cache, -8000, "cache_size 应为 -8000（8MB）");
        let journal: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(journal, "wal", "journal_mode 应保持 WAL");
    }
}
