//! SQLite-backed offline storage with WAL mode, FTS5 search, and windowed queries.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{params, params_from_iter, types::Value, Connection, ErrorCode, OptionalExtension};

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
    /// When `true`, `etag` and `last_modified` overwrite stored values (including clearing with `None`).
    /// When `false`, only `Some(...)` validator values update stored headers.
    pub replace_validators: bool,
    /// Optional refresh generation allocated before fetching; superseded updates are rejected.
    pub generation: Option<i64>,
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

const WRITE_RETRY_BACKOFFS_MS: &[u64] = &[20, 50, 100, 200, 400];

fn is_busy_error(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(ffi, _)
            if matches!(ffi.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

fn retry_on_busy<T, F>(mut f: F) -> Result<T>
where
    F: FnMut() -> rusqlite::Result<T>,
{
    let mut attempt = 0usize;
    loop {
        match f() {
            Ok(val) => return Ok(val),
            Err(err) if is_busy_error(&err) && attempt < WRITE_RETRY_BACKOFFS_MS.len() => {
                std::thread::sleep(Duration::from_millis(WRITE_RETRY_BACKOFFS_MS[attempt]));
                attempt += 1;
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// Escapes SQL LIKE wildcards (`%`, `_`, `\`) for literal substring matching.
pub fn escape_like_pattern(q: &str) -> String {
    let mut out = String::with_capacity(q.len() + 2);
    out.push('%');
    for ch in q.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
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

    /// Opens (and initializes if needed) the SQLite database at `path` with a 250 ms busy timeout.
    /// Write operations additionally retry on contention with exponential backoff (~2 s total).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_timeout(path, Duration::from_millis(250))
    }

    /// Opens (and initializes if needed) the SQLite database at `path` with a custom busy timeout.
    pub fn open_with_timeout(path: impl AsRef<Path>, busy_timeout: Duration) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create db dir {}", parent.display()))?;
            }
        }
        let conn = Connection::open(&path)
            .with_context(|| format!("open sqlite db {}", path.display()))?;
        conn.busy_timeout(busy_timeout)?;

        // Per-connection read/write settings that do not require an exclusive write lock.
        conn.execute_batch(
            "
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;
            PRAGMA temp_store = MEMORY;
            PRAGMA cache_size = -16000;
            ",
        )?;

        // Only switch to WAL when needed so opening an existing WAL DB does not stall on writers.
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap_or_default();
        if !mode.eq_ignore_ascii_case("wal") {
            retry_on_busy(|| {
                conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0))
            })?;
        }

        // Only run DDL when schema objects are missing (avoids write lock on concurrent opens).
        let has_update_trigger: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='trigger' AND name='stories_au')",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|v| v != 0)
            .unwrap_or(false);
        let has_stories: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='stories')",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|v| v != 0)
            .unwrap_or(false);

        if !has_stories || !has_update_trigger {
            retry_on_busy(|| {
                conn.execute_batch(
                    "
                    CREATE TABLE IF NOT EXISTS feeds (
                        id INTEGER PRIMARY KEY,
                        url TEXT NOT NULL UNIQUE,
                        title TEXT NOT NULL DEFAULT '',
                        etag TEXT,
                        last_modified TEXT,
                        last_error TEXT,
                        updated_at INTEGER NOT NULL DEFAULT 0,
                        refresh_gen INTEGER NOT NULL DEFAULT 0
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
                        INSERT INTO stories_fts(rowid, title, body)
                        VALUES (new.id, new.title, new.body);
                    END;
                    CREATE TRIGGER IF NOT EXISTS stories_ad AFTER DELETE ON stories BEGIN
                        INSERT INTO stories_fts(stories_fts, rowid, title, body)
                        VALUES('delete', old.id, old.title, old.body);
                    END;
                    CREATE TRIGGER IF NOT EXISTS stories_au AFTER UPDATE OF title, body ON stories BEGIN
                        INSERT INTO stories_fts(stories_fts, rowid, title, body)
                        VALUES('delete', old.id, old.title, old.body);
                        INSERT INTO stories_fts(rowid, title, body)
                        VALUES (new.id, new.title, new.body);
                    END;
                    ",
                )
            })?;
        }

        // Migrate existing databases created before `refresh_gen` existed.
        let has_refresh_gen: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('feeds') WHERE name='refresh_gen')",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|v| v != 0)?;
        if !has_refresh_gen {
            retry_on_busy(|| {
                conn.execute(
                    "ALTER TABLE feeds ADD COLUMN refresh_gen INTEGER NOT NULL DEFAULT 0",
                    [],
                )
            })?;
        }

        Ok(Self { conn, path })
    }

    /// Returns the filesystem path of this database.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Ensures every URL in `urls` has a row in `feeds` (single transaction, retries on busy).
    pub fn ensure_feeds(&mut self, urls: &[String]) -> Result<Vec<FeedRecord>> {
        retry_on_busy(|| {
            let tx = self.conn.transaction()?;
            {
                let mut stmt =
                    tx.prepare_cached("INSERT OR IGNORE INTO feeds (url, title) VALUES (?1, ?1)")?;
                for url in urls {
                    stmt.execute(params![url])?;
                }
            }
            tx.commit()
        })?;
        self.list_feeds_for_urls(urls)
    }

    /// Lists feeds matching `urls` (preserving order) with unread counts.
    pub fn list_feeds_for_urls(&self, urls: &[String]) -> Result<Vec<FeedRecord>> {
        let all = self.list_feeds()?;
        if urls.is_empty() {
            return Ok(all);
        }
        let mut by_url: std::collections::HashMap<String, FeedRecord> =
            all.into_iter().map(|f| (f.url.clone(), f)).collect();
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
            let rows =
                stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?;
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
            let title = if raw_title.is_empty() {
                url.clone()
            } else {
                raw_title
            };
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

    /// Atomically allocates a monotonic refresh generation for each feed ID before fetching.
    pub fn allocate_refresh_gens(
        &mut self,
        feed_ids: &[i64],
    ) -> Result<std::collections::HashMap<i64, i64>> {
        let mut out = std::collections::HashMap::with_capacity(feed_ids.len());
        if feed_ids.is_empty() {
            return Ok(out);
        }
        retry_on_busy(|| {
            out.clear();
            let tx = self.conn.transaction()?;
            {
                let mut bump = tx.prepare_cached(
                    "UPDATE feeds SET refresh_gen = refresh_gen + 1 WHERE id = ?1",
                )?;
                let mut get = tx.prepare_cached("SELECT refresh_gen FROM feeds WHERE id = ?1")?;
                for &fid in feed_ids {
                    bump.execute(params![fid])?;
                    if let Some(gen) = get
                        .query_row(params![fid], |r| r.get::<_, i64>(0))
                        .optional()?
                    {
                        out.insert(fid, gen);
                    }
                }
            }
            tx.commit()
        })?;
        Ok(out)
    }

    /// Applies a batch of feed updates in a single SQLite transaction, retrying on contention.
    ///
    /// Returns the number of inserted or corrected stories. Rejects superseded refresh
    /// generations, rekeys unambiguous legacy title-only stories in place, preserves `is_read`,
    /// and keeps FTS5 synchronized via triggers.
    pub fn apply_feed_updates(&mut self, updates: &[FeedUpdate]) -> Result<usize> {
        if updates.is_empty() {
            return Ok(0);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        retry_on_busy(|| {
            let tx = self.conn.transaction()?;
            let mut changed_total = 0usize;

            {
                let mut get_gen =
                    tx.prepare_cached("SELECT refresh_gen FROM feeds WHERE id = ?1")?;
                let mut upd_feed = tx.prepare_cached(
                    "UPDATE feeds
                     SET title = COALESCE(NULLIF(?1, ''), title),
                         etag = CASE WHEN ?7 THEN ?2 ELSE COALESCE(?2, etag) END,
                         last_modified = CASE WHEN ?7 THEN ?3 ELSE COALESCE(?3, last_modified) END,
                         last_error = ?4,
                         updated_at = ?5,
                         refresh_gen = CASE WHEN ?8 IS NULL THEN refresh_gen + 1 ELSE MAX(refresh_gen, ?8) END
                     WHERE id = ?6",
                )?;
                let mut has_guid = tx.prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM stories WHERE feed_id = ?1 AND guid = ?2)",
                )?;
                let mut find_legacy = tx.prepare_cached(
                    "SELECT id FROM stories WHERE feed_id = ?1 AND guid = ?2 AND link = ''",
                )?;
                let mut rekey_story = tx.prepare_cached(
                    "UPDATE stories SET guid = ?1, title = ?2, body = ?3, published_at = ?4 WHERE id = ?5",
                )?;
                let mut upsert_story = tx.prepare_cached(
                    "INSERT INTO stories (feed_id, guid, title, link, body, published_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(feed_id, guid) DO UPDATE SET
                         title = excluded.title,
                         link = excluded.link,
                         body = excluded.body,
                         published_at = excluded.published_at
                     WHERE stories.title != excluded.title
                        OR stories.link != excluded.link
                        OR stories.body != excluded.body
                        OR stories.published_at != excluded.published_at",
                )?;

                for u in updates {
                    if let Some(expected_gen) = u.generation {
                        let stored_gen: Option<i64> = get_gen
                            .query_row(params![u.feed_id], |r| r.get(0))
                            .optional()?;
                        if let Some(cur) = stored_gen {
                            if cur > expected_gen {
                                // Superseded by a newer refresh allocation; discard stale result.
                                continue;
                            }
                        }
                    }

                    upd_feed.execute(params![
                        u.title.as_deref(),
                        u.etag.as_deref(),
                        u.last_modified.as_deref(),
                        u.error.as_deref(),
                        now,
                        u.feed_id,
                        if u.replace_validators { 1i64 } else { 0i64 },
                        u.generation,
                    ])?;

                    let explicit_guids: std::collections::HashSet<&str> = u
                        .stories
                        .iter()
                        .filter(|s| !s.guid.starts_with("synth:"))
                        .map(|s| s.guid.as_str())
                        .collect();
                    let mut synth_title_counts: std::collections::HashMap<&str, usize> =
                        std::collections::HashMap::new();
                    for s in &u.stories {
                        if s.guid.starts_with("synth:") && s.link.is_empty() {
                            *synth_title_counts.entry(s.title.as_str()).or_insert(0) += 1;
                        }
                    }

                    for s in &u.stories {
                        // Rekey unambiguous legacy title-based fallback stories in place so read state persists.
                        if s.guid.starts_with("synth:")
                            && s.link.is_empty()
                            && !explicit_guids.contains(s.title.as_str())
                            && synth_title_counts.get(s.title.as_str()) == Some(&1)
                        {
                            let exists: bool = has_guid
                                .query_row(params![u.feed_id, s.guid], |r| r.get::<_, i64>(0))?
                                != 0;
                            if !exists {
                                let matches: Vec<i64> = find_legacy
                                    .query_map(params![u.feed_id, s.title], |r| r.get(0))?
                                    .collect::<rusqlite::Result<Vec<_>>>()?;
                                if matches.len() == 1 {
                                    let changed = rekey_story.execute(params![
                                        s.guid,
                                        s.title,
                                        s.body,
                                        s.published_at,
                                        matches[0],
                                    ])?;
                                    changed_total += changed;
                                    continue;
                                }
                            }
                        }

                        let changed = upsert_story.execute(params![
                            u.feed_id,
                            s.guid,
                            s.title,
                            s.link,
                            s.body,
                            s.published_at,
                        ])?;
                        changed_total += changed;
                    }
                }
            }

            tx.commit()?;
            Ok(changed_total)
        })
    }

    /// Always preserves the caller's explicit feed-ID predicate (never widens scope on retry).
    fn effective_scope<'a>(&self, feed_ids: Option<&'a [i64]>) -> Result<Option<&'a [i64]>> {
        Ok(feed_ids)
    }

    fn push_feed_filter(sql: &mut String, args: &mut Vec<Value>, column: &str, ids: &[i64]) {
        if ids.len() == 1 {
            sql.push_str(&format!("{column} = ?"));
            args.push(Value::Integer(ids[0]));
        } else {
            sql.push_str(&format!("{column} IN ("));
            for (i, id) in ids.iter().enumerate() {
                if i > 0 {
                    sql.push(',');
                }
                sql.push('?');
                args.push(Value::Integer(*id));
            }
            sql.push(')');
        }
    }

    /// Counts matching stories for an optional single feed and search query.
    pub fn count_stories(&self, feed_id: Option<i64>, query: &str) -> Result<usize> {
        let single = feed_id.map(|id| [id]);
        self.count_stories_in(single.as_ref().map(|a| &a[..]), query)
    }

    /// Counts matching stories strictly scoped to `feed_ids` (`None` means entire DB).
    pub fn count_stories_in(&self, feed_ids: Option<&[i64]>, query: &str) -> Result<usize> {
        let scope = self.effective_scope(feed_ids)?;
        if matches!(scope, Some([])) {
            return Ok(0);
        }
        let q = query.trim();
        let mut sql = String::new();
        let mut args: Vec<Value> = Vec::new();

        if q.is_empty() {
            sql.push_str("SELECT COUNT(*) FROM stories");
            if let Some(ids) = scope {
                sql.push_str(" WHERE ");
                Self::push_feed_filter(&mut sql, &mut args, "feed_id", ids);
            }
        } else if let Some(fts) = build_fts_query(q) {
            if let Some(ids) = scope {
                sql.push_str(
                    "SELECT COUNT(*) FROM stories_fts
                     JOIN stories s ON s.id = stories_fts.rowid
                     WHERE stories_fts MATCH ? AND ",
                );
                args.push(Value::Text(fts));
                Self::push_feed_filter(&mut sql, &mut args, "s.feed_id", ids);
            } else {
                sql.push_str("SELECT COUNT(*) FROM stories_fts WHERE stories_fts MATCH ?");
                args.push(Value::Text(fts));
            }
        } else {
            let pat = escape_like_pattern(q);
            sql.push_str("SELECT COUNT(*) FROM stories WHERE ");
            if let Some(ids) = scope {
                Self::push_feed_filter(&mut sql, &mut args, "feed_id", ids);
                sql.push_str(" AND ");
            }
            sql.push_str("(title LIKE ? ESCAPE '\\' OR body LIKE ? ESCAPE '\\')");
            args.push(Value::Text(pat.clone()));
            args.push(Value::Text(pat));
        }

        let count: i64 = self
            .conn
            .query_row(&sql, params_from_iter(args), |r| r.get(0))?;
        Ok(count as usize)
    }

    /// Fetches a bounded slice of story summaries for an optional single feed.
    pub fn query_stories_window(
        &self,
        feed_id: Option<i64>,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<StorySummary>> {
        let single = feed_id.map(|id| [id]);
        self.query_stories_window_in(single.as_ref().map(|a| &a[..]), query, offset, limit)
    }

    /// Fetches a bounded slice of story summaries strictly scoped to `feed_ids`.
    pub fn query_stories_window_in(
        &self,
        feed_ids: Option<&[i64]>,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<StorySummary>> {
        let scope = self.effective_scope(feed_ids)?;
        if matches!(scope, Some([])) || limit == 0 {
            return Ok(Vec::new());
        }
        let q = query.trim();
        let mut sql = String::new();
        let mut args: Vec<Value> = Vec::new();

        if q.is_empty() {
            sql.push_str("SELECT id, feed_id, title, link, published_at, is_read FROM stories");
            if let Some(ids) = scope {
                // Keep the explicit scope filter, but steer SQLite onto idx_stories_pub
                // instead of sorting all matching rows when scoping over most feeds.
                let col = if ids.len() > 1 {
                    let total_feeds: i64 =
                        self.conn
                            .query_row("SELECT COUNT(*) FROM feeds", [], |r| r.get(0))?;
                    if (ids.len() as i64).saturating_mul(4) >= total_feeds.saturating_mul(3) {
                        "+feed_id"
                    } else {
                        "feed_id"
                    }
                } else {
                    "feed_id"
                };
                sql.push_str(" WHERE ");
                Self::push_feed_filter(&mut sql, &mut args, col, ids);
            }
            sql.push_str(" ORDER BY published_at DESC, id DESC LIMIT ? OFFSET ?");
        } else if let Some(fts) = build_fts_query(q) {
            sql.push_str(
                "SELECT s.id, s.feed_id, s.title, s.link, s.published_at, s.is_read
                 FROM stories_fts
                 JOIN stories s ON s.id = stories_fts.rowid
                 WHERE stories_fts MATCH ?",
            );
            args.push(Value::Text(fts));
            if let Some(ids) = scope {
                sql.push_str(" AND ");
                Self::push_feed_filter(&mut sql, &mut args, "s.feed_id", ids);
            }
            sql.push_str(" ORDER BY stories_fts.rowid DESC LIMIT ? OFFSET ?");
        } else {
            let pat = escape_like_pattern(q);
            sql.push_str(
                "SELECT id, feed_id, title, link, published_at, is_read FROM stories WHERE ",
            );
            if let Some(ids) = scope {
                Self::push_feed_filter(&mut sql, &mut args, "feed_id", ids);
                sql.push_str(" AND ");
            }
            sql.push_str(
                "(title LIKE ? ESCAPE '\\' OR body LIKE ? ESCAPE '\\')
                 ORDER BY published_at DESC, id DESC LIMIT ? OFFSET ?",
            );
            args.push(Value::Text(pat.clone()));
            args.push(Value::Text(pat));
        }

        args.push(Value::Integer(limit as i64));
        args.push(Value::Integer(offset as i64));

        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params_from_iter(args), |row| {
            Ok(StorySummary {
                id: row.get(0)?,
                feed_id: row.get(1)?,
                title: row.get(2)?,
                link: row.get(3)?,
                published_at: row.get(4)?,
                is_read: row.get::<_, i64>(5)? != 0,
            })
        })?;
        let mut out = Vec::with_capacity(limit.min(256));
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Finds the 0-based position of `story_id` in the active query and feed scope.
    pub fn find_story_index_in(
        &self,
        feed_ids: Option<&[i64]>,
        query: &str,
        story_id: i64,
    ) -> Result<Option<usize>> {
        let scope = self.effective_scope(feed_ids)?;
        if matches!(scope, Some([])) {
            return Ok(None);
        }
        let Some((pub_at, feed_id)) = self
            .conn
            .query_row(
                "SELECT published_at, feed_id FROM stories WHERE id = ?1",
                params![story_id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        if let Some(ids) = scope {
            if !ids.contains(&feed_id) {
                return Ok(None);
            }
        }

        let q = query.trim();
        let mut sql = String::new();
        let mut args: Vec<Value> = Vec::new();

        if q.is_empty() {
            sql.push_str(
                "SELECT COUNT(*) FROM stories
                 WHERE (published_at > ? OR (published_at = ? AND id > ?))",
            );
            args.push(Value::Integer(pub_at));
            args.push(Value::Integer(pub_at));
            args.push(Value::Integer(story_id));
            if let Some(ids) = scope {
                sql.push_str(" AND ");
                Self::push_feed_filter(&mut sql, &mut args, "feed_id", ids);
            }
        } else if let Some(fts) = build_fts_query(q) {
            // Confirm the story still matches the FTS query.
            let matches: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM stories_fts WHERE stories_fts MATCH ?1 AND rowid = ?2)",
                params![fts, story_id],
                |r| r.get::<_, i64>(0),
            )? != 0;
            if !matches {
                return Ok(None);
            }
            sql.push_str(
                "SELECT COUNT(*) FROM stories_fts
                 JOIN stories s ON s.id = stories_fts.rowid
                 WHERE stories_fts MATCH ? AND stories_fts.rowid > ?",
            );
            args.push(Value::Text(fts));
            args.push(Value::Integer(story_id));
            if let Some(ids) = scope {
                sql.push_str(" AND ");
                Self::push_feed_filter(&mut sql, &mut args, "s.feed_id", ids);
            }
        } else {
            let pat = escape_like_pattern(q);
            let matches: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM stories WHERE id = ?1 AND (title LIKE ?2 ESCAPE '\\' OR body LIKE ?2 ESCAPE '\\'))",
                params![story_id, pat],
                |r| r.get::<_, i64>(0),
            )? != 0;
            if !matches {
                return Ok(None);
            }
            sql.push_str(
                "SELECT COUNT(*) FROM stories
                 WHERE (published_at > ? OR (published_at = ? AND id > ?))
                 AND (title LIKE ? ESCAPE '\\' OR body LIKE ? ESCAPE '\\')",
            );
            args.push(Value::Integer(pub_at));
            args.push(Value::Integer(pub_at));
            args.push(Value::Integer(story_id));
            args.push(Value::Text(pat.clone()));
            args.push(Value::Text(pat));
            if let Some(ids) = scope {
                sql.push_str(" AND ");
                Self::push_feed_filter(&mut sql, &mut args, "feed_id", ids);
            }
        }

        let pos: i64 = self
            .conn
            .query_row(&sql, params_from_iter(args), |r| r.get(0))?;
        Ok(Some(pos as usize))
    }

    /// Loads the full body for a single story by primary key.
    pub fn get_story_body(&self, story_id: i64) -> Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT body FROM stories WHERE id = ?1")?;
        Ok(stmt.query_row(params![story_id], |r| r.get(0)).optional()?)
    }

    /// Marks a single story read (`true`) or unread (`false`), retrying on busy lock.
    pub fn set_story_read(&self, story_id: i64, is_read: bool) -> Result<()> {
        retry_on_busy(|| {
            let mut stmt = self
                .conn
                .prepare_cached("UPDATE stories SET is_read = ?1 WHERE id = ?2")?;
            stmt.execute(params![if is_read { 1i64 } else { 0i64 }, story_id])?;
            Ok(())
        })
    }

    /// Marks all stories in an optional single feed (or entire DB) as read.
    pub fn mark_all_read(&self, feed_id: Option<i64>) -> Result<()> {
        let single = feed_id.map(|id| [id]);
        self.mark_all_read_in(single.as_ref().map(|a| &a[..]))
    }

    /// Marks all unread stories strictly within `feed_ids` (`None` means entire DB) as read.
    pub fn mark_all_read_in(&self, feed_ids: Option<&[i64]>) -> Result<()> {
        let scope = self.effective_scope(feed_ids)?;
        if matches!(scope, Some([])) {
            return Ok(());
        }
        let mut sql = String::from("UPDATE stories SET is_read = 1 WHERE is_read = 0");
        let mut args: Vec<Value> = Vec::new();
        if let Some(ids) = scope {
            sql.push_str(" AND ");
            Self::push_feed_filter(&mut sql, &mut args, "feed_id", ids);
        }
        retry_on_busy(|| {
            self.conn.execute(&sql, params_from_iter(args.clone()))?;
            Ok(())
        })
    }
}

/// Converts a user search query into a safe FTS5 query expression.
/// Uses exact token matching to avoid O(unique_terms) prefix explosions on 100k+ stories;
/// users may append `*` to a token for explicit prefix matching.
/// Returns `None` when the query contains literal LIKE characters (`%`, `_`) or has no
/// alphanumeric tokens (caller falls back to escaped `LIKE`).
fn build_fts_query(q: &str) -> Option<String> {
    if q.contains('%') || q.contains('_') || !q.chars().any(|c| c.is_alphanumeric()) {
        return None;
    }
    let mut parts = Vec::new();
    let mut token = String::new();
    for ch in q.chars() {
        if ch.is_alphanumeric() {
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
                    replace_validators: true,
                    generation: None,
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

            assert_eq!(store.count_stories(None, "needle0001x00001").unwrap(), 1);
            let hits = store
                .query_stories_window(None, "needle0001x00001", 0, 10)
                .unwrap();
            assert_eq!(hits[0].title, "Rust release notes");
        }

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

    #[test]
    fn corrections_update_story_and_fts_while_preserving_read_state() {
        let dir = tempdir().unwrap();
        let mut store = Store::open(dir.path().join("corrections.db")).unwrap();
        let fid = store
            .ensure_feeds(&["http://example.com/rss".to_string()])
            .unwrap()[0]
            .id;

        store
            .apply_feed_updates(&[FeedUpdate {
                feed_id: fid,
                title: Some("Feed".into()),
                etag: None,
                last_modified: None,
                replace_validators: true,
                generation: None,
                error: None,
                stories: vec![ParsedStory {
                    guid: "g1".into(),
                    title: "Original title".into(),
                    link: "http://example.com/1".into(),
                    body: "oldtoken".into(),
                    published_at: 100,
                }],
            }])
            .unwrap();
        let sid = store.query_stories_window(None, "", 0, 10).unwrap()[0].id;
        store.set_story_read(sid, true).unwrap();

        let changed = store
            .apply_feed_updates(&[FeedUpdate {
                feed_id: fid,
                title: Some("Feed".into()),
                etag: None,
                last_modified: None,
                replace_validators: true,
                generation: None,
                error: None,
                stories: vec![ParsedStory {
                    guid: "g1".into(),
                    title: "Corrected title".into(),
                    link: "http://example.com/1-fixed".into(),
                    body: "newtoken".into(),
                    published_at: 150,
                }],
            }])
            .unwrap();
        assert_eq!(changed, 1);

        let win = store.query_stories_window(None, "", 0, 10).unwrap();
        assert_eq!(win[0].title, "Corrected title");
        assert_eq!(win[0].link, "http://example.com/1-fixed");
        assert!(win[0].is_read, "correction must preserve read state");
        assert_eq!(store.count_stories(None, "oldtoken").unwrap(), 0);
        assert_eq!(store.count_stories(None, "newtoken").unwrap(), 1);
    }

    #[test]
    fn validator_metadata_updates_on_304_and_clears_on_validatorless_200() {
        let dir = tempdir().unwrap();
        let mut store = Store::open(dir.path().join("meta.db")).unwrap();
        let fid = store
            .ensure_feeds(&["http://example.com/rss".to_string()])
            .unwrap()[0]
            .id;

        store
            .apply_feed_updates(&[FeedUpdate {
                feed_id: fid,
                title: Some("Feed".into()),
                etag: Some("\"old\"".into()),
                last_modified: Some("Mon, 01 Jan 2024 00:00:00 GMT".into()),
                replace_validators: true,
                generation: None,
                error: None,
                stories: Vec::new(),
            }])
            .unwrap();

        // Simulate transient HTTP 500 error (must keep existing validators).
        store
            .apply_feed_updates(&[FeedUpdate {
                feed_id: fid,
                title: None,
                etag: None,
                last_modified: None,
                replace_validators: false,
                generation: None,
                error: Some("HTTP 500".into()),
                stories: Vec::new(),
            }])
            .unwrap();
        let f = store.list_feeds().unwrap().pop().unwrap();
        assert_eq!(f.last_error.as_deref(), Some("HTTP 500"));
        assert_eq!(f.etag.as_deref(), Some("\"old\""));

        // Simulate 304 with updated ETag (must clear error and update ETag).
        store
            .apply_feed_updates(&[FeedUpdate {
                feed_id: fid,
                title: None,
                etag: Some("\"new\"".into()),
                last_modified: None,
                replace_validators: false,
                generation: None,
                error: None,
                stories: Vec::new(),
            }])
            .unwrap();
        let f = store.list_feeds().unwrap().pop().unwrap();
        assert_eq!(f.last_error, None);
        assert_eq!(f.etag.as_deref(), Some("\"new\""));
        assert_eq!(
            f.last_modified.as_deref(),
            Some("Mon, 01 Jan 2024 00:00:00 GMT")
        );

        // Simulate validator-less 200 (must clear both validators).
        store
            .apply_feed_updates(&[FeedUpdate {
                feed_id: fid,
                title: None,
                etag: None,
                last_modified: None,
                replace_validators: true,
                generation: None,
                error: None,
                stories: Vec::new(),
            }])
            .unwrap();
        let f = store.list_feeds().unwrap().pop().unwrap();
        assert_eq!(f.etag, None);
        assert_eq!(f.last_modified, None);
    }

    #[test]
    fn escapes_like_wildcards_in_literal_search() {
        let dir = tempdir().unwrap();
        let mut store = Store::open(dir.path().join("like.db")).unwrap();
        let fid = store
            .ensure_feeds(&["http://example.com/rss".to_string()])
            .unwrap()[0]
            .id;

        store
            .apply_feed_updates(&[FeedUpdate {
                feed_id: fid,
                title: Some("Feed".into()),
                etag: None,
                last_modified: None,
                replace_validators: true,
                generation: None,
                error: None,
                stories: vec![
                    ParsedStory {
                        guid: "1".into(),
                        title: "Discount 50% off".into(),
                        link: "".into(),
                        body: "sale".into(),
                        published_at: 200,
                    },
                    ParsedStory {
                        guid: "2".into(),
                        title: "Plain article".into(),
                        link: "".into(),
                        body: "nothing special".into(),
                        published_at: 100,
                    },
                    ParsedStory {
                        guid: "3".into(),
                        title: "Has_underscore".into(),
                        link: "".into(),
                        body: "text".into(),
                        published_at: 50,
                    },
                ],
            }])
            .unwrap();

        assert_eq!(store.count_stories(None, "%").unwrap(), 1);
        assert_eq!(store.count_stories(None, "_").unwrap(), 1);
        assert_eq!(
            store.query_stories_window(None, "%", 0, 10).unwrap()[0].title,
            "Discount 50% off"
        );
    }

    #[test]
    fn scopes_queries_and_mark_all_read_to_active_feed_set() {
        let dir = tempdir().unwrap();
        let mut store = Store::open(dir.path().join("scope.db")).unwrap();
        let feeds = store
            .ensure_feeds(&[
                "http://a.example/rss".to_string(),
                "http://b.example/rss".to_string(),
            ])
            .unwrap();
        let (fa, fb) = (feeds[0].id, feeds[1].id);
        store
            .apply_feed_updates(&[
                FeedUpdate {
                    feed_id: fa,
                    title: Some("A".into()),
                    etag: None,
                    last_modified: None,
                    replace_validators: true,
                    generation: None,
                    error: None,
                    stories: vec![ParsedStory {
                        guid: "a1".into(),
                        title: "Story A".into(),
                        link: "".into(),
                        body: "A".into(),
                        published_at: 100,
                    }],
                },
                FeedUpdate {
                    feed_id: fb,
                    title: Some("B".into()),
                    etag: None,
                    last_modified: None,
                    replace_validators: true,
                    generation: None,
                    error: None,
                    stories: vec![ParsedStory {
                        guid: "b1".into(),
                        title: "Story B".into(),
                        link: "".into(),
                        body: "B".into(),
                        published_at: 200,
                    }],
                },
            ])
            .unwrap();

        assert_eq!(store.count_stories_in(Some(&[fa]), "").unwrap(), 1);
        assert_eq!(
            store
                .query_stories_window_in(Some(&[fa]), "", 0, 10)
                .unwrap()[0]
                .title,
            "Story A"
        );
        store.mark_all_read_in(Some(&[fa])).unwrap();
        let after = store.list_feeds().unwrap();
        assert_eq!(after[0].unread_count, 0);
        assert_eq!(after[1].unread_count, 1, "feed B must stay unread");
    }

    #[test]
    fn finding_02_rejects_superseded_refresh_generation() {
        let dir = tempdir().unwrap();
        let mut store = Store::open(dir.path().join("gen.db")).unwrap();
        let fid = store
            .ensure_feeds(&["http://example.com/rss".to_string()])
            .unwrap()[0]
            .id;

        let gen1 = store.allocate_refresh_gens(&[fid]).unwrap()[&fid];
        let gen2 = store.allocate_refresh_gens(&[fid]).unwrap()[&fid];
        assert!(gen2 > gen1);

        // Newer refresh commits first.
        store
            .apply_feed_updates(&[FeedUpdate {
                feed_id: fid,
                title: Some("New Feed".into()),
                etag: Some("\"v2\"".into()),
                last_modified: None,
                replace_validators: true,
                generation: Some(gen2),
                error: None,
                stories: vec![ParsedStory {
                    guid: "g1".into(),
                    title: "Corrected Title".into(),
                    link: "http://example.com/1".into(),
                    body: "new body".into(),
                    published_at: 100,
                }],
            }])
            .unwrap();

        // Older delayed refresh arrives later and MUST be ignored.
        let changed = store
            .apply_feed_updates(&[FeedUpdate {
                feed_id: fid,
                title: Some("Old Feed".into()),
                etag: Some("\"v1\"".into()),
                last_modified: None,
                replace_validators: true,
                generation: Some(gen1),
                error: None,
                stories: vec![ParsedStory {
                    guid: "g1".into(),
                    title: "Stale Title".into(),
                    link: "http://example.com/1".into(),
                    body: "old body".into(),
                    published_at: 100,
                }],
            }])
            .unwrap();
        assert_eq!(changed, 0);
        let feed = store.list_feeds().unwrap().pop().unwrap();
        assert_eq!(feed.title, "New Feed");
        assert_eq!(feed.etag.as_deref(), Some("\"v2\""));
        let story = store
            .query_stories_window(Some(fid), "", 0, 10)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(story.title, "Corrected Title");
    }
}
