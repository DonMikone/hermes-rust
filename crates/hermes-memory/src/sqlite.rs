//! SQLite backend (`<home>/memories/memory.db`): `articles` table with an external-content FTS5
//! index kept in sync by triggers, `PRAGMA user_version = 1`, WAL.

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::articles::Article;
use crate::{MemoryError, Target};

pub const SCHEMA_VERSION: i64 = 1;

const DDL: &str = "
CREATE TABLE articles(
    id INTEGER PRIMARY KEY,
    target TEXT NOT NULL CHECK(target IN ('memory','user')),
    title TEXT NOT NULL,
    description TEXT NOT NULL,
    body TEXT NOT NULL,
    tags TEXT NOT NULL DEFAULT '[]',
    created_at TEXT,
    updated_at TEXT,
    last_used_at TEXT,
    uses INTEGER NOT NULL DEFAULT 0
);
CREATE VIRTUAL TABLE articles_fts USING fts5(title, description, body, content='articles', content_rowid='id');
CREATE TRIGGER articles_ai AFTER INSERT ON articles BEGIN
    INSERT INTO articles_fts(rowid, title, description, body) VALUES (new.id, new.title, new.description, new.body);
END;
CREATE TRIGGER articles_ad AFTER DELETE ON articles BEGIN
    INSERT INTO articles_fts(articles_fts, rowid, title, description, body) VALUES ('delete', old.id, old.title, old.description, old.body);
END;
CREATE TRIGGER articles_au AFTER UPDATE OF title, description, body ON articles BEGIN
    INSERT INTO articles_fts(articles_fts, rowid, title, description, body) VALUES ('delete', old.id, old.title, old.description, old.body);
    INSERT INTO articles_fts(rowid, title, description, body) VALUES (new.id, new.title, new.description, new.body);
END;
PRAGMA user_version = 1;
";

const COLUMNS: &str =
    "id, target, title, description, body, tags, created_at, updated_at, last_used_at, uses";

pub struct Db {
    conn: Connection,
}

fn row_to_article(row: &Row<'_>) -> rusqlite::Result<Article> {
    let tags: String = row.get(5)?;
    Ok(Article {
        id: row.get::<_, i64>(0)?.to_string(),
        target: Target::parse(&row.get::<_, String>(1)?).unwrap_or(Target::Memory),
        title: row.get(2)?,
        description: row.get(3)?,
        body: row.get(4)?,
        tags: serde_json::from_str(&tags).unwrap_or_default(),
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
        last_used_at: row.get(8)?,
        uses: row.get(9)?,
    })
}

impl Db {
    /// Open (creating) `path`; a database with another `user_version` is refused.
    pub fn open(path: &Path) -> Result<Db, MemoryError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        match conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? {
            0 => conn.execute_batch(&format!("BEGIN IMMEDIATE;{DDL}COMMIT;"))?,
            SCHEMA_VERSION => {}
            v => {
                return Err(MemoryError::Other(format!(
                    "{}: schema version {v} is not supported (expected {SCHEMA_VERSION})",
                    path.display()
                )));
            }
        }
        Ok(Db { conn })
    }

    pub fn all(&self) -> Result<Vec<Article>, MemoryError> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!("SELECT {COLUMNS} FROM articles ORDER BY id"))?;
        Ok(stmt
            .query_map([], row_to_article)?
            .collect::<Result<_, _>>()?)
    }

    pub fn get(&self, id: &str) -> Result<Option<Article>, MemoryError> {
        let Ok(id) = id.trim().parse::<i64>() else {
            return Ok(None);
        };
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM articles WHERE id = ?1"),
                [id],
                row_to_article,
            )
            .optional()?)
    }

    /// Insert `a` (its `id` is ignored); returns the new id.
    pub fn insert(&mut self, a: &Article, now: &str) -> Result<String, MemoryError> {
        self.conn.execute(
            "INSERT INTO articles(target, title, description, body, tags, created_at, updated_at, last_used_at, uses)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                a.target.as_str(),
                a.title,
                a.description,
                a.body,
                serde_json::to_string(&a.tags).unwrap_or_else(|_| "[]".into()),
                a.created_at.as_deref().unwrap_or(now),
                a.updated_at.as_deref().unwrap_or(now),
                a.last_used_at,
                a.uses
            ],
        )?;
        Ok(self.conn.last_insert_rowid().to_string())
    }

    pub fn update(&mut self, a: &Article, now: &str) -> Result<(), MemoryError> {
        self.conn.execute(
            "UPDATE articles SET title = ?2, description = ?3, body = ?4, tags = ?5, updated_at = ?6 WHERE id = ?1",
            params![
                a.id.parse::<i64>().unwrap_or(-1),
                a.title,
                a.description,
                a.body,
                serde_json::to_string(&a.tags).unwrap_or_else(|_| "[]".into()),
                now
            ],
        )?;
        Ok(())
    }

    pub fn delete(&mut self, id: &str) -> Result<Option<Article>, MemoryError> {
        let Some(a) = self.get(id)? else {
            return Ok(None);
        };
        self.conn.execute(
            "DELETE FROM articles WHERE id = ?1",
            [a.id.parse::<i64>().unwrap_or(-1)],
        )?;
        Ok(Some(a))
    }

    pub fn touch(&mut self, id: &str, now: &str) -> Result<(), MemoryError> {
        self.conn.execute(
            "UPDATE articles SET last_used_at = ?2, uses = uses + 1 WHERE id = ?1",
            params![id.parse::<i64>().unwrap_or(-1), now],
        )?;
        Ok(())
    }

    /// FTS5 search: every whitespace term quoted, OR-joined, ranked by bm25 (title 3, description
    /// 2, body 1).
    pub fn search(
        &self,
        query: &str,
        target: Option<Target>,
        limit: usize,
    ) -> Result<Vec<Article>, MemoryError> {
        let fts: Vec<String> = query
            .split_whitespace()
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect();
        if fts.is_empty() {
            return Ok(Vec::new());
        }
        // `a.*` is COLUMNS in DDL order.
        let mut stmt = self.conn.prepare_cached(
            "SELECT a.* FROM articles_fts f JOIN articles a ON a.id = f.rowid
             WHERE articles_fts MATCH ?1 AND (?2 IS NULL OR a.target = ?2)
             ORDER BY bm25(articles_fts, 3.0, 2.0, 1.0) LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![fts.join(" OR "), target.map(Target::as_str), limit as i64],
            row_to_article,
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Consistent copy of the database (`VACUUM INTO`).
    pub fn backup_to(&self, dest: &Path) -> Result<(), MemoryError> {
        self.conn
            .execute("VACUUM INTO ?1", [dest.to_string_lossy()])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_triggers_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.db");
        let mut db = Db::open(&path).unwrap();
        let a = Article {
            target: Target::Memory,
            title: "Deploy".into(),
            description: "How we ship".into(),
            body: "Fly.io with canary".into(),
            tags: vec!["ops".into()],
            ..Article::default()
        };
        let id = db.insert(&a, "2026-12-10T10:00:00.000Z").unwrap();
        assert_eq!(db.search("canary", None, 10).unwrap()[0].id, id);
        let mut b = db.get(&id).unwrap().unwrap();
        assert_eq!(b.tags, ["ops"]);
        b.body = "Render with blue-green".into();
        db.update(&b, "2026-12-11T10:00:00.000Z").unwrap();
        assert!(db.search("canary", None, 10).unwrap().is_empty());
        assert_eq!(
            db.search("blue-green", Some(Target::Memory), 10)
                .unwrap()
                .len(),
            1
        );
        assert!(
            db.search("render", Some(Target::User), 10)
                .unwrap()
                .is_empty()
        );
        db.touch(&id, "2026-12-12T10:00:00.000Z").unwrap();
        let c = db.get(&id).unwrap().unwrap();
        assert_eq!(
            (c.uses, c.last_used_at.as_deref(), c.updated_at.as_deref()),
            (
                1,
                Some("2026-12-12T10:00:00.000Z"),
                Some("2026-12-11T10:00:00.000Z")
            )
        );
        db.delete(&id).unwrap();
        assert!(db.search("render", None, 10).unwrap().is_empty());
        let conn = Connection::open(&path).unwrap();
        let (version, mode): (i64, String) = (
            conn.pragma_query_value(None, "user_version", |r| r.get(0))
                .unwrap(),
            conn.pragma_query_value(None, "journal_mode", |r| r.get(0))
                .unwrap(),
        );
        assert_eq!((version, mode.as_str()), (1, "wal"));
        conn.pragma_update(None, "user_version", 7).unwrap();
        drop((db, conn));
        assert!(
            Db::open(&path)
                .err()
                .unwrap()
                .to_string()
                .contains("schema version 7 is not supported")
        );
    }
}
