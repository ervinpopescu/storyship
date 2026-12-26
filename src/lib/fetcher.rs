//! Parallel, bounded, conditional HTTP feed fetcher with redirect safety and batched SQLite writes.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use hyper::client::connect::dns::Name;
use reqwest::dns::{Addrs, Resolve, Resolving};
use reqwest::header::{ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, LOCATION};
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode, Url};
use tokio::sync::{mpsc, Mutex, Semaphore};
use tokio::task::JoinHandle;

use crate::consts::{DEFAULT_PAGES, PAGING_MAX};
use crate::parser::parse_feed_with_options;
use crate::store::{FeedRecord, FeedUpdate, Store};

const MAX_REDIRECTS: usize = 10;

/// Limits and timeouts for background feed fetching.
#[derive(Debug, Clone)]
pub struct FetchConfig {
    /// Maximum number of feeds fetched concurrently across all hosts.
    pub max_concurrent: usize,
    /// Maximum concurrent fetches per host name.
    pub max_per_host: usize,
    /// TCP/TLS connect timeout per request.
    pub connect_timeout: Duration,
    /// Total request timeout (redirects, headers, body, and parse) so slow feeds cannot hang.
    pub request_timeout: Duration,
    /// Maximum response size accepted for a single feed.
    pub max_body_bytes: usize,
    /// Number of pages to fetch for Upwork-style `paging` URLs.
    pub upwork_pages: usize,
}

impl Default for FetchConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 32,
            max_per_host: 8,
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(15),
            max_body_bytes: 16 * 1024 * 1024,
            upwork_pages: DEFAULT_PAGES,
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
    /// Newly inserted or corrected stories across all feeds.
    pub new_stories: usize,
    /// Number of feeds that returned HTTP 304 Not Modified.
    pub not_modified: usize,
    /// Number of feeds that failed to fetch or parse.
    pub errors: usize,
    /// Number of feed updates that failed to commit to SQLite.
    pub commit_errors: usize,
    /// Last SQLite commit error message, if any.
    pub commit_error_message: Option<String>,
}

/// Progress notifications sent from the background fetcher to the TUI.
#[derive(Debug, Clone)]
pub enum FetchEvent {
    /// A batch of feed updates has been committed (or failed to commit) to SQLite.
    BatchApplied(FetchSummary),
    /// All scheduled feeds have completed.
    Finished(FetchSummary),
}

enum FetchOutcome {
    Updated {
        update: FeedUpdate,
        partial_error: bool,
    },
    NotModified {
        feed_id: i64,
        generation: Option<i64>,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    Error {
        feed_id: i64,
        generation: Option<i64>,
        msg: String,
    },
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

/// Expands URLs containing a `paging` query parameter into `1..=pages` Upwork-style page URLs.
pub fn paged_urls(raw_url: &str, pages: usize) -> Vec<String> {
    let pages = pages.max(DEFAULT_PAGES);
    if pages <= 1 {
        return vec![raw_url.to_string()];
    }
    let Ok(parsed) = Url::parse(raw_url) else {
        return vec![raw_url.to_string()];
    };
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if !pairs.iter().any(|(k, _)| k == "paging") {
        return vec![raw_url.to_string()];
    }

    let mut out = Vec::with_capacity(pages);
    for page in 1..=pages {
        let mut u = parsed.clone();
        u.query_pairs_mut().clear();
        for (k, v) in &pairs {
            if k == "paging" {
                u.query_pairs_mut().append_pair(
                    k,
                    &format!("{};{}", (page - 1) * PAGING_MAX, page * PAGING_MAX),
                );
            } else {
                u.query_pairs_mut().append_pair(k, v);
            }
        }
        out.push(u.into());
    }
    out
}

fn is_loopback_host(host: &str) -> bool {
    let h = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") {
        return true;
    }
    match h.parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => false,
    }
}

fn is_blocked_ipv4(ip: Ipv4Addr, allow_loopback: bool) -> bool {
    if allow_loopback && ip.is_loopback() {
        return false;
    }
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (64..=127).contains(&octets[1]);
    octets[0] == 0
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_documentation()
        || is_cgnat
}

fn is_blocked_ip(ip: IpAddr, allow_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4, allow_loopback),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_ipv4(mapped, allow_loopback);
            }
            if allow_loopback && v6.is_loopback() {
                return false;
            }
            let seg0 = v6.segments()[0];
            let is_unique_local = (seg0 & 0xfe00) == 0xfc00;
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_unique_local
                || is_link_local
        }
    }
}

/// DNS resolver used directly by reqwest so the connector can only dial validated addresses
/// (eliminates double-lookup / DNS-rebinding TOCTOU windows).
pub struct SafeResolver {
    allow_loopback: bool,
}

impl SafeResolver {
    /// Creates a new [`SafeResolver`].
    pub fn new(allow_loopback: bool) -> Self {
        Self { allow_loopback }
    }
}

impl Resolve for SafeResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let allow_loopback = self.allow_loopback;
        Box::pin(async move {
            if !allow_loopback && is_loopback_host(&host) {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("blocked loopback host {host}"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("no addresses resolved for {host}"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            for addr in &addrs {
                if is_blocked_ip(addr.ip(), allow_loopback) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("blocked private/internal IP {}", addr.ip()),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

fn validate_url_scheme_and_literal_ip(url: &Url, allow_loopback: bool) -> Result<()> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(anyhow!("blocked redirect to non-HTTP(S) scheme"));
    }
    let Some(host) = url.host_str() else {
        return Err(anyhow!("blocked redirect without host"));
    };
    if !allow_loopback && is_loopback_host(host) {
        return Err(anyhow!("blocked redirect to loopback host {host}"));
    }
    let clean_host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = clean_host.parse::<IpAddr>() {
        if is_blocked_ip(ip, allow_loopback) {
            return Err(anyhow!("blocked redirect to private/internal IP {ip}"));
        }
    }
    Ok(())
}

/// Validates a redirect destination URL against SSRF rules.
pub async fn validate_redirect_url(url: &Url, allow_loopback: bool) -> Result<()> {
    validate_url_scheme_and_literal_ip(url, allow_loopback)?;
    let host = url.host_str().unwrap();
    let clean_host = host.trim_start_matches('[').trim_end_matches(']');
    if clean_host.parse::<IpAddr>().is_ok() {
        return Ok(());
    }
    let port = url.port_or_known_default().unwrap_or(80);
    let addrs = tokio::net::lookup_host((clean_host, port))
        .await
        .map_err(|e| anyhow!("DNS lookup failed for redirect host {clean_host}: {e}"))?;
    for addr in addrs {
        if is_blocked_ip(addr.ip(), allow_loopback) {
            return Err(anyhow!(
                "blocked redirect to resolved private/internal IP {}",
                addr.ip()
            ));
        }
    }
    Ok(())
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

fn build_client(config: &FetchConfig, allow_loopback: bool) -> Result<Client> {
    Ok(Client::builder()
        .redirect(Policy::none())
        .dns_resolver(Arc::new(SafeResolver::new(allow_loopback)))
        .connect_timeout(config.connect_timeout)
        .timeout(config.request_timeout)
        .pool_max_idle_per_host(config.max_per_host)
        .user_agent("storyship/0.2")
        .build()?)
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

    // Allocate a monotonic generation per feed BEFORE issuing any HTTP requests so
    // an older, delayed response from a concurrent refresh cannot undo a newer update.
    let alloc_db = db_path.clone();
    let feed_ids: Vec<i64> = targets.iter().map(|t| t.id).collect();
    let gens = match tokio::task::spawn_blocking(move || -> Result<HashMap<i64, i64>> {
        let mut store = Store::open(&alloc_db)?;
        store.allocate_refresh_gens(&feed_ids)
    })
    .await
    {
        Ok(Ok(map)) => map,
        Ok(Err(e)) => {
            log::error!("failed to allocate refresh generations: {e}");
            return FetchSummary {
                completed: total,
                total,
                commit_errors: total,
                commit_error_message: Some(e.to_string()),
                ..Default::default()
            };
        }
        Err(e) => {
            return FetchSummary {
                completed: total,
                total,
                commit_errors: total,
                commit_error_message: Some(format!("generation task failed: {e}")),
                ..Default::default()
            };
        }
    };

    let (public_client, loopback_client) =
        match (build_client(&config, false), build_client(&config, true)) {
            (Ok(p), Ok(l)) => (p, l),
            (Err(e), _) | (_, Err(e)) => {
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
    let writer_handle =
        tokio::task::spawn_blocking(move || writer_loop(db_path, total, outcome_rx, events_tx));

    let global_sem = Arc::new(Semaphore::new(config.max_concurrent.max(1)));
    let host_sems: Arc<Mutex<HashMap<String, Arc<Semaphore>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let mut handles = Vec::with_capacity(total);
    for target in targets {
        let parsed_url = Url::parse(&target.url).ok();
        let allow_loopback = parsed_url
            .as_ref()
            .and_then(|u| u.host_str())
            .is_some_and(is_loopback_host);
        let client = if allow_loopback {
            loopback_client.clone()
        } else {
            public_client.clone()
        };
        let generation = gens.get(&target.id).copied();
        let global_sem = global_sem.clone();
        let host_sems = host_sems.clone();
        let tx = outcome_tx.clone();
        let max_per_host = config.max_per_host.max(1);
        let max_body_bytes = config.max_body_bytes;
        let req_timeout = config.request_timeout;
        let upwork_pages = config.upwork_pages.max(DEFAULT_PAGES);

        handles.push(tokio::spawn(async move {
            let host_key = parsed_url
                .as_ref()
                .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
                .unwrap_or_else(|| "unknown".to_string());

            // Acquire per-host permit BEFORE global permit so one slow host cannot starve others.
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
            let _global_permit = match global_sem.acquire_owned().await {
                Ok(p) => p,
                Err(_) => return,
            };

            let deadline = Instant::now() + req_timeout;
            let outcome = match tokio::time::timeout(
                req_timeout,
                fetch_target(
                    &client,
                    &target,
                    generation,
                    allow_loopback,
                    max_body_bytes,
                    upwork_pages,
                    deadline,
                ),
            )
            .await
            {
                Ok(Ok(o)) => o,
                Ok(Err(e)) => FetchOutcome::Error {
                    feed_id: target.id,
                    generation,
                    msg: e.to_string(),
                },
                Err(_) => FetchOutcome::Error {
                    feed_id: target.id,
                    generation,
                    msg: "request timed out".to_string(),
                },
            };
            let _ = tx.send(outcome).await;
        }));
    }

    drop(outcome_tx);
    for h in handles {
        let _ = h.await;
    }

    writer_handle.await.unwrap_or_else(|e| FetchSummary {
        completed: total,
        total,
        commit_errors: total,
        commit_error_message: Some(format!("writer task failed: {e}")),
        ..Default::default()
    })
}

async fn fetch_target(
    client: &Client,
    target: &FetchTarget,
    generation: Option<i64>,
    allow_loopback: bool,
    max_body_bytes: usize,
    upwork_pages: usize,
    deadline: Instant,
) -> Result<FetchOutcome> {
    let urls = paged_urls(&target.url, upwork_pages);
    if urls.len() == 1 {
        return fetch_one(
            client,
            target.id,
            generation,
            allow_loopback,
            &urls[0],
            target.etag.as_deref(),
            target.last_modified.as_deref(),
            max_body_bytes,
            deadline,
        )
        .await;
    }

    let mut merged_stories = Vec::new();
    let mut feed_title = None;
    let mut etag = None;
    let mut last_modified = None;
    let mut page1_replace_validators = false;
    let mut any_ok = false;
    let mut any_truncated = false;
    let mut first_error: Option<String> = None;

    for (idx, url) in urls.iter().enumerate() {
        let res = fetch_one(
            client,
            target.id,
            generation,
            allow_loopback,
            url,
            if idx == 0 {
                target.etag.as_deref()
            } else {
                None
            },
            if idx == 0 {
                target.last_modified.as_deref()
            } else {
                None
            },
            max_body_bytes,
            deadline,
        )
        .await;
        match res {
            Ok(FetchOutcome::Updated {
                update: mut u,
                partial_error,
            }) => {
                any_ok = true;
                if idx == 0 {
                    feed_title = u.title;
                    etag = u.etag;
                    last_modified = u.last_modified;
                    page1_replace_validators = u.replace_validators;
                }
                if partial_error {
                    any_truncated = true;
                    if first_error.is_none() {
                        first_error = u.error;
                    }
                }
                merged_stories.append(&mut u.stories);
            }
            Ok(FetchOutcome::NotModified {
                etag: nm_etag,
                last_modified: nm_lm,
                ..
            }) => {
                any_ok = true;
                if idx == 0 {
                    etag = nm_etag;
                    last_modified = nm_lm;
                    page1_replace_validators = false;
                }
            }
            Ok(FetchOutcome::Error { msg, .. }) => {
                if first_error.is_none() {
                    first_error = Some(format!("page {} failed: {msg}", idx + 1));
                }
            }
            Err(e) => {
                if first_error.is_none() {
                    first_error = Some(format!("page {} failed: {e}", idx + 1));
                }
            }
        }
    }

    if !any_ok {
        return Err(anyhow!(
            "{}",
            first_error.unwrap_or_else(|| "no pages fetched".to_string())
        ));
    }

    let has_error = first_error.is_some() || any_truncated;
    Ok(FetchOutcome::Updated {
        update: FeedUpdate {
            feed_id: target.id,
            title: feed_title,
            etag: if has_error { None } else { etag },
            last_modified: if has_error { None } else { last_modified },
            replace_validators: if has_error {
                false
            } else {
                page1_replace_validators
            },
            generation,
            error: first_error,
            stories: merged_stories,
        },
        partial_error: has_error,
    })
}

#[allow(clippy::too_many_arguments)]
async fn fetch_one(
    client: &Client,
    feed_id: i64,
    generation: Option<i64>,
    allow_loopback: bool,
    raw_url: &str,
    init_etag: Option<&str>,
    init_last_modified: Option<&str>,
    max_body_bytes: usize,
    deadline: Instant,
) -> Result<FetchOutcome> {
    let initial_url = Url::parse(raw_url)?;
    validate_url_scheme_and_literal_ip(&initial_url, allow_loopback)?;
    let initial_origin = initial_url.origin();

    let mut current_url = initial_url;
    let mut send_validators = true;

    let mut resp = {
        let mut hops = 0usize;
        loop {
            let mut req = client.get(current_url.clone());
            if send_validators {
                if let Some(etag) = init_etag {
                    if !etag.is_empty() {
                        req = req.header(IF_NONE_MATCH, etag);
                    }
                }
                if let Some(lm) = init_last_modified {
                    if !lm.is_empty() {
                        req = req.header(IF_MODIFIED_SINCE, lm);
                    }
                }
            }

            let resp = req.send().await?;
            let status = resp.status();
            if matches!(
                status,
                StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::SEE_OTHER
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
            ) {
                if hops >= MAX_REDIRECTS {
                    return Err(anyhow!("too many redirects"));
                }
                let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()) else {
                    return Err(anyhow!("redirect {status} missing Location header"));
                };
                let next_url = current_url
                    .join(loc.trim())
                    .map_err(|e| anyhow!("invalid redirect URL: {e}"))?;
                // Literal IPs bypass reqwest's Resolve trait; domain names are validated inside SafeResolver.
                validate_url_scheme_and_literal_ip(&next_url, allow_loopback)?;
                if next_url.origin() != initial_origin {
                    send_validators = false;
                }
                current_url = next_url;
                hops += 1;
                continue;
            }
            break resp;
        }
    };

    let status = resp.status();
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

    if status == StatusCode::NOT_MODIFIED {
        return Ok(FetchOutcome::NotModified {
            feed_id,
            generation,
            etag,
            last_modified,
        });
    }
    if !status.is_success() {
        return Err(anyhow!("HTTP {status}"));
    }

    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if body.len().saturating_add(chunk.len()) > max_body_bytes {
            return Err(anyhow!("feed exceeds {max_body_bytes} byte limit"));
        }
        body.extend_from_slice(&chunk);
    }

    let base_url = current_url.to_string();
    let parsed = tokio::task::spawn_blocking(move || {
        parse_feed_with_options(&body, Some(&base_url), Some(deadline))
    })
    .await??;

    let truncated = parsed.truncated;
    Ok(FetchOutcome::Updated {
        update: FeedUpdate {
            feed_id,
            title: if parsed.title.is_empty() {
                None
            } else {
                Some(parsed.title)
            },
            etag: if truncated { None } else { etag },
            last_modified: if truncated { None } else { last_modified },
            replace_validators: !truncated,
            generation,
            error: if truncated {
                Some("feed exceeded parser limits (truncated)".to_string())
            } else {
                None
            },
            stories: parsed.stories,
        },
        partial_error: truncated,
    })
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
                commit_errors: total,
                commit_error_message: Some(e.to_string()),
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
        while batch.len() < 32 {
            match rx.try_recv() {
                Ok(o) => record_outcome(o, &mut summary, &mut batch),
                Err(_) => break,
            }
        }

        if !batch.is_empty() {
            commit_batch(&mut store, &batch, &mut summary);
            batch.clear();
        }
        if let Some(tx) = &events_tx {
            let _ = tx.send(FetchEvent::BatchApplied(summary.clone()));
        }
    }

    if !batch.is_empty() {
        commit_batch(&mut store, &batch, &mut summary);
    }

    summary
}

fn commit_batch(store: &mut Store, batch: &[FeedUpdate], summary: &mut FetchSummary) {
    match store.apply_feed_updates(batch) {
        Ok(n) => summary.new_stories += n,
        Err(e) => {
            log::error!("sqlite batch commit failed: {e}");
            summary.commit_errors += batch.len();
            summary.commit_error_message = Some(e.to_string());
        }
    }
}

fn record_outcome(outcome: FetchOutcome, summary: &mut FetchSummary, batch: &mut Vec<FeedUpdate>) {
    summary.completed += 1;
    match outcome {
        FetchOutcome::Updated {
            update,
            partial_error,
        } => {
            if partial_error {
                summary.errors += 1;
            }
            batch.push(update);
        }
        FetchOutcome::NotModified {
            feed_id,
            generation,
            etag,
            last_modified,
        } => {
            summary.not_modified += 1;
            // Clear stale errors and persist any updated validators returned with 304.
            batch.push(FeedUpdate {
                feed_id,
                title: None,
                etag,
                last_modified,
                replace_validators: false,
                generation,
                error: None,
                stories: Vec::new(),
            });
        }
        FetchOutcome::Error {
            feed_id,
            generation,
            msg,
        } => {
            summary.errors += 1;
            batch.push(FeedUpdate {
                feed_id,
                title: None,
                etag: None,
                last_modified: None,
                replace_validators: false,
                generation,
                error: Some(msg),
                stories: Vec::new(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paged_urls_expands_only_when_paging_param_present() {
        let normal = "https://example.com/feed.xml";
        assert_eq!(paged_urls(normal, 3), vec![normal.to_string()]);

        let upwork = "https://example.com/rss?q=rust&paging=0;100";
        assert_eq!(
            paged_urls(upwork, 3),
            vec![
                "https://example.com/rss?q=rust&paging=0%3B100",
                "https://example.com/rss?q=rust&paging=100%3B200",
                "https://example.com/rss?q=rust&paging=200%3B300",
            ]
        );
    }

    #[tokio::test]
    async fn redirect_validator_blocks_private_and_loopback_for_public_feeds() {
        for bad in [
            "http://127.0.0.1/secret",
            "http://localhost/secret",
            "http://f1.localhost/secret",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/admin",
            "http://192.168.1.1/",
            "http://100.64.0.1/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "file:///etc/passwd",
        ] {
            let url = Url::parse(bad).unwrap();
            assert!(
                validate_redirect_url(&url, false).await.is_err(),
                "expected {bad} to be blocked"
            );
        }

        // Loopback feed may redirect to loopback, but never to link-local/private metadata IPs.
        let lb = Url::parse("http://127.0.0.1:8080/next").unwrap();
        assert!(validate_redirect_url(&lb, true).await.is_ok());
        let meta = Url::parse("http://169.254.169.254/latest/meta-data/").unwrap();
        assert!(validate_redirect_url(&meta, true).await.is_err());
    }

    #[tokio::test]
    async fn finding_03_safe_resolver_blocks_loopback_at_connector_layer() {
        let resolver = SafeResolver::new(false);
        let name: Name = "localhost".parse().unwrap();
        assert!(
            resolver.resolve(name).await.is_err(),
            "SafeResolver(false) must reject localhost"
        );
        let trailing: Name = "localhost.".parse().unwrap();
        assert!(
            resolver.resolve(trailing).await.is_err(),
            "SafeResolver(false) must reject trailing-dot localhost."
        );
        assert!(is_blocked_ip("0.1.2.3".parse().unwrap(), true));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_c = hits.clone();
        let srv = tokio::spawn(async move {
            if listener.accept().await.is_ok() {
                hits_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let client = build_client(&FetchConfig::default(), false).unwrap();
        let res = client.get(format!("http://localhost:{port}/")).send().await;
        assert!(res.is_err(), "public client must refuse localhost connect");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "server must receive zero connections"
        );
        srv.abort();
    }
}
