//! Parallel, bounded, conditional HTTP feed fetcher with batched SQLite writes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use reqwest::header::{ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED};
use reqwest::{Client, StatusCode, Url};
use tokio::sync::{mpsc, Mutex, Semaphore};
use tokio::task::JoinHandle;

use crate::parser::parse_feed;
use crate::store::{FeedRecord, FeedUpdate, Store};

/// Limits and timeouts for background feed fetching.
#[derive(Debug, Clone)]
pub struct FetchConfig {
    /// Maximum number of feeds fetched concurrently across all hosts.
    pub max_concurrent: usize,
    /// Maximum concurrent fetches per host name.
    pub max_per_host: usize,
    /// TCP/TLS connect timeout per request.
    pub connect_timeout: Duration,
    /// Total request timeout (headers + full body) so slow or dripping feeds cannot hang.
    pub request_timeout: Duration,
    /// Maximum response size accepted for a single feed.
    pub max_body_bytes: usize,
}

impl Default for FetchConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 32,
            max_per_host: 8,
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(15),
            max_body_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Summary counts from a refresh pass.
#[derive(Debug, Clone, Default)]
pub struct FetchSummary {
    /// Number of feeds processed so far.
    pub completed: usize,
    /// Total number of feeds scheduled.
    pub total: usize,
    /// Newly inserted stories across all feeds.
    pub new_stories: usize,
    /// Number of feeds that returned HTTP 304 Not Modified.
    pub not_modified: usize,
    /// Number of feeds that failed (timeout, HTTP error, parse error, size limit).
    pub errors: usize,
}

/// Progress notifications sent from the background fetcher to the TUI.
#[derive(Debug, Clone)]
pub enum FetchEvent {
    /// A batch of feed updates has been committed to SQLite.
    BatchApplied(FetchSummary),
    /// All scheduled feeds have completed.
    Finished(FetchSummary),
}

enum FetchOutcome {
    Updated(FeedUpdate),
    NotModified(i64),
    Error(i64, String),
}

/// Target feed metadata needed for a conditional HTTP fetch.
#[derive(Debug, Clone)]
pub struct FetchTarget {
    /// SQLite feed row ID.
    pub id: i64,
    /// Feed URL.
    pub url: String,
    /// Previously stored `ETag`, if any.
    pub etag: Option<String>,
    /// Previously stored `Last-Modified`, if any.
    pub last_modified: Option<String>,
}

impl From<&FeedRecord> for FetchTarget {
    fn from(f: &FeedRecord) -> Self {
        Self {
            id: f.id,
            url: f.url.clone(),
            etag: f.etag.clone(),
            last_modified: f.last_modified.clone(),
        }
    }
}

/// Spawns a non-blocking background refresh that streams progress events on `events_tx`.
pub fn spawn_refresh(
    db_path: PathBuf,
    targets: Vec<FetchTarget>,
    config: FetchConfig,
    events_tx: mpsc::UnboundedSender<FetchEvent>,
) -> JoinHandle<FetchSummary> {
    tokio::spawn(async move {
        let summary = run_refresh(db_path, targets, config, Some(events_tx.clone())).await;
        let _ = events_tx.send(FetchEvent::Finished(summary.clone()));
        summary
    })
}

/// Runs a full parallel refresh to completion and returns the summary.
pub async fn refresh_all(
    db_path: PathBuf,
    targets: Vec<FetchTarget>,
    config: FetchConfig,
) -> FetchSummary {
    run_refresh(db_path, targets, config, None).await
}

async fn run_refresh(
    db_path: PathBuf,
    targets: Vec<FetchTarget>,
    config: FetchConfig,
    events_tx: Option<mpsc::UnboundedSender<FetchEvent>>,
) -> FetchSummary {
    let total = targets.len();
    if total == 0 {
        return FetchSummary::default();
    }

    let client = match Client::builder()
        .connect_timeout(config.connect_timeout)
        .timeout(config.request_timeout)
        .pool_max_idle_per_host(config.max_per_host)
        .user_agent("storyship/0.2")
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            log::error!("failed to build HTTP client: {e}");
            return FetchSummary {
                completed: total,
                total,
                errors: total,
                ..Default::default()
            };
        }
    };

    let (outcome_tx, outcome_rx) = mpsc::channel::<FetchOutcome>(128);

    // Dedicated SQLite writer thread so DB writes are batched and never block tokio workers.
    let writer_handle = tokio::task::spawn_blocking(move || {
        writer_loop(db_path, total, outcome_rx, events_tx)
    });

    let global_sem = Arc::new(Semaphore::new(config.max_concurrent.max(1)));
    let host_sems: Arc<Mutex<HashMap<String, Arc<Semaphore>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let mut handles = Vec::with_capacity(total);
    for target in targets {
        let client = client.clone();
        let global_sem = global_sem.clone();
        let host_sems = host_sems.clone();
        let tx = outcome_tx.clone();
        let max_per_host = config.max_per_host.max(1);
        let max_body_bytes = config.max_body_bytes;
        let req_timeout = config.request_timeout;

        handles.push(tokio::spawn(async move {
            let _global_permit = match global_sem.acquire_owned().await {
                Ok(p) => p,
                Err(_) => return,
            };

            let host_key = Url::parse(&target.url)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
                .unwrap_or_else(|| "unknown".to_string());

            let host_sem = {
                let mut map = host_sems.lock().await;
                map.entry(host_key)
                    .or_insert_with(|| Arc::new(Semaphore::new(max_per_host)))
                    .clone()
            };
            let _host_permit = match host_sem.acquire_owned().await {
                Ok(p) => p,
                Err(_) => return,
            };

            let outcome = match tokio::time::timeout(
                req_timeout,
                fetch_one(&client, &target, max_body_bytes),
            )
            .await
            {
                Ok(Ok(o)) => o,
                Ok(Err(e)) => FetchOutcome::Error(target.id, e.to_string()),
                Err(_) => FetchOutcome::Error(target.id, "request timed out".to_string()),
            };
            let _ = tx.send(outcome).await;
        }));
    }

    drop(outcome_tx);
    for h in handles {
        let _ = h.await;
    }

    writer_handle.await.unwrap_or_else(|_| FetchSummary {
        completed: total,
        total,
        errors: total,
        ..Default::default()
    })
}

async fn fetch_one(
    client: &Client,
    target: &FetchTarget,
    max_body_bytes: usize,
) -> Result<FetchOutcome> {
    let mut req = client.get(&target.url);
    if let Some(etag) = &target.etag {
        if !etag.is_empty() {
            req = req.header(IF_NONE_MATCH, etag);
        }
    }
    if let Some(lm) = &target.last_modified {
        if !lm.is_empty() {
            req = req.header(IF_MODIFIED_SINCE, lm);
        }
    }

    let mut resp = req.send().await?;
    let status = resp.status();
    if status == StatusCode::NOT_MODIFIED {
        return Ok(FetchOutcome::NotModified(target.id));
    }
    if !status.is_success() {
        return Err(anyhow!("HTTP {status}"));
    }

    let etag = resp
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let last_modified = resp
        .headers()
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if body.len().saturating_add(chunk.len()) > max_body_bytes {
            return Err(anyhow!("feed exceeds {max_body_bytes} byte limit"));
        }
        body.extend_from_slice(&chunk);
    }

    let parsed = tokio::task::spawn_blocking(move || parse_feed(&body)).await??;
    Ok(FetchOutcome::Updated(FeedUpdate {
        feed_id: target.id,
        title: if parsed.title.is_empty() {
            None
        } else {
            Some(parsed.title)
        },
        etag,
        last_modified,
        error: None,
        stories: parsed.stories,
    }))
}

fn writer_loop(
    db_path: PathBuf,
    total: usize,
    mut rx: mpsc::Receiver<FetchOutcome>,
    events_tx: Option<mpsc::UnboundedSender<FetchEvent>>,
) -> FetchSummary {
    let mut store = match Store::open(&db_path) {
        Ok(s) => s,
        Err(e) => {
            log::error!("writer failed to open store: {e}");
            return FetchSummary {
                completed: total,
                total,
                errors: total,
                ..Default::default()
            };
        }
    };

    let mut summary = FetchSummary {
        total,
        ..Default::default()
    };
    let mut batch: Vec<FeedUpdate> = Vec::with_capacity(32);

    while let Some(outcome) = rx.blocking_recv() {
        record_outcome(outcome, &mut summary, &mut batch);
        // Drain any immediately available outcomes to coalesce into one SQLite transaction.
        while batch.len() < 32 {
            match rx.try_recv() {
                Ok(o) => record_outcome(o, &mut summary, &mut batch),
                Err(_) => break,
            }
        }

        if !batch.is_empty() {
            match store.apply_feed_updates(&batch) {
                Ok(n) => summary.new_stories += n,
                Err(e) => log::error!("sqlite batch commit failed: {e}"),
            }
            batch.clear();
        }
        if let Some(tx) = &events_tx {
            let _ = tx.send(FetchEvent::BatchApplied(summary.clone()));
        }
    }

    if !batch.is_empty() {
        if let Ok(n) = store.apply_feed_updates(&batch) {
            summary.new_stories += n;
        }
    }

    summary
}

fn record_outcome(
    outcome: FetchOutcome,
    summary: &mut FetchSummary,
    batch: &mut Vec<FeedUpdate>,
) {
    summary.completed += 1;
    match outcome {
        FetchOutcome::Updated(u) => batch.push(u),
        FetchOutcome::NotModified(_) => summary.not_modified += 1,
        FetchOutcome::Error(feed_id, msg) => {
            summary.errors += 1;
            batch.push(FeedUpdate {
                feed_id,
                title: None,
                etag: None,
                last_modified: None,
                error: Some(msg),
                stories: Vec::new(),
            });
        }
    }
}
