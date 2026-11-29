//! What a mapping remembers between runs: the cloud version each file was last in sync with
//! (so a save replaces exactly that version), when files were last opened (for the cache
//! limit), and which folders have been opened (to keep them current).

use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

pub struct State {
    db: Mutex<Connection>,
}

impl State {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS files (
                 object TEXT PRIMARY KEY,
                 generation TEXT NOT NULL,
                 size INTEGER NOT NULL DEFAULT 0,
                 last_used INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS folders (
                 prefix TEXT PRIMARY KEY,
                 listed_at INTEGER NOT NULL
             );",
        )?;
        Ok(Self { db: Mutex::new(db) })
    }

    pub fn in_memory() -> Result<Self> {
        Self::open(Path::new(":memory:"))
    }

    /// `object` is in sync with this generation (after a listing, download or upload).
    pub fn synced(&self, object: &str, generation: &str, size: u64) -> Result<()> {
        self.db.lock().unwrap().execute(
            "INSERT INTO files (object, generation, size) VALUES (?1, ?2, ?3)
             ON CONFLICT(object) DO UPDATE SET generation = excluded.generation, size = excluded.size",
            params![object, generation, size as i64],
        )?;
        Ok(())
    }

    /// The generation `object` was last in sync with.
    pub fn generation(&self, object: &str) -> Option<String> {
        self.db.lock().unwrap().query_row("SELECT generation FROM files WHERE object = ?1", [object], |r| r.get(0)).optional().ok().flatten()
    }

    /// The file was opened now.
    pub fn used(&self, object: &str, now: i64) -> Result<()> {
        self.db.lock().unwrap().execute("UPDATE files SET last_used = ?2 WHERE object = ?1", params![object, now])?;
        Ok(())
    }

    pub fn last_used(&self, object: &str) -> i64 {
        self.db.lock().unwrap().query_row("SELECT last_used FROM files WHERE object = ?1", [object], |r| r.get(0)).unwrap_or(0)
    }

    /// Forget a file, or with a prefix ending in "/", a folder and everything in it.
    pub fn forget(&self, object: &str) -> Result<()> {
        let db = self.db.lock().unwrap();
        if object.ends_with('/') {
            let pattern = format!("{}%", like_escape(object));
            db.execute("DELETE FROM files WHERE object LIKE ?1 ESCAPE '\\'", [&pattern])?;
            db.execute("DELETE FROM folders WHERE prefix LIKE ?1 ESCAPE '\\'", [&pattern])?;
        } else {
            db.execute("DELETE FROM files WHERE object = ?1", [object])?;
        }
        Ok(())
    }

    /// A file or folder (prefix ending in "/") was moved from `from` to `to`.
    pub fn moved(&self, from: &str, to: &str) -> Result<()> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        if from.ends_with('/') {
            let pattern = format!("{}%", like_escape(from));
            let n = from.chars().count() as i64 + 1;
            tx.execute("DELETE FROM files WHERE object LIKE ?1 ESCAPE '\\'", [format!("{}%", like_escape(to))])?;
            tx.execute("UPDATE files SET object = ?2 || substr(object, ?3) WHERE object LIKE ?1 ESCAPE '\\'", params![pattern, to, n])?;
            tx.execute("DELETE FROM folders WHERE prefix LIKE ?1 ESCAPE '\\'", [format!("{}%", like_escape(to))])?;
            tx.execute("UPDATE folders SET prefix = ?2 || substr(prefix, ?3) WHERE prefix LIKE ?1 ESCAPE '\\'", params![pattern, to, n])?;
        } else {
            tx.execute("DELETE FROM files WHERE object = ?1", [to])?;
            tx.execute("UPDATE files SET object = ?2 WHERE object = ?1", params![from, to])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Folder `prefix` was listed (it's open in Explorer, so keep it current).
    pub fn listed(&self, prefix: &str, now: i64) -> Result<()> {
        self.db.lock().unwrap().execute(
            "INSERT INTO folders (prefix, listed_at) VALUES (?1, ?2) ON CONFLICT(prefix) DO UPDATE SET listed_at = excluded.listed_at",
            params![prefix, now],
        )?;
        Ok(())
    }

    /// Folders listed before, oldest listing first.
    pub fn folders(&self) -> Vec<String> {
        let db = self.db.lock().unwrap();
        let Ok(mut q) = db.prepare("SELECT prefix FROM folders ORDER BY listed_at") else { return Vec::new() };
        q.query_map([], |r| r.get(0)).map(|rows| rows.flatten().collect()).unwrap_or_default()
    }
}

fn like_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_versions_and_use() {
        let s = State::in_memory().unwrap();
        assert_eq!(s.generation("a/x.jpg"), None);
        s.synced("a/x.jpg", "5", 10).unwrap();
        s.synced("a/x.jpg", "6", 11).unwrap();
        assert_eq!(s.generation("a/x.jpg").as_deref(), Some("6"));
        s.used("a/x.jpg", 1234).unwrap();
        assert_eq!(s.last_used("a/x.jpg"), 1234);
        s.synced("a/x.jpg", "7", 12).unwrap();
        assert_eq!(s.last_used("a/x.jpg"), 1234, "a new version keeps when it was used");
        s.forget("a/x.jpg").unwrap();
        assert_eq!(s.generation("a/x.jpg"), None);
    }

    #[test]
    fn folders_move_and_go_with_their_files() {
        let s = State::in_memory().unwrap();
        for name in ["a_b/1.jpg", "a_b/sub/2.jpg", "axb/3.jpg", "c/4.jpg"] {
            s.synced(name, "1", 1).unwrap();
        }
        s.synced("new/old.jpg", "9", 1).unwrap();
        s.listed("a_b/", 1).unwrap();
        s.listed("a_b/sub/", 2).unwrap();
        s.listed("c/", 3).unwrap();
        s.moved("a_b/", "new/").unwrap();
        assert_eq!(s.generation("new/1.jpg").as_deref(), Some("1"));
        assert_eq!(s.generation("new/sub/2.jpg").as_deref(), Some("1"));
        assert_eq!(s.generation("new/old.jpg"), None, "what was at the destination is forgotten");
        assert_eq!(s.generation("axb/3.jpg").as_deref(), Some("1"), "'_' is not a wildcard");
        assert_eq!(s.folders(), ["new/", "new/sub/", "c/"]);

        s.moved("c/4.jpg", "c/5.jpg").unwrap();
        assert_eq!(s.generation("c/5.jpg").as_deref(), Some("1"));
        s.forget("new/").unwrap();
        assert_eq!(s.generation("new/1.jpg"), None);
        assert_eq!(s.folders(), ["c/"]);
    }

    #[test]
    fn survives_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m").join("state.db");
        State::open(&path).unwrap().synced("x", "3", 1).unwrap();
        assert_eq!(State::open(&path).unwrap().generation("x").as_deref(), Some("3"));
    }
}
