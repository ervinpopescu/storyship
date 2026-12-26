use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use assert_cmd::prelude::*;
use std::process::Command;
use storyship::app::App;
use storyship::config::AppConfig;
use storyship::fetcher::{refresh_all, FetchConfig, FetchTarget};
use storyship::parser::{parse_feed, parse_feed_with_options, ParsedStory};
use storyship::store::{FeedUpdate, Store};
use tempfile::tempdir;

fn start_custom_server(
    handler: impl Fn(&str, Option<&str>, usize) -> (&'static str, String, String)
        + Send
        + Sync
        + 'static,
) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let count_c = count.clone();
    let handler = Arc::new(handler);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let count = count_c.clone();
            let handler = handler.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req = String::new();
                if reader.read_line(&mut req).unwrap_or(0) == 0 {
                    return;
                }
                let path = req.split(' ').nth(1).unwrap_or("/").to_string();
                let mut inm = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("if-none-match") {
                            inm = Some(v.trim().to_string());
                        }
                    }
                }
                let n = count.fetch_add(1, SeqCst);
                let (status, headers, body) = handler(&path, inm.as_deref(), n);
                let mut s = stream;
                let _ = write!(
                    s,
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(body.as_bytes());
            });
        }
    });
    (format!("http://127.0.0.1:{port}"), count)
}

fn minimal_rss(title: &str, guid: &str, item_title: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><rss version="2.0"><channel><title>{title}</title><item><guid>{guid}</guid><title>{item_title}</title><link>http://example.com/{guid}</link><description>body</description></item></channel></rss>"#
    )
}

#[test]
fn finding_01_mark_all_keeps_scope_when_new_feed_commits_during_retry() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("scope_race.db");

    let mut store = Store::open(&db).unwrap();
    let f1 = store
        .ensure_feeds(&["http://a.example/rss".to_string()])
        .unwrap()[0]
        .id;
    store
        .apply_feed_updates(&[FeedUpdate {
            feed_id: f1,
            title: Some("Feed A".into()),
            etag: None,
            last_modified: None,
            replace_validators: true,
            generation: None,
            error: None,
            stories: vec![ParsedStory {
                guid: "a1".into(),
                title: "A1".into(),
                link: "".into(),
                body: "body".into(),
                published_at: 100,
            }],
        }])
        .unwrap();

    // Hold a write lock on connection 2, insert Feed B + Story B1, and commit after 400ms
    // so connection 1's mark_all_read_in([f1]) hits SQLITE_BUSY and retries.
    let mut writer = rusqlite::Connection::open(&db).unwrap();
    let tx = writer
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    tx.execute(
        "INSERT INTO feeds (url, title) VALUES ('http://b.example/rss', 'Feed B')",
        [],
    )
    .unwrap();
    let f2: i64 = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO stories (feed_id, guid, title, link, body, published_at, is_read) VALUES (?1, 'b1', 'B1', '', 'body', 200, 0)",
        [f2],
    )
    .unwrap();

    let db_c = db.clone();
    let reader_handle = thread::spawn(move || {
        let s = Store::open(&db_c).unwrap();
        s.mark_all_read_in(Some(&[f1])).unwrap();
    });

    // Give reader time to see total_feeds == 1, hit SQLITE_BUSY on UPDATE, and sleep in retry.
    thread::sleep(Duration::from_millis(150));
    tx.commit().unwrap();
    reader_handle.join().unwrap();

    let check = Store::open(&db).unwrap();
    let feeds = check.list_feeds().unwrap();
    let fa = feeds.iter().find(|f| f.id == f1).unwrap();
    let fb = feeds.iter().find(|f| f.id == f2).unwrap();
    assert_eq!(fa.unread_count, 0, "Feed A should be marked read");
    assert_eq!(fb.unread_count, 1, "Feed B must remain unread");
}

#[test]
fn finding_04_incomplete_xml_and_errors_are_rejected() {
    let truncated = br#"<?xml version="1.0"?><rss version="2.0"><channel><title>T</title><item><guid>1</guid><title>One</title></item><item><guid>2</guid><title>Cut"#;
    assert!(
        parse_feed(truncated).is_err(),
        "truncated XML must return an error"
    );

    let unclosed_channel =
        br#"<?xml version="1.0"?><rss version="2.0"><channel><title>T</title><item><guid>1</guid><title>One</title></item>"#;
    assert!(
        parse_feed(unclosed_channel).is_err(),
        "missing </channel></rss> must return an error"
    );
}

#[tokio::test]
async fn finding_02_concurrent_refresh_does_not_undo_correction() {
    let req_no = Arc::new(AtomicUsize::new(0));
    let rn = req_no.clone();
    let (base, _) = start_custom_server(move |_, _, _| {
        let n = rn.fetch_add(1, SeqCst);
        if n == 0 {
            // Older refresh takes longer and returns stale title + ETag.
            thread::sleep(Duration::from_millis(250));
            (
                "200 OK",
                "ETag: \"v1\"\r\n".into(),
                minimal_rss("Old Feed", "g1", "Old Title"),
            )
        } else {
            // Newer refresh returns correction quickly.
            (
                "200 OK",
                "ETag: \"v2\"\r\n".into(),
                minimal_rss("New Feed", "g1", "Corrected Title"),
            )
        }
    });
    let dir = tempdir().unwrap();
    let db = dir.path().join("concurrent_gen.db");
    let url = format!("{base}/feed");
    let mut store = Store::open(&db).unwrap();
    let feeds = store.ensure_feeds(std::slice::from_ref(&url)).unwrap();
    let targets: Vec<FetchTarget> = feeds.iter().map(FetchTarget::from).collect();

    let h1 = tokio::spawn(refresh_all(
        db.clone(),
        targets.clone(),
        FetchConfig::default(),
    ));
    thread::sleep(Duration::from_millis(60));
    let h2 = tokio::spawn(refresh_all(db.clone(), targets, FetchConfig::default()));
    let _ = h2.await.unwrap();
    let _ = h1.await.unwrap();

    let feed = store.list_feeds().unwrap().pop().unwrap();
    assert_eq!(feed.title, "New Feed");
    assert_eq!(feed.etag.as_deref(), Some("\"v2\""));
    let story = store
        .query_stories_window(Some(feed.id), "", 0, 10)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(story.title, "Corrected Title");
}

#[tokio::test]
async fn finding_04_truncated_http_response_does_not_save_items_or_etag() {
    let seen_inm = Arc::new(std::sync::Mutex::new(Vec::<Option<String>>::new()));
    let seen_c = seen_inm.clone();
    let (base, _) = start_custom_server(move |_, inm, _| {
        seen_c.lock().unwrap().push(inm.map(str::to_string));
        (
            "200 OK",
            "ETag: \"bad\"\r\n".into(),
            r#"<?xml version="1.0"?><rss version="2.0"><channel><title>T</title><item><guid>1</guid><title>One</title></item><item><guid>2</guid><title>Cut"#.into(),
        )
    });
    let dir = tempdir().unwrap();
    let db = dir.path().join("trunc.db");
    let url = format!("{base}/feed");
    let mut store = Store::open(&db).unwrap();
    let feeds = store.ensure_feeds(std::slice::from_ref(&url)).unwrap();
    let targets: Vec<FetchTarget> = feeds.iter().map(FetchTarget::from).collect();

    let s1 = refresh_all(db.clone(), targets.clone(), FetchConfig::default()).await;
    assert_eq!(s1.errors, 1);
    assert_eq!(store.count_stories(None, "").unwrap(), 0);
    assert_eq!(store.list_feeds().unwrap()[0].etag, None);

    let _ = refresh_all(db.clone(), targets, FetchConfig::default()).await;
    assert_eq!(seen_inm.lock().unwrap()[1], None);
}

#[test]
fn finding_05_offline_from_store_does_not_write_when_feed_exists() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("offline_lock.db");
    let url = "http://example.com/rss".to_string();

    let mut store = Store::open(&db).unwrap();
    let fid = store.ensure_feeds(std::slice::from_ref(&url)).unwrap()[0].id;
    store
        .apply_feed_updates(&[FeedUpdate {
            feed_id: fid,
            title: Some("Cached".into()),
            etag: None,
            last_modified: None,
            replace_validators: true,
            generation: None,
            error: None,
            stories: vec![ParsedStory {
                guid: "1".into(),
                title: "Cached Story".into(),
                link: "".into(),
                body: "offline body".into(),
                published_at: 100,
            }],
        }])
        .unwrap();
    drop(store);

    // Hold BEGIN IMMEDIATE on another connection.
    let locker = rusqlite::Connection::open(&db).unwrap();
    locker.execute_batch("BEGIN IMMEDIATE;").unwrap();

    let start = Instant::now();
    let reader = Store::open(&db).unwrap();
    let app = App::from_store(reader, vec![url.clone(), url], AppConfig::default(), true);
    let elapsed = start.elapsed();
    let _ = locker.execute_batch("ROLLBACK;");

    let app = app.expect("offline App::from_store must succeed under write lock");
    assert_eq!(app.total_stories, 1);
    assert!(
        elapsed < Duration::from_millis(500),
        "offline start stalled for {elapsed:?}"
    );
}

#[tokio::test]
async fn finding_06_partial_page_failure_keeps_good_page_and_reload_exits_nonzero() {
    let (base, _) = start_custom_server(|path, _, _| {
        if path.contains("paging=0") {
            (
                "200 OK",
                "ETag: \"p1\"\r\n".into(),
                minimal_rss("Paged", "p1s1", "Page 1 Story"),
            )
        } else {
            ("500 Internal Server Error", String::new(), "boom".into())
        }
    });
    let dir = tempdir().unwrap();
    let db = dir.path().join("paged.db");
    let url = format!("{base}/feed?paging=0;100");

    let mut store = Store::open(&db).unwrap();
    let feeds = store.ensure_feeds(std::slice::from_ref(&url)).unwrap();
    let targets: Vec<FetchTarget> = feeds.iter().map(FetchTarget::from).collect();
    let cfg = FetchConfig {
        upwork_pages: 2,
        ..Default::default()
    };
    let summary = refresh_all(db.clone(), targets, cfg).await;
    assert_eq!(summary.errors, 1, "page 2 failure must be counted as error");
    assert_eq!(
        store.count_stories(None, "").unwrap(),
        1,
        "good page 1 story must still be saved"
    );

    // --reload must exit nonzero when a fetch fails.
    let mut cmd = Command::cargo_bin("storyship").unwrap();
    cmd.arg("--get-from-url")
        .arg(&url)
        .arg("--upwork-pages")
        .arg("2")
        .arg("--reload")
        .arg("--db")
        .arg(&db);
    cmd.assert().failure();
}

#[tokio::test]
async fn finding_07_304_on_page_1_preserves_validators() {
    let first_call = Arc::new(AtomicBool::new(true));
    let fc = first_call.clone();
    let (base, _) = start_custom_server(move |path, inm, _| {
        if path.contains("paging=0") {
            if fc.load(SeqCst) {
                fc.store(false, SeqCst);
                (
                    "200 OK",
                    "ETag: \"keep-me\"\r\nLast-Modified: Mon, 01 Jan 2024 00:00:00 GMT\r\n".into(),
                    minimal_rss("Paged", "g1", "Story 1"),
                )
            } else {
                assert_eq!(inm, Some("\"keep-me\""));
                ("304 Not Modified", String::new(), String::new())
            }
        } else {
            (
                "200 OK",
                String::new(),
                minimal_rss("Paged", "g2", "Story 2"),
            )
        }
    });

    let dir = tempdir().unwrap();
    let db = dir.path().join("p304.db");
    let url = format!("{base}/feed?paging=0;100");
    let mut store = Store::open(&db).unwrap();
    store.ensure_feeds(std::slice::from_ref(&url)).unwrap();
    let cfg = FetchConfig {
        upwork_pages: 2,
        ..Default::default()
    };

    let t1: Vec<FetchTarget> = store
        .list_feeds()
        .unwrap()
        .iter()
        .map(FetchTarget::from)
        .collect();
    refresh_all(db.clone(), t1, cfg.clone()).await;
    let f_after_1 = store.list_feeds().unwrap().pop().unwrap();
    assert_eq!(f_after_1.etag.as_deref(), Some("\"keep-me\""));

    let t2: Vec<FetchTarget> = store
        .list_feeds()
        .unwrap()
        .iter()
        .map(FetchTarget::from)
        .collect();
    refresh_all(db.clone(), t2, cfg).await;
    let f_after_2 = store.list_feeds().unwrap().pop().unwrap();
    assert_eq!(
        f_after_2.etag.as_deref(),
        Some("\"keep-me\""),
        "304 on page 1 must preserve ETag"
    );
    assert_eq!(
        f_after_2.last_modified.as_deref(),
        Some("Mon, 01 Jan 2024 00:00:00 GMT"),
        "304 on page 1 must preserve Last-Modified"
    );
}

#[test]
fn finding_08_self_closing_atom_link_xml_base_and_legacy_rekey() {
    let atom = br#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom" xml:base="https://feed.example/dir/">
  <title>Base Test</title>
  <entry>
    <id>e1</id>
    <title>Item</title>
    <link xml:base="https://other.example/posts/" href="hello.html"/>
    <updated>2026-01-01T00:00:00Z</updated>
    <summary>s</summary>
  </entry>
</feed>"#;
    let parsed = parse_feed(atom).unwrap();
    assert_eq!(
        parsed.stories[0].link, "https://other.example/posts/hello.html",
        "self-closing Atom link must honor its own xml:base"
    );

    // Legacy read RSS story with bare title as guid and empty link should be rekeyed in place.
    let dir = tempdir().unwrap();
    let mut store = Store::open(dir.path().join("legacy.db")).unwrap();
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
                guid: "Title Only Story".into(),
                title: "Title Only Story".into(),
                link: String::new(),
                body: "Same body".into(),
                published_at: 100,
            }],
        }])
        .unwrap();
    let old_id = store.query_stories_window(Some(fid), "", 0, 10).unwrap()[0].id;
    store.set_story_read(old_id, true).unwrap();

    let rss = br#"<?xml version="1.0"?><rss version="2.0"><channel><title>Feed</title><item><title>Title Only Story</title><description>Same body</description></item></channel></rss>"#;
    let reparsed = parse_feed(rss).unwrap();
    assert!(reparsed.stories[0].guid.starts_with("synth:"));
    store
        .apply_feed_updates(&[FeedUpdate {
            feed_id: fid,
            title: Some("Feed".into()),
            etag: None,
            last_modified: None,
            replace_validators: true,
            generation: None,
            error: None,
            stories: reparsed.stories,
        }])
        .unwrap();

    let rows = store.query_stories_window(Some(fid), "", 0, 10).unwrap();
    assert_eq!(rows.len(), 1, "legacy story must not duplicate");
    assert_eq!(rows[0].id, old_id, "legacy story must be rekeyed in place");
    assert!(rows[0].is_read, "read state must be preserved");
}

#[test]
fn finding_09_atom_self_only_feed_link_is_accepted() {
    let (base, hits) = start_custom_server(|_, _, _| {
        ("200 OK", String::new(), minimal_rss("Self", "s1", "Item 1"))
    });
    let dir = tempdir().unwrap();
    let file = dir.path().join("self_only.atom");
    let atom = format!(
        r#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"><title>Self Only</title><link rel="self" href="{base}/feed.xml"/><link rel="hub" href="https://hub.example/push"/><entry><id>1</id><title>E</title><updated>2026-01-01T00:00:00Z</updated><summary>s</summary></entry></feed>"#
    );
    std::fs::write(&file, atom).unwrap();

    let parsed = parse_feed(std::fs::read(&file).unwrap().as_slice()).unwrap();
    assert_eq!(parsed.link, format!("{base}/feed.xml"));

    let mut cmd = Command::cargo_bin("storyship").unwrap();
    cmd.arg("--get-from-url")
        .arg("--file")
        .arg(&file)
        .arg("--reload")
        .arg("--db")
        .arg(dir.path().join("self.db"));
    cmd.assert().success();
    assert_eq!(hits.load(SeqCst), 1);
}

#[test]
fn finding_10_short_feed_rejects_expired_deadline() {
    let short_rss = minimal_rss("Short", "1", "Only one").into_bytes();
    let expired = Instant::now() - Duration::from_millis(1);
    assert!(
        parse_feed_with_options(&short_rss, None, Some(expired)).is_err(),
        "short feed with expired deadline must fail"
    );
}

#[test]
fn finding_11_mixed_literal_percent_does_not_match_plain_number() {
    let dir = tempdir().unwrap();
    let mut store = Store::open(dir.path().join("mixed_like.db")).unwrap();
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
                    title: "100% done".into(),
                    link: "".into(),
                    body: "finished".into(),
                    published_at: 200,
                },
                ParsedStory {
                    guid: "2".into(),
                    title: "100 complete".into(),
                    link: "".into(),
                    body: "all".into(),
                    published_at: 100,
                },
                ParsedStory {
                    guid: "3".into(),
                    title: "needle0001".into(),
                    link: "".into(),
                    body: "x".into(),
                    published_at: 50,
                },
                ParsedStory {
                    guid: "4".into(),
                    title: "foo_bar".into(),
                    link: "".into(),
                    body: "x".into(),
                    published_at: 40,
                },
                ParsedStory {
                    guid: "5".into(),
                    title: "fooxbar".into(),
                    link: "".into(),
                    body: "x".into(),
                    published_at: 30,
                },
            ],
        }])
        .unwrap();

    assert_eq!(store.count_stories(None, "100%").unwrap(), 1);
    assert_eq!(
        store.query_stories_window(None, "100%", 0, 10).unwrap()[0].title,
        "100% done"
    );
    assert_eq!(store.count_stories(None, "foo_bar").unwrap(), 1);
    assert_eq!(
        store.query_stories_window(None, "foo_bar", 0, 10).unwrap()[0].title,
        "foo_bar"
    );
    // Explicit FTS prefix syntax must still work.
    assert_eq!(store.count_stories(None, "needle*").unwrap(), 1);
}
