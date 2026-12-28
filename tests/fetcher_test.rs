use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;
use storyship::fetcher::{refresh_all, FetchConfig, FetchTarget};
use storyship::store::Store;
use tempfile::tempdir;

#[path = "support/feed_server.rs"]
mod feed_server;

#[tokio::test]
async fn parallel_fetch_supports_rss2_atom_rdf_304_and_timeouts() {
    let server = feed_server::FeedServer::start(0, Duration::ZERO);
    let dir = tempdir().unwrap();
    let db = dir.path().join("feeds.db");

    let urls = vec![
        server.url("/feed/1?items=5"), // RSS 2.0
        server.url("/feed/2?items=5"), // Atom
        server.url("/feed/3?items=5"), // RSS 1.0 RDF
        server.url("/slow/1"),         // Never responds -> must time out
        server.url("/hostile/1"),      // Escape codes -> must be stripped
    ];

    let mut store = Store::open(&db).unwrap();
    let feeds = store.ensure_feeds(&urls).unwrap();
    let targets: Vec<FetchTarget> = feeds.iter().map(FetchTarget::from).collect();

    let cfg = FetchConfig {
        connect_timeout: Duration::from_millis(500),
        request_timeout: Duration::from_millis(400),
        ..Default::default()
    };

    let first = refresh_all(db.clone(), targets, cfg.clone()).await;
    assert_eq!(first.completed, 5);
    assert_eq!(first.errors, 1, "only slow/1 should fail");
    assert_eq!(first.new_stories, 17, "5 + 5 + 5 + 2 hostile stories");

    // Verify hostile feed in SQLite has zero ESC or C1 control bytes
    let hostile_feed = store
        .list_feeds()
        .unwrap()
        .into_iter()
        .find(|f| f.url.ends_with("/hostile/1"))
        .unwrap();
    assert!(!hostile_feed.title.contains('\x1b'));
    assert!(!hostile_feed.title.contains("pwned"));
    let hostile_stories = store
        .query_stories_window(Some(hostile_feed.id), "", 0, 10)
        .unwrap();
    assert_eq!(hostile_stories.len(), 2);
    for s in &hostile_stories {
        assert!(!s.title.chars().any(|c| c.is_control()));
        let body = store.get_story_body(s.id).unwrap().unwrap();
        assert!(!body.contains('\x1b'));
        assert!(!body.contains('\u{9b}'));
    }

    // Second refresh with stored ETags on the 3 normal feeds must get 304 Not Modified
    let good_targets: Vec<FetchTarget> = store
        .list_feeds()
        .unwrap()
        .into_iter()
        .filter(|f| f.url.contains("/feed/"))
        .map(|f| FetchTarget::from(&f))
        .collect();
    server.stats.not_modified.store(0, SeqCst);
    server.stats.bytes.store(0, SeqCst);

    let second = refresh_all(db.clone(), good_targets, cfg).await;
    assert_eq!(second.completed, 3);
    assert_eq!(second.not_modified, 3);
    assert_eq!(second.new_stories, 0);
    assert_eq!(second.commit_errors, 0);
    assert_eq!(server.stats.not_modified.load(SeqCst), 3);
    assert_eq!(server.stats.bytes.load(SeqCst), 0);
}

#[tokio::test]
async fn refresh_reports_commit_errors_when_sqlite_is_locked() {
    let server = feed_server::FeedServer::start(0, Duration::ZERO);
    let dir = tempdir().unwrap();
    let db = dir.path().join("locked.db");
    let url = server.url("/feed/1?items=2");

    let mut store = Store::open(&db).unwrap();
    let feeds = store.ensure_feeds(&[url]).unwrap();
    let targets: Vec<FetchTarget> = feeds.iter().map(FetchTarget::from).collect();

    // Hold an exclusive SQLite write lock on a separate connection for longer than retry backoff.
    let locker = rusqlite::Connection::open(&db).unwrap();
    locker.execute_batch("BEGIN EXCLUSIVE;").unwrap();

    let cfg = FetchConfig {
        connect_timeout: Duration::from_millis(500),
        request_timeout: Duration::from_secs(2),
        ..Default::default()
    };
    let summary = refresh_all(db.clone(), targets, cfg).await;
    let _ = locker.execute_batch("ROLLBACK;");

    assert_eq!(summary.completed, 1);
    assert_eq!(summary.errors, 0);
    assert_eq!(
        summary.commit_errors, 1,
        "locked DB must report commit_errors"
    );
    assert_eq!(summary.new_stories, 0);
}

#[tokio::test]
async fn not_modified_clears_stale_error_and_hostile_200_without_etag_clears_validators() {
    let server = feed_server::FeedServer::start(0, Duration::ZERO);
    let dir = tempdir().unwrap();
    let db = dir.path().join("meta.db");
    let url = server.url("/feed/1?items=2");

    let mut store = Store::open(&db).unwrap();
    let feeds = store.ensure_feeds(&[url]).unwrap();
    let targets: Vec<FetchTarget> = feeds.iter().map(FetchTarget::from).collect();
    let cfg = FetchConfig::default();

    // First fetch stores ETag.
    let s1 = refresh_all(db.clone(), targets, cfg.clone()).await;
    assert_eq!(s1.new_stories, 2);

    // Inject a stale error marker.
    let fid = store.list_feeds().unwrap()[0].id;
    store
        .apply_feed_updates(&[storyship::store::FeedUpdate {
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
    assert_eq!(
        store.list_feeds().unwrap()[0].last_error.as_deref(),
        Some("HTTP 500")
    );

    // 304 must clear last_error.
    let targets: Vec<FetchTarget> = store
        .list_feeds()
        .unwrap()
        .iter()
        .map(FetchTarget::from)
        .collect();
    let s2 = refresh_all(db.clone(), targets, cfg.clone()).await;
    assert_eq!(s2.not_modified, 1);
    assert_eq!(store.list_feeds().unwrap()[0].last_error, None);

    // Switch URL to /hostile/1 (returns 200 without ETag/Last-Modified) -> clears old ETag.
    let hostile_url = server.url("/hostile/1");
    let mut store2 = Store::open(&db).unwrap();
    let hfeeds = store2.ensure_feeds(&[hostile_url]).unwrap();
    let hfid = hfeeds[0].id;
    store2
        .apply_feed_updates(&[storyship::store::FeedUpdate {
            feed_id: hfid,
            title: None,
            etag: Some("\"stale\"".into()),
            last_modified: Some("Mon, 01 Jan 2024 00:00:00 GMT".into()),
            replace_validators: true,
            generation: None,
            error: None,
            stories: Vec::new(),
        }])
        .unwrap();
    let htarget = FetchTarget::from(
        &store2
            .list_feeds()
            .unwrap()
            .into_iter()
            .find(|f| f.id == hfid)
            .unwrap(),
    );
    let s3 = refresh_all(db.clone(), vec![htarget], cfg).await;
    assert_eq!(s3.errors, 0);
    let after = store2
        .list_feeds()
        .unwrap()
        .into_iter()
        .find(|f| f.id == hfid)
        .unwrap();
    assert_eq!(after.etag, None);
    assert_eq!(after.last_modified, None);
}
