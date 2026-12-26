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
    assert_eq!(server.stats.not_modified.load(SeqCst), 3);
    assert_eq!(server.stats.bytes.load(SeqCst), 0);
}
