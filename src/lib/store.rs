//! SQLite-backed offline storage with WAL mode, windowed queries, and read state.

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
    has_budget: bool,
    migrated: bool,
}

const SCHEMA_VERSION: i64 = 2;

const WRITE_RETRY_BACKOFFS_MS: &[u64] = &[20, 50, 100, 200, 400];

fn is_duplicate_column_error(err: &rusqlite::Error) -> bool {
    err.to_string()
        .to_ascii_lowercase()
        .contains("duplicate column name")
}

fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name=?1)"),
        params![column],
        |r| r.get::<_, i64>(0),
    )
    .map(|v| v != 0)
}

fn add_column_if_missing(
    conn: &Connection,
    table: &str,
    column: &str,
    alter_sql: &str,
) -> Result<bool> {
    if has_column(conn, table, column)? {
        return Ok(false);
    }
    let mut attempt = 0usize;
    loop {
        match conn.execute(alter_sql, []) {
            Ok(_) => return Ok(true),
            Err(err) if is_duplicate_column_error(&err) => return Ok(false),
            Err(err) if is_busy_error(&err) && attempt < WRITE_RETRY_BACKOFFS_MS.len() => {
                std::thread::sleep(Duration::from_millis(WRITE_RETRY_BACKOFFS_MS[attempt]));
                attempt += 1;
            }
            Err(err) => return Err(err.into()),
        }
    }
}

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
        conn.create_scalar_function(
            "unicode_contains",
            2,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| {
                let hay = ctx.get_raw(0).as_str().unwrap_or("");
                let needle_lower = ctx.get_raw(1).as_str().unwrap_or("");
                Ok(hay.to_lowercase().contains(needle_lower))
            },
        )?;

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
        let has_stories: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='stories')",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|v| v != 0)
            .unwrap_or(false);

        if !has_stories {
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
                        refresh_gen INTEGER NOT NULL DEFAULT 0,
                        committed_gen INTEGER NOT NULL DEFAULT 0
                    );

                    CREATE TABLE IF NOT EXISTS stories (
                        id INTEGER PRIMARY KEY,
                        feed_id INTEGER NOT NULL REFERENCES feeds(id) ON DELETE CASCADE,
                        guid TEXT NOT NULL,
                        title TEXT NOT NULL,
                        link TEXT NOT NULL,
                        body TEXT NOT NULL,
                        published_at INTEGER NOT NULL,
                        budget REAL,
                        is_read INTEGER NOT NULL DEFAULT 0,
                        UNIQUE(feed_id, guid)
                    );

                    CREATE INDEX IF NOT EXISTS idx_stories_pub
                        ON stories(published_at DESC, budget DESC, id DESC);
                    CREATE INDEX IF NOT EXISTS idx_stories_feed_pub
                        ON stories(feed_id, published_at DESC, budget DESC, id DESC);
                    CREATE INDEX IF NOT EXISTS idx_stories_unread
                        ON stories(feed_id) WHERE is_read = 0;
                    PRAGMA user_version = 2;
                    ",
                )
            })?;
        }

        // Read-only schema check so opening an old cache never blocks on a write lock.
        let has_budget = !has_stories || has_column(&conn, "stories", "budget")?;
        let user_version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap_or(0);
        let migrated = !has_stories || (has_budget && user_version >= SCHEMA_VERSION);
        Ok(Self {
            conn,
            path,
            has_budget,
            migrated,
        })
    }

    fn ensure_migrated(&mut self) -> Result<()> {
        if self.migrated {
            return Ok(());
        }
        add_column_if_missing(
            &self.conn,
            "feeds",
            "refresh_gen",
            "ALTER TABLE feeds ADD COLUMN refresh_gen INTEGER NOT NULL DEFAULT 0",
        )?;
        add_column_if_missing(
            &self.conn,
            "feeds",
            "committed_gen",
            "ALTER TABLE feeds ADD COLUMN committed_gen INTEGER NOT NULL DEFAULT 0",
        )?;
        retry_on_busy(|| {
            let tx = self.conn.transaction()?;
            let ver: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            let has_budget = has_column(&tx, "stories", "budget")?;
            if !has_budget {
                match tx.execute("ALTER TABLE stories ADD COLUMN budget REAL", []) {
                    Ok(_) => {}
                    Err(e) if is_duplicate_column_error(&e) => {}
                    Err(e) => return Err(e),
                }
            }
            if ver < SCHEMA_VERSION || !has_budget {
                let mut stmt = tx.prepare(
                    "SELECT id, body FROM stories WHERE budget IS NULL AND body LIKE '%Budget: $%'",
                )?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(stmt);
                let mut upd = tx.prepare("UPDATE stories SET budget = ?1 WHERE id = ?2")?;
                for (id, body) in rows {
                    if let Some(b) =
                        crate::app::App::extract_budget(&body).filter(|v| v.is_finite())
                    {
                        upd.execute(params![b, id])?;
                    }
                }
                drop(upd);
                let idx_ok = |n: &str| {
                    tx.query_row(
                        "SELECT sql FROM sqlite_master WHERE type='index' AND name=?1",
                        params![n],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                    .map(|o| o.is_some_and(|s| s.to_ascii_lowercase().contains("budget")))
                };
                if !idx_ok("idx_stories_pub")? || !idx_ok("idx_stories_feed_pub")? {
                    tx.execute_batch(
                        "DROP INDEX IF EXISTS idx_stories_pub; DROP INDEX IF EXISTS idx_stories_feed_pub;
                         CREATE INDEX idx_stories_pub ON stories(published_at DESC, budget DESC, id DESC);
                         CREATE INDEX idx_stories_feed_pub ON stories(feed_id, published_at DESC, budget DESC, id DESC);",
                    )?;
                }
                tx.execute_batch(
                    "DROP TRIGGER IF EXISTS stories_ai; DROP TRIGGER IF EXISTS stories_ad;
                     DROP TRIGGER IF EXISTS stories_au; DROP TABLE IF EXISTS stories_fts;
                     PRAGMA user_version = 2;",
                )?;
            }
            tx.commit()
        })?;
        self.has_budget = true;
        self.migrated = true;
        Ok(())
    }

    /// Returns the filesystem path of this database.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Ensures every URL in `urls` has a row in `feeds` (single transaction, retries on busy).
    pub fn ensure_feeds(&mut self, urls: &[String]) -> Result<Vec<FeedRecord>> {
        self.ensure_migrated()?;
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
        self.ensure_migrated()?;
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
    /// Returns the number of inserted or corrected stories. Rejects stale updates against the
    /// last committed successful generation, rekeys unambiguous legacy title-only stories in
    /// place only when content matches, and preserves `is_read`.
    pub fn apply_feed_updates(&mut self, updates: &[FeedUpdate]) -> Result<usize> {
        if updates.is_empty() {
            return Ok(0);
        }
        self.ensure_migrated()?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        retry_on_busy(|| {
            let tx = self.conn.transaction()?;
            let mut changed_total = 0usize;

            {
                let mut get_committed =
                    tx.prepare_cached("SELECT committed_gen FROM feeds WHERE id = ?1")?;
                let mut upd_feed = tx.prepare_cached(
                    "UPDATE feeds
                     SET title = COALESCE(NULLIF(?1, ''), title),
                         etag = CASE WHEN ?7 THEN ?2 ELSE COALESCE(?2, etag) END,
                         last_modified = CASE WHEN ?7 THEN ?3 ELSE COALESCE(?3, last_modified) END,
                         last_error = ?4,
                         updated_at = ?5,
                         refresh_gen = CASE WHEN ?8 IS NULL THEN refresh_gen + 1 ELSE MAX(refresh_gen, ?8) END,
                         committed_gen = CASE
                             WHEN ?9 = 0 THEN committed_gen
                             WHEN ?8 IS NULL THEN refresh_gen + 1
                             ELSE MAX(committed_gen, ?8)
                         END
                     WHERE id = ?6",
                )?;
                let mut has_guid = tx.prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM stories WHERE feed_id = ?1 AND guid = ?2)",
                )?;
                let mut find_legacy = tx.prepare_cached(
                    "SELECT id FROM stories
                     WHERE feed_id = ?1 AND guid = ?2 AND link = ''
                       AND body = ?3 AND published_at = ?4",
                )?;
                let mut rekey_story = tx.prepare_cached(
                    "UPDATE stories SET guid = ?1, title = ?2, body = ?3, published_at = ?4, budget = ?5 WHERE id = ?6",
                )?;
                let mut upsert_story = tx.prepare_cached(
                    "INSERT INTO stories (feed_id, guid, title, link, body, published_at, budget)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(feed_id, guid) DO UPDATE SET
                         title = excluded.title,
                         link = excluded.link,
                         body = excluded.body,
                         published_at = excluded.published_at,
                         budget = excluded.budget
                     WHERE stories.title != excluded.title
                        OR stories.link != excluded.link
                        OR stories.body != excluded.body
                        OR stories.published_at != excluded.published_at
                        OR stories.budget IS NOT excluded.budget",
                )?;

                for u in updates {
                    let is_pure_error = u.error.is_some() && u.stories.is_empty();
                    if let Some(expected_gen) = u.generation {
                        let committed: Option<i64> = get_committed
                            .query_row(params![u.feed_id], |r| r.get(0))
                            .optional()?;
                        if let Some(cur) = committed {
                            if cur > expected_gen || (is_pure_error && cur >= expected_gen) {
                                // Superseded by a committed successful refresh; discard stale result.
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
                        if is_pure_error { 0i64 } else { 1i64 },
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
                        let budget =
                            crate::app::App::extract_budget(&s.body).filter(|v| v.is_finite());
                        // Rekey unambiguous legacy title-based fallback stories only when content matches.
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
                                    .query_map(
                                        params![u.feed_id, s.title, s.body, s.published_at],
                                        |r| r.get(0),
                                    )?
                                    .collect::<rusqlite::Result<Vec<_>>>()?;
                                if matches.len() == 1 {
                                    let changed = rekey_story.execute(params![
                                        s.guid,
                                        s.title,
                                        s.body,
                                        s.published_at,
                                        budget,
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
                            budget,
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

    fn push_search_clause(q: &str, sql: &mut String, args: &mut Vec<Value>) {
        if q.is_ascii() {
            let pat = escape_like_pattern(q);
            sql.push_str("(title LIKE ? ESCAPE '\\' OR body LIKE ? ESCAPE '\\')");
            args.push(Value::Text(pat.clone()));
            args.push(Value::Text(pat));
        } else {
            let lower = q.to_lowercase();
            sql.push_str("(unicode_contains(title, ?) OR unicode_contains(body, ?))");
            args.push(Value::Text(lower.clone()));
            args.push(Value::Text(lower));
        }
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
        } else {
            sql.push_str("SELECT COUNT(*) FROM stories WHERE ");
            if let Some(ids) = scope {
                Self::push_feed_filter(&mut sql, &mut args, "feed_id", ids);
                sql.push_str(" AND ");
            }
            Self::push_search_clause(q, &mut sql, &mut args);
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

        let order_sql = if self.has_budget {
            " ORDER BY published_at DESC, budget DESC, id DESC LIMIT ? OFFSET ?"
        } else {
            " ORDER BY published_at DESC, id DESC LIMIT ? OFFSET ?"
        };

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
            sql.push_str(order_sql);
        } else {
            sql.push_str(
                "SELECT id, feed_id, title, link, published_at, is_read FROM stories WHERE ",
            );
            if let Some(ids) = scope {
                Self::push_feed_filter(&mut sql, &mut args, "feed_id", ids);
                sql.push_str(" AND ");
            }
            Self::push_search_clause(q, &mut sql, &mut args);
            sql.push_str(order_sql);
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
        let (pub_at, budget, feed_id) = if self.has_budget {
            let Some(row) = self
                .conn
                .query_row(
                    "SELECT published_at, budget, feed_id FROM stories WHERE id = ?1",
                    params![story_id],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, Option<f64>>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    },
                )
                .optional()?
            else {
                return Ok(None);
            };
            row
        } else {
            let Some((p, f)) = self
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
            (p, None, f)
        };
        if let Some(ids) = scope {
            if !ids.contains(&feed_id) {
                return Ok(None);
            }
        }

        let q = query.trim();
        let mut sql = String::new();
        let mut args: Vec<Value> = Vec::new();
        if !q.is_empty() {
            let mut chk_sql = String::from("SELECT EXISTS(SELECT 1 FROM stories WHERE id = ? AND ");
            let mut chk_args = vec![Value::Integer(story_id)];
            Self::push_search_clause(q, &mut chk_sql, &mut chk_args);
            chk_sql.push(')');
            if self
                .conn
                .query_row(&chk_sql, params_from_iter(chk_args), |r| r.get::<_, i64>(0))?
                == 0
            {
                return Ok(None);
            }
        }
        sql.push_str("SELECT COUNT(*) FROM stories WHERE ");
        if self.has_budget {
            let bv = budget.map(Value::Real).unwrap_or(Value::Null);
            sql.push_str(
                "(published_at > ? OR (published_at = ? AND (
                    (? IS NULL AND budget IS NOT NULL)
                    OR (? IS NOT NULL AND budget > ?)
                    OR (budget IS ? AND id > ?)
                )))",
            );
            args.extend([
                Value::Integer(pub_at),
                Value::Integer(pub_at),
                bv.clone(),
                bv.clone(),
                bv.clone(),
                bv,
                Value::Integer(story_id),
            ]);
        } else {
            sql.push_str("(published_at > ? OR (published_at = ? AND id > ?))");
            args.extend([
                Value::Integer(pub_at),
                Value::Integer(pub_at),
                Value::Integer(story_id),
            ]);
        }
        if !q.is_empty() {
            sql.push_str(" AND ");
            Self::push_search_clause(q, &mut sql, &mut args);
        }
        if let Some(ids) = scope {
            sql.push_str(" AND ");
            Self::push_feed_filter(&mut sql, &mut args, "feed_id", ids);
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn mk_story(guid: &str, title: &str, link: &str, body: &str, published_at: i64) -> ParsedStory {
        ParsedStory {
            guid: guid.into(),
            title: title.into(),
            link: link.into(),
            body: body.into(),
            published_at,
        }
    }

    fn mk_upd(feed_id: i64, title: Option<&str>, stories: Vec<ParsedStory>) -> FeedUpdate {
        FeedUpdate {
            feed_id,
            title: title.map(Into::into),
            etag: None,
            last_modified: None,
            replace_validators: true,
            generation: None,
            error: None,
            stories,
        }
    }

    #[test]
    fn persists_stories_read_state_and_search() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("test.db");

        {
            let mut store = Store::open(&db).unwrap();
            let feeds = store
                .ensure_feeds(&["http://example.com/rss".to_string()])
                .unwrap();
            let fid = feeds[0].id;

            let mut u = mk_upd(
                fid,
                Some("Example Feed"),
                vec![
                    mk_story(
                        "1",
                        "Rust release notes",
                        "http://example.com/1",
                        "Fast needle0001x00001 story",
                        200,
                    ),
                    mk_story(
                        "2",
                        "Older story",
                        "http://example.com/2",
                        "Plain body",
                        100,
                    ),
                ],
            );
            u.etag = Some("\"v1\"".into());
            assert_eq!(store.apply_feed_updates(&[u]).unwrap(), 2);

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
        assert!(win[0].is_read && !win[1].is_read);
        assert_eq!(
            store.get_story_body(win[0].id).unwrap().as_deref(),
            Some("Fast needle0001x00001 story")
        );
    }

    #[test]
    fn corrections_update_story_while_preserving_read_state() {
        let dir = tempdir().unwrap();
        let mut store = Store::open(dir.path().join("corrections.db")).unwrap();
        let fid = store
            .ensure_feeds(&["http://example.com/rss".into()])
            .unwrap()[0]
            .id;

        store
            .apply_feed_updates(&[mk_upd(
                fid,
                Some("Feed"),
                vec![mk_story(
                    "g1",
                    "Original title",
                    "http://example.com/1",
                    "oldtoken",
                    100,
                )],
            )])
            .unwrap();
        let sid = store.query_stories_window(None, "", 0, 10).unwrap()[0].id;
        store.set_story_read(sid, true).unwrap();

        let changed = store
            .apply_feed_updates(&[mk_upd(
                fid,
                Some("Feed"),
                vec![mk_story(
                    "g1",
                    "Corrected title",
                    "http://example.com/1-fixed",
                    "newtoken",
                    150,
                )],
            )])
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
            .ensure_feeds(&["http://example.com/rss".into()])
            .unwrap()[0]
            .id;

        let mut u = mk_upd(fid, Some("Feed"), Vec::new());
        u.etag = Some("\"old\"".into());
        u.last_modified = Some("Mon, 01 Jan 2024 00:00:00 GMT".into());
        store.apply_feed_updates(&[u]).unwrap();

        // Transient HTTP 500 keeps existing validators.
        let mut err_u = mk_upd(fid, None, Vec::new());
        err_u.replace_validators = false;
        err_u.error = Some("HTTP 500".into());
        store.apply_feed_updates(&[err_u]).unwrap();
        let f = store.list_feeds().unwrap().pop().unwrap();
        assert_eq!(f.last_error.as_deref(), Some("HTTP 500"));
        assert_eq!(f.etag.as_deref(), Some("\"old\""));

        // 304 with updated ETag clears error and updates ETag.
        let mut nm_u = mk_upd(fid, None, Vec::new());
        nm_u.replace_validators = false;
        nm_u.etag = Some("\"new\"".into());
        store.apply_feed_updates(&[nm_u]).unwrap();
        let f = store.list_feeds().unwrap().pop().unwrap();
        assert_eq!(f.last_error, None);
        assert_eq!(f.etag.as_deref(), Some("\"new\""));
        assert_eq!(
            f.last_modified.as_deref(),
            Some("Mon, 01 Jan 2024 00:00:00 GMT")
        );

        // Validator-less 200 clears both validators.
        store
            .apply_feed_updates(&[mk_upd(fid, None, Vec::new())])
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
            .ensure_feeds(&["http://example.com/rss".into()])
            .unwrap()[0]
            .id;
        store
            .apply_feed_updates(&[mk_upd(
                fid,
                Some("Feed"),
                vec![
                    mk_story("1", "Discount 50% off", "", "sale", 200),
                    mk_story("2", "Plain article", "", "nothing special", 100),
                    mk_story("3", "Has_underscore", "", "text", 50),
                ],
            )])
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
            .ensure_feeds(&["http://a.example/rss".into(), "http://b.example/rss".into()])
            .unwrap();
        let (fa, fb) = (feeds[0].id, feeds[1].id);
        store
            .apply_feed_updates(&[
                mk_upd(fa, Some("A"), vec![mk_story("a1", "Story A", "", "A", 100)]),
                mk_upd(fb, Some("B"), vec![mk_story("b1", "Story B", "", "B", 200)]),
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
            .ensure_feeds(&["http://example.com/rss".into()])
            .unwrap()[0]
            .id;
        let gen1 = store.allocate_refresh_gens(&[fid]).unwrap()[&fid];
        let gen2 = store.allocate_refresh_gens(&[fid]).unwrap()[&fid];
        assert!(gen2 > gen1);

        let mut u2 = mk_upd(
            fid,
            Some("New Feed"),
            vec![mk_story(
                "g1",
                "Corrected Title",
                "http://example.com/1",
                "new body",
                100,
            )],
        );
        u2.etag = Some("\"v2\"".into());
        u2.generation = Some(gen2);
        store.apply_feed_updates(&[u2]).unwrap();

        let mut u1 = mk_upd(
            fid,
            Some("Old Feed"),
            vec![mk_story(
                "g1",
                "Stale Title",
                "http://example.com/1",
                "old body",
                100,
            )],
        );
        u1.etag = Some("\"v1\"".into());
        u1.generation = Some(gen1);
        assert_eq!(store.apply_feed_updates(&[u1]).unwrap(), 0);

        let feed = store.list_feeds().unwrap().pop().unwrap();
        assert_eq!(feed.title, "New Feed");
        assert_eq!(feed.etag.as_deref(), Some("\"v2\""));
        assert_eq!(
            store.query_stories_window(Some(fid), "", 0, 10).unwrap()[0].title,
            "Corrected Title"
        );
    }

    #[test]
    fn equal_dates_sort_by_budget_desc_then_without_budget() {
        let dir = tempdir().unwrap();
        let mut store = Store::open(dir.path().join("budget.db")).unwrap();
        let fid = store
            .ensure_feeds(&["http://example.com/jobs".into()])
            .unwrap()[0]
            .id;
        store
            .apply_feed_updates(&[mk_upd(
                fid,
                Some("Jobs"),
                vec![
                    mk_story("none", "No Budget", "", "No amount", 1000),
                    mk_story("low", "Low", "", "Budget: $50", 1000),
                    mk_story("high", "High", "", "Budget: $500", 1000),
                    mk_story("newer", "Newer", "", "No amount", 2000),
                ],
            )])
            .unwrap();

        let rows = store.query_stories_window(Some(fid), "", 0, 10).unwrap();
        let titles: Vec<&str> = rows.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, vec!["Newer", "High", "Low", "No Budget"]);
        for (idx, row) in rows.iter().enumerate() {
            assert_eq!(
                store.find_story_index_in(Some(&[fid]), "", row.id).unwrap(),
                Some(idx)
            );
        }
    }

    #[test]
    fn add_column_if_missing_ignores_duplicate_column_race() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("race.db");
        let _ = Store::open(&db).unwrap();
        let conn = Connection::open(&db).unwrap();
        let res = conn.execute(
            "ALTER TABLE feeds ADD COLUMN refresh_gen INTEGER NOT NULL DEFAULT 0",
            [],
        );
        assert!(is_duplicate_column_error(&res.unwrap_err()));
        assert!(!add_column_if_missing(
            &conn,
            "feeds",
            "refresh_gen",
            "ALTER TABLE feeds ADD COLUMN refresh_gen INTEGER NOT NULL DEFAULT 0",
        )
        .unwrap());
    }

    #[test]
    fn title_only_rekey_does_not_replace_different_story_content() {
        let dir = tempdir().unwrap();
        let mut store = Store::open(dir.path().join("s1_rekey.db")).unwrap();
        let fid = store
            .ensure_feeds(&["http://example.com/bulletin".into()])
            .unwrap()[0]
            .id;

        store
            .apply_feed_updates(&[mk_upd(
                fid,
                Some("Bulletins"),
                vec![mk_story(
                    "Daily Bulletin",
                    "Daily Bulletin",
                    "",
                    "Monday update",
                    1_700_000_000,
                )],
            )])
            .unwrap();
        let mon_id = store.query_stories_window(Some(fid), "", 0, 10).unwrap()[0].id;
        store.set_story_read(mon_id, true).unwrap();

        let tuesday = crate::parser::parse_feed(
            br#"<?xml version="1.0"?><rss version="2.0"><channel><title>Bulletins</title>
            <item><title>Daily Bulletin</title><pubDate>Tue, 14 Nov 2023 22:13:20 GMT</pubDate>
            <description>Tuesday update</description></item></channel></rss>"#,
        )
        .unwrap();
        store
            .apply_feed_updates(&[mk_upd(fid, Some("Bulletins"), tuesday.stories)])
            .unwrap();

        let rows = store.query_stories_window(Some(fid), "", 0, 10).unwrap();
        assert_eq!(
            rows.len(),
            2,
            "Tuesday bulletin must not overwrite Monday bulletin"
        );
        let mon = rows.iter().find(|r| r.id == mon_id).unwrap();
        let tue = rows.iter().find(|r| r.id != mon_id).unwrap();
        assert!(mon.is_read && !tue.is_read);
        assert_eq!(
            store.get_story_body(mon.id).unwrap().as_deref(),
            Some("Monday update")
        );
        assert_eq!(
            store.get_story_body(tue.id).unwrap().as_deref(),
            Some("Tuesday update")
        );
    }

    #[test]
    fn uncommitted_or_failed_newer_gen_does_not_discard_earlier_valid_response() {
        let dir = tempdir().unwrap();
        let mut store = Store::open(dir.path().join("s5_gen.db")).unwrap();
        let fid = store
            .ensure_feeds(&["http://example.com/rss".into()])
            .unwrap()[0]
            .id;
        let gen1 = store.allocate_refresh_gens(&[fid]).unwrap()[&fid];
        let gen2 = store.allocate_refresh_gens(&[fid]).unwrap()[&fid];

        let mut fail2 = mk_upd(fid, None, Vec::new());
        fail2.replace_validators = false;
        fail2.generation = Some(gen2);
        fail2.error = Some("network error".into());
        store.apply_feed_updates(&[fail2]).unwrap();

        let mut ok1 = mk_upd(
            fid,
            Some("Feed"),
            vec![mk_story(
                "g1",
                "Story 1",
                "http://example.com/1",
                "Body 1",
                100,
            )],
        );
        ok1.etag = Some("\"v1\"".into());
        ok1.generation = Some(gen1);
        assert_eq!(store.apply_feed_updates(&[ok1]).unwrap(), 1);
        assert_eq!(store.count_stories(Some(fid), "").unwrap(), 1);
        assert!(store.list_feeds().unwrap()[0].last_error.is_none());
    }

    #[test]
    fn search_orders_by_date_then_budget_desc() {
        let dir = tempdir().unwrap();
        let mut store = Store::open(dir.path().join("s10_search.db")).unwrap();
        let fid = store
            .ensure_feeds(&["http://example.com/jobs".into()])
            .unwrap()[0]
            .id;
        store
            .apply_feed_updates(&[mk_upd(
                fid,
                Some("Jobs"),
                vec![
                    mk_story("1", "Rust low", "", "Budget: $100", 1000),
                    mk_story("2", "Rust high", "", "Budget: $500", 1000),
                    mk_story("3", "Rust newer", "", "No budget", 2000),
                ],
            )])
            .unwrap();
        let rows = store
            .query_stories_window(Some(fid), "rust", 0, 10)
            .unwrap();
        let titles: Vec<&str> = rows.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, vec!["Rust newer", "Rust high", "Rust low"]);
    }

    #[test]
    fn undated_incoming_item_does_not_rekey_dated_legacy_row() {
        let dir = tempdir().unwrap();
        let mut store = Store::open(dir.path().join("s1_date.db")).unwrap();
        let fid = store
            .ensure_feeds(&["http://example.com/dated".into()])
            .unwrap()[0]
            .id;
        store
            .apply_feed_updates(&[mk_upd(
                fid,
                Some("Dated"),
                vec![mk_story(
                    "Same Title",
                    "Same Title",
                    "",
                    "Identical body",
                    1_700_000_000,
                )],
            )])
            .unwrap();
        let old_id = store.query_stories_window(Some(fid), "", 0, 10).unwrap()[0].id;
        store.set_story_read(old_id, true).unwrap();
        let undated = crate::parser::parse_feed(br#"<rss><channel><title>Dated</title><item><title>Same Title</title><description>Identical body</description></item></channel></rss>"#).unwrap();
        store
            .apply_feed_updates(&[mk_upd(fid, Some("Dated"), undated.stories)])
            .unwrap();
        let rows = store.query_stories_window(Some(fid), "", 0, 10).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].published_at, 1_700_000_000);
        assert!(rows[0].is_read && !rows[1].is_read && rows[1].published_at == 0);
    }

    #[test]
    fn old_cache_opens_under_lock_and_migrates_budget_indexes_and_fts_on_write() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("old_cache.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE feeds(id INTEGER PRIMARY KEY,url TEXT NOT NULL UNIQUE,title TEXT NOT NULL DEFAULT '',etag TEXT,last_modified TEXT,last_error TEXT,updated_at INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE stories(id INTEGER PRIMARY KEY,feed_id INTEGER NOT NULL,guid TEXT NOT NULL,title TEXT NOT NULL,link TEXT NOT NULL,body TEXT NOT NULL,published_at INTEGER NOT NULL,is_read INTEGER NOT NULL DEFAULT 0,UNIQUE(feed_id,guid));
             CREATE INDEX idx_stories_pub ON stories(published_at DESC,id DESC);
             CREATE INDEX idx_stories_feed_pub ON stories(feed_id,published_at DESC,id DESC);
             CREATE VIRTUAL TABLE stories_fts USING fts5(title,body,content='stories',content_rowid='id');
             CREATE TRIGGER stories_ai AFTER INSERT ON stories BEGIN INSERT INTO stories_fts(rowid,title,body) VALUES(new.id,new.title,new.body); END;
             CREATE TRIGGER stories_ad AFTER DELETE ON stories BEGIN INSERT INTO stories_fts(stories_fts,rowid,title,body) VALUES('delete',old.id,old.title,old.body); END;
             CREATE TRIGGER stories_au AFTER UPDATE OF title,body ON stories BEGIN INSERT INTO stories_fts(stories_fts,rowid,title,body) VALUES('delete',old.id,old.title,old.body); INSERT INTO stories_fts(rowid,title,body) VALUES(new.id,new.title,new.body); END;
             INSERT INTO feeds(id,url,title) VALUES(1,'http://old.example/rss','Old');
             INSERT INTO stories(feed_id,guid,title,link,body,published_at) VALUES(1,'g1','Low','','Budget: $100',1000),(1,'g2','High','','Budget: $250',1000);",
        )
        .unwrap();
        conn.execute_batch("BEGIN EXCLUSIVE;").unwrap();
        let t0 = std::time::Instant::now();
        let mut reader = Store::open(&db).unwrap();
        assert!(t0.elapsed() < Duration::from_millis(200));
        assert_eq!(
            reader
                .query_stories_window(Some(1), "", 0, 10)
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            reader.find_story_index_in(Some(&[1]), "", 1).unwrap(),
            Some(1)
        );
        conn.execute_batch("ROLLBACK;").unwrap();
        reader
            .ensure_feeds(&["http://old.example/rss".into()])
            .unwrap();
        let rows = reader.query_stories_window(Some(1), "", 0, 10).unwrap();
        assert_eq!(
            (rows[0].title.as_str(), rows[1].title.as_str()),
            ("High", "Low")
        );
        let idx: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='index' AND name='idx_stories_pub'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(idx.to_ascii_lowercase().contains("budget"));
        let fts: i64 = conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE name IN('stories_fts','stories_ai','stories_ad','stories_au')", [], |r| r.get(0)).unwrap();
        assert_eq!(fts, 0);
    }

    #[test]
    fn unicode_search_matches_case_insensitively() {
        let dir = tempdir().unwrap();
        let mut store = Store::open(dir.path().join("n4_unicode.db")).unwrap();
        let fid = store
            .ensure_feeds(&["http://example.com/fr".into()])
            .unwrap()[0]
            .id;
        store
            .apply_feed_updates(&[mk_upd(
                fid,
                Some("FR"),
                vec![mk_story("1", "École de musique", "", "Paris", 100)],
            )])
            .unwrap();
        assert_eq!(store.count_stories(Some(fid), "école").unwrap(), 1);
        assert_eq!(
            store
                .query_stories_window(Some(fid), "école", 0, 10)
                .unwrap()[0]
                .title,
            "École de musique"
        );
    }
}
