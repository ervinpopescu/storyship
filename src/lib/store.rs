//! SQLite-backed offline storage with WAL mode, FTS5 search, and windowed queries.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

use crate::parser::ParsedStory;

/// Metadata for a feed stored in SQLite.
#[derive(Debug, Clone)]
pub struct FeedRecord {
    /// SQLite row ID.
    pub id: i64,
    /// Feed URL (or `file://...` for local files).
    pub url: String,
    /// Display title (falls back to URL until fetched).
    pub title: String,
    /// Cached HTTP `ETag` header for conditional requests.
    pub etag: Option<String>,
    /// Cached HTTP `Last-Modified` header for conditional requests.
    pub last_modified: Option<String>,
    /// Last fetch error, if any.
    pub last_error: Option<String>,
    /// Number of unread stories in this feed.
    pub unread_count: usize,
}

/// Lightweight story header loaded into the UI viewport window (no body).
#[derive(Debug, Clone)]
pub struct StorySummary {
    /// SQLite row ID.
    pub id: i64,
    /// Owning feed ID.
    pub feed_id: i64,
    /// Sanitized single-line title.
    pub title: String,
    /// Sanitized `http://`/`https://` link.
    pub link: String,
    /// Publication timestamp (Unix seconds).
    pub published_at: i64,
    /// Whether the user has read this story.
    pub is_read: bool,
}

/// Batch update payload for one fetched feed.
pub struct FeedUpdate {
    /// Feed row ID.
    pub feed_id: i64,
    /// Optional updated feed title.
    pub title: Option<String>,
    /// Optional updated HTTP `ETag`.
    pub etag: Option<String>,
    /// Optional updated HTTP `Last-Modified`.
    pub last_modified: Option<String>,
    /// Optional error message (`None` clears `last_error`).
    pub error: Option<String>,
    /// Stories to upsert (empty on 304 Not Modified or error).
    pub stories: Vec<ParsedStory>,
}

/// Persistent SQLite store for feeds, stories, HTTP validators, and read state.
pub struct Store {
    conn: Connection,
    path: PathBuf,
}

impl Store {
    /// Resolves the default database path (`$STORYSHIP_DB` or `$XDG_DATA_HOME/storyship/storyship.db`).
    pub fn default_path() -> PathBuf {
        if let Ok(p) = std::env::var("STORYSHIP_DB") {
            if !p.is_empty() {
                return PathBuf::from(p);
            }
        }
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("storyship").join("storyship.db");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("storyship")
                .join("storyship.db");
        }
        PathBuf::from("storyship.db")
    }

    /// Opens (and initializes if needed) the SQLite database at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create db dir {}", parent.display()))?;
            }
        }
        let conn = Connection::open(&path)
            .with_context(|| format!("open sqlite db {}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;
            PRAGMA temp_store = MEMORY;
            PRAGMA cache_size = -16000;

            CREATE TABLE IF NOT EXISTS feeds (
                id INTEGER PRIMARY KEY,
                url TEXT NOT NULL UNIQUE,
                title TEXT NOT NULL DEFAULT '',
                etag TEXT,
                last_modified TEXT,
                last_error TEXT,
                updated_at INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS stories (
                id INTEGER PRIMARY KEY,
                feed_id INTEGER NOT NULL REFERENCES feeds(id) ON DELETE CASCADE,
                guid TEXT NOT NULL,
                title TEXT NOT NULL,
                link TEXT NOT NULL,
                body TEXT NOT NULL,
                published_at INTEGER NOT NULL,
                is_read INTEGER NOT NULL DEFAULT 0,
                UNIQUE(feed_id, guid)
            );

            CREATE INDEX IF NOT EXISTS idx_stories_pub
                ON stories(published_at DESC, id DESC);
            CREATE INDEX IF NOT EXISTS idx_stories_feed_pub
                ON stories(feed_id, published_at DESC, id DESC);
            CREATE INDEX IF NOT EXISTS idx_stories_unread
                ON stories(feed_id) WHERE is_read = 0;

            CREATE VIRTUAL TABLE IF NOT EXISTS stories_fts USING fts5(
                title,
                body,
                content='stories',
                content_rowid='id'
            );

            CREATE TRIGGER IF NOT EXISTS stories_ai AFTER INSERT ON stories BEGIN
                INSERT INTO stories_fts(rowid, title, body) VALUES (new.id, new.title, new.body);
            END;
            CREATE TRIGGER IF NOT EXISTS stories_ad AFTER DELETE ON stories BEGIN
                INSERT INTO stories_fts(stories_fts, rowid, title, body)
                VALUES('delete', old.id, old.title, old.body);
            END;
            ",
        )?;

        Ok(Self { conn, path })
    }

    /// Returns the filesystem path of this database.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Ensures every URL in `urls` has a row in `feeds` (single transaction).
    pub fn ensure_feeds(&mut self, urls: &[String]) -> Result<Vec<FeedRecord>> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO feeds (url, title) VALUES (?1, ?1)",
            )?;
            for url in urls {
                stmt.execute(params![url])?;
            }
        }
        tx.commit()?;
        self.list_feeds_for_urls(urls)
    }

    /// Lists feeds matching `urls` (preserving order) with unread counts.
    pub fn list_feeds_for_urls(&self, urls: &[String]) -> Result<Vec<FeedRecord>> {
        let all = self.list_feeds()?;
        if urls.is_empty() {
            return Ok(all);
        }
        let mut by_url: std::collections::HashMap<String, FeedRecord> = all
            .into_iter()
            .map(|f| (f.url.clone(), f))
            .collect();
        let mut ordered = Vec::with_capacity(urls.len());
        for u in urls {
            if let Some(f) = by_url.remove(u) {
                ordered.push(f);
            }
        }
        Ok(ordered)
    }

    /// Lists all feeds with their unread counts.
    pub fn list_feeds(&self) -> Result<Vec<FeedRecord>> {
        let mut unread_map = std::collections::HashMap::<i64, usize>::new();
        {
            let mut stmt = self.conn.prepare_cached(
                "SELECT feed_id, COUNT(*) FROM stories WHERE is_read = 0 GROUP BY feed_id",
            )?;
            let rows = stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?;
            for r in rows {
                let (fid, cnt) = r?;
                unread_map.insert(fid, cnt as usize);
            }
        }

        let mut stmt = self.conn.prepare_cached(
            "SELECT id, url, title, etag, last_modified, last_error FROM feeds ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let id: i64 = row.get(0)?;
            let url: String = row.get(1)?;
            let raw_title: String = row.get(2)?;
            let title = if raw_title.is_empty() { url.clone() } else { raw_title };
            Ok(FeedRecord {
                id,
                url,
                title,
                etag: row.get(3)?,
                last_modified: row.get(4)?,
                last_error: row.get(5)?,
                unread_count: *unread_map.get(&id).unwrap_or(&0),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Applies a batch of feed updates in a single SQLite transaction.
    ///
    /// Returns the number of newly inserted stories.
    pub fn apply_feed_updates(&mut self, updates: &[FeedUpdate]) -> Result<usize> {
        if updates.is_empty() {
            return Ok(0);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let tx = self.conn.transaction()?;
        let mut inserted = 0usize;

        {
            let mut upd_feed = tx.prepare_cached(
                "UPDATE feeds
                 SET title = COALESCE(NULLIF(?1, ''), title),
                     etag = COALESCE(?2, etag),
                     last_modified = COALESCE(?3, last_modified),
                     last_error = ?4,
                     updated_at = ?5
                 WHERE id = ?6",
            )?;
            let mut ins_story = tx.prepare_cached(
                "INSERT OR IGNORE INTO stories (feed_id, guid, title, link, body, published_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;

            for u in updates {
                upd_feed.execute(params![
                    u.title.as_deref(),
                    u.etag.as_deref(),
                    u.last_modified.as_deref(),
                    u.error.as_deref(),
                    now,
                    u.feed_id,
                ])?;
                for s in &u.stories {
                    let changed = ins_story.execute(params![
                        u.feed_id,
                        s.guid,
                        s.title,
                        s.link,
                        s.body,
                        s.published_at,
                    ])?;
                    inserted += changed;
                }
            }
        }

        tx.commit()?;
        Ok(inserted)
    }

    /// Counts matching stories for the selected feed and optional search query.
    pub fn count_stories(&self, feed_id: Option<i64>, query: &str) -> Result<usize> {
        let q = query.trim();
        let count: i64 = if q.is_empty() {
            match feed_id {
                Some(fid) => self.conn.query_row(
                    "SELECT COUNT(*) FROM stories WHERE feed_id = ?1",
                    params![fid],
                    |r| r.get(0),
                )?,
                None => self
                    .conn
                    .query_row("SELECT COUNT(*) FROM stories", [], |r| r.get(0))?,
            }
        } else if let Some(fts) = build_fts_query(q) {
            match feed_id {
                Some(fid) => self.conn.query_row(
                    "SELECT COUNT(*) FROM stories_fts
                     JOIN stories s ON s.id = stories_fts.rowid
                     WHERE stories_fts MATCH ?1 AND s.feed_id = ?2",
                    params![fts, fid],
                    |r| r.get(0),
                )?,
                None => self.conn.query_row(
                    "SELECT COUNT(*) FROM stories_fts WHERE stories_fts MATCH ?1",
                    params![fts],
                    |r| r.get(0),
                )?,
            }
        } else {
            let pat = format!("%{q}%");
            match feed_id {
                Some(fid) => self.conn.query_row(
                    "SELECT COUNT(*) FROM stories
                     WHERE feed_id = ?1 AND (title LIKE ?2 OR body LIKE ?2)",
                    params![fid, pat],
                    |r| r.get(0),
                )?,
                None => self.conn.query_row(
                    "SELECT COUNT(*) FROM stories WHERE title LIKE ?1 OR body LIKE ?1",
                    params![pat],
                    |r| r.get(0),
                )?,
            }
        };
        Ok(count as usize)
    }

    /// Fetches a bounded slice of story summaries (no body column) for the viewport window.
    pub fn query_stories_window(
        &self,
        feed_id: Option<i64>,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<StorySummary>> {
        let q = query.trim();
        let off = offset as i64;
        let lim = limit as i64;

        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<StorySummary> {
            Ok(StorySummary {
                id: row.get(0)?,
                feed_id: row.get(1)?,
                title: row.get(2)?,
                link: row.get(3)?,
                published_at: row.get(4)?,
                is_read: row.get::<_, i64>(5)? != 0,
            })
        };

        let mut out = Vec::with_capacity(limit.min(256));
        if q.is_empty() {
            match feed_id {
                Some(fid) => {
                    let mut stmt = self.conn.prepare_cached(
                        "SELECT id, feed_id, title, link, published_at, is_read
                         FROM stories WHERE feed_id = ?1
                         ORDER BY published_at DESC, id DESC
                         LIMIT ?2 OFFSET ?3",
                    )?;
                    for r in stmt.query_map(params![fid, lim, off], map_row)? {
                        out.push(r?);
                    }
                }
                None => {
                    let mut stmt = self.conn.prepare_cached(
                        "SELECT id, feed_id, title, link, published_at, is_read
                         FROM stories
                         ORDER BY published_at DESC, id DESC
                         LIMIT ?1 OFFSET ?2",
                    )?;
                    for r in stmt.query_map(params![lim, off], map_row)? {
                        out.push(r?);
                    }
                }
            }
        } else if let Some(fts) = build_fts_query(q) {
            match feed_id {
                Some(fid) => {
                    let mut stmt = self.conn.prepare_cached(
                        "SELECT s.id, s.feed_id, s.title, s.link, s.published_at, s.is_read
                         FROM stories_fts
                         JOIN stories s ON s.id = stories_fts.rowid
                         WHERE stories_fts MATCH ?1 AND s.feed_id = ?2
                         ORDER BY stories_fts.rowid DESC
                         LIMIT ?3 OFFSET ?4",
                    )?;
                    for r in stmt.query_map(params![fts, fid, lim, off], map_row)? {
                        out.push(r?);
                    }
                }
                None => {
                    let mut stmt = self.conn.prepare_cached(
                        "SELECT s.id, s.feed_id, s.title, s.link, s.published_at, s.is_read
                         FROM stories_fts
                         JOIN stories s ON s.id = stories_fts.rowid
                         WHERE stories_fts MATCH ?1
                         ORDER BY stories_fts.rowid DESC
                         LIMIT ?2 OFFSET ?3",
                    )?;
                    for r in stmt.query_map(params![fts, lim, off], map_row)? {
                        out.push(r?);
                    }
                }
            }
        } else {
            let pat = format!("%{q}%");
            match feed_id {
                Some(fid) => {
                    let mut stmt = self.conn.prepare_cached(
                        "SELECT id, feed_id, title, link, published_at, is_read
                         FROM stories
                         WHERE feed_id = ?1 AND (title LIKE ?2 OR body LIKE ?2)
                         ORDER BY published_at DESC, id DESC
                         LIMIT ?3 OFFSET ?4",
                    )?;
                    for r in stmt.query_map(params![fid, pat, lim, off], map_row)? {
                        out.push(r?);
                    }
                }
                None => {
                    let mut stmt = self.conn.prepare_cached(
                        "SELECT id, feed_id, title, link, published_at, is_read
                         FROM stories
                         WHERE title LIKE ?1 OR body LIKE ?1
                         ORDER BY published_at DESC, id DESC
                         LIMIT ?2 OFFSET ?3",
                    )?;
                    for r in stmt.query_map(params![pat, lim, off], map_row)? {
                        out.push(r?);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Loads the full body for a single story by primary key.
    pub fn get_story_body(&self, story_id: i64) -> Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT body FROM stories WHERE id = ?1")?;
        Ok(stmt.query_row(params![story_id], |r| r.get(0)).optional()?)
    }

    /// Marks a single story read (`true`) or unread (`false`).
    pub fn set_story_read(&self, story_id: i64, is_read: bool) -> Result<()> {
        let mut stmt = self
            .conn
            .prepare_cached("UPDATE stories SET is_read = ?1 WHERE id = ?2")?;
        stmt.execute(params![if is_read { 1i64 } else { 0i64 }, story_id])?;
        Ok(())
    }

    /// Marks all stories (or all stories in one feed) as read.
    pub fn mark_all_read(&self, feed_id: Option<i64>) -> Result<()> {
        match feed_id {
            Some(fid) => {
                self.conn.execute(
                    "UPDATE stories SET is_read = 1 WHERE feed_id = ?1 AND is_read = 0",
                    params![fid],
                )?;
            }
            None => {
                self.conn
                    .execute("UPDATE stories SET is_read = 1 WHERE is_read = 0", [])?;
            }
        }
        Ok(())
    }
}

/// Converts a user search query into a safe FTS5 query expression.
/// Uses exact token matching to avoid O(unique_terms) prefix explosions on 100k+ stories;
/// users may append `*` to a token for explicit prefix matching.
/// Returns `None` if the query has no alphanumeric tokens (caller falls back to `LIKE`).
fn build_fts_query(q: &str) -> Option<String> {
    let mut parts = Vec::new();
    let mut token = String::new();
    let mut chars = q.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_alphanumeric() || ch == '_' {
            token.push(ch);
        } else if ch == '*' && !token.is_empty() {
            parts.push(format!("\"{}\"*", token));
            token.clear();
        } else if !token.is_empty() {
            parts.push(format!("\"{}\"", token));
            token.clear();
        }
    }
    if !token.is_empty() {
        parts.push(format!("\"{}\"", token));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn persists_stories_read_state_and_fts_search() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("test.db");

        {
            let mut store = Store::open(&db).unwrap();
            let feeds = store
                .ensure_feeds(&["http://example.com/rss".to_string()])
                .unwrap();
            assert_eq!(feeds.len(), 1);
            let fid = feeds[0].id;

            let inserted = store
                .apply_feed_updates(&[FeedUpdate {
                    feed_id: fid,
                    title: Some("Example Feed".to_string()),
                    etag: Some("\"v1\"".to_string()),
                    last_modified: None,
                    error: None,
                    stories: vec![
                        ParsedStory {
                            guid: "1".into(),
                            title: "Rust release notes".into(),
                            link: "http://example.com/1".into(),
                            body: "Fast needle0001x00001 story".into(),
                            published_at: 200,
                        },
                        ParsedStory {
                            guid: "2".into(),
                            title: "Older story".into(),
                            link: "http://example.com/2".into(),
                            body: "Plain body".into(),
                            published_at: 100,
                        },
                    ],
                }])
                .unwrap();
            assert_eq!(inserted, 2);

            let win = store.query_stories_window(None, "", 0, 10).unwrap();
            assert_eq!(win.len(), 2);
            assert_eq!(win[0].title, "Rust release notes");
            assert!(!win[0].is_read);

            store.set_story_read(win[0].id, true).unwrap();

            // FTS search finds body needle
            assert_eq!(store.count_stories(None, "needle0001x00001").unwrap(), 1);
            let hits = store
                .query_stories_window(None, "needle0001x00001", 0, 10)
                .unwrap();
            assert_eq!(hits[0].title, "Rust release notes");
        }

        // Re-open to prove persistence across restarts
        let store = Store::open(&db).unwrap();
        let feeds = store.list_feeds().unwrap();
        assert_eq!(feeds[0].title, "Example Feed");
        assert_eq!(feeds[0].etag.as_deref(), Some("\"v1\""));
        assert_eq!(feeds[0].unread_count, 1);

        let win = store.query_stories_window(None, "", 0, 10).unwrap();
        assert!(win[0].is_read);
        assert!(!win[1].is_read);
        assert_eq!(
            store.get_story_body(win[0].id).unwrap().as_deref(),
            Some("Fast needle0001x00001 story")
        );
    }
}
