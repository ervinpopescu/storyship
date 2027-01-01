use assert_cmd::cargo::cargo_bin_cmd;
use predicates::prelude::*;
use std::fs;
use std::time::Duration;
use tempfile::tempdir;

#[path = "support/feed_server.rs"]
mod feed_server;

#[test]
fn test_cli_help() -> Result<(), Box<dyn std::error::Error>> {
    let mut cmd = cargo_bin_cmd!("storyship");
    cmd.arg("--help");
    cmd.assert()
        .success()
        .stdout(predicate::str::contains("Usage: storyship"));
    Ok(())
}

#[test]
fn test_main_without_args_fails() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    cargo_bin_cmd!("storyship")
        .current_dir(dir.path())
        // Without --config, the program reads the configuration in the home directory.
        .env("HOME", dir.path())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .assert()
        .failure()
        .stderr(predicate::str::contains("No feed sources provided."));
    Ok(())
}

#[test]
fn test_explicit_config_rejects_missing_and_malformed_files(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let malformed = dir.path().join("malformed.toml");
    fs::write(&malformed, "urls = [\n")?;

    for config in [dir.path().join("missing.toml"), malformed] {
        cargo_bin_cmd!("storyship")
            .arg("--config")
            .arg(&config)
            .args(["--get-from-url", "https://example.com/feed", "--offline"])
            .arg("--db")
            .arg(dir.path().join("feed.db"))
            .assert()
            .failure()
            .stderr(predicate::str::contains(format!(
                "Failed to load config {}",
                config.display()
            )));
    }
    Ok(())
}

#[test]
fn test_main_with_file_arg_starts_and_quits() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempdir()?;
    let file_path = temp_dir.path().join("test_feed.xml");

    let rss_content = r#"<?xml version="1.0" encoding="UTF-8"?>
    <rss version="2.0">
        <channel>
            <title>Test Feed</title>
            <link>http://www.example.com</link>
            <description>A simple test feed.</description>
            <item>
                <title>Test Item 1</title>
                <link>http://www.example.com/item1</link>
                <description>Description for item 1</description>
                <pubDate>Mon, 01 Jan 2024 00:00:00 GMT</pubDate>
            </item>
        </channel>
    </rss>"#;
    fs::write(&file_path, rss_content)?;

    let mut cmd = cargo_bin_cmd!("storyship");
    cmd.arg("--file")
        .arg(&file_path)
        .arg("--db")
        .arg(temp_dir.path().join("test.db"));

    cmd.assert()
        .success()
        .stderr(predicate::str::contains("Parsing local feed with 1 items"))
        .stderr(predicate::str::contains(
            "Running in test environment, skipping TUI start.",
        ));
    Ok(())
}

#[test]
fn test_main_with_remote_url_arg_starts_and_quits() -> Result<(), Box<dyn std::error::Error>> {
    let server = feed_server::FeedServer::start(0, Duration::ZERO);
    let temp_dir = tempdir()?;
    let url = server.url("/feed/1?items=5");
    let mut cmd = cargo_bin_cmd!("storyship");
    cmd.arg("--get-from-url")
        .arg(&url)
        .arg("--db")
        .arg(temp_dir.path().join("test.db"));

    cmd.assert().success().stderr(predicate::str::contains(
        "Running in test environment, skipping TUI start.",
    ));
    Ok(())
}

#[test]
fn test_main_with_config_urls_starts_and_quits() -> Result<(), Box<dyn std::error::Error>> {
    let server = feed_server::FeedServer::start(0, Duration::ZERO);
    let url = server.url("/feed/2?items=5");
    let temp_dir = tempdir()?;
    let config_file_path = temp_dir.path().join("config.toml");

    let config_content = format!(
        r#"
        urls = ["{}"]
        upwork_pages = 1
        [theme]
        highlight_color = "yellow"
        border_color = "cyan"
        title_color = "cyan"
        selected_color = "blue"
        high_contrast = false
    "#,
        url
    );

    fs::write(&config_file_path, config_content)?;

    let mut cmd = cargo_bin_cmd!("storyship");
    cmd.arg("--config")
        .arg(config_file_path.to_str().unwrap())
        .arg("--db")
        .arg(temp_dir.path().join("test.db"));

    cmd.assert().success().stderr(predicate::str::contains(
        "Running in test environment, skipping TUI start.",
    ));

    Ok(())
}

#[test]
fn test_explicit_config_wins_over_working_directory_files() -> Result<(), Box<dyn std::error::Error>>
{
    use std::sync::atomic::Ordering::SeqCst;
    let dir = tempdir()?;
    let explicit = dir.path().join("explicit.toml");
    let cwd_config = dir.path().join("config");
    fs::create_dir(&cwd_config)?;

    // `upwork_pages` sets the number of requests, so the count shows which source won.
    let requests = |env_pages: Option<&str>| -> Result<u64, Box<dyn std::error::Error>> {
        let server = feed_server::FeedServer::start(0, Duration::ZERO);
        let url = server.url("/feed/1?paging=0;100");
        fs::write(&explicit, format!("urls = [\"{url}\"]\nupwork_pages = 2"))?;
        let mut cmd = cargo_bin_cmd!("storyship");
        cmd.current_dir(dir.path())
            .env("RUN_MODE", "custom")
            .arg("--config")
            .arg(&explicit)
            .arg("--reload")
            .arg("--db")
            .arg(dir.path().join("config.db"));
        // Settings in the developer's own environment would win over the files.
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("STORYSHIP_") {
                cmd.env_remove(name);
            }
        }
        if let Some(pages) = env_pages {
            cmd.env("STORYSHIP__UPWORK_PAGES", pages);
        }
        cmd.assert().success();
        Ok(server.stats.requests.load(SeqCst))
    };

    for name in ["default", "custom", "local"] {
        let file = cwd_config.join(format!("{name}.toml"));
        fs::write(&file, "upwork_pages = 3")?;
        assert_eq!(requests(None)?, 2, "config/{name} overrode --config");
        fs::remove_file(&file)?;
    }
    assert_eq!(
        requests(Some("1"))?,
        1,
        "environment must win over --config"
    );
    Ok(())
}

#[test]
fn test_offline_without_tty_makes_no_http_requests() -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::atomic::Ordering::SeqCst;
    let server = feed_server::FeedServer::start(0, Duration::ZERO);
    let temp_dir = tempdir()?;
    let url = server.url("/feed/1?items=3");

    let mut cmd = cargo_bin_cmd!("storyship");
    cmd.arg("--get-from-url")
        .arg(&url)
        .arg("--offline")
        .arg("--db")
        .arg(temp_dir.path().join("offline.db"));

    cmd.assert().success().stderr(predicate::str::contains(
        "Offline mode enabled, skipping remote refresh.",
    ));
    assert_eq!(server.stats.requests.load(SeqCst), 0);
    Ok(())
}

#[test]
fn test_upwork_pages_fetches_multiple_pages() -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::atomic::Ordering::SeqCst;
    let server = feed_server::FeedServer::start(0, Duration::ZERO);
    let temp_dir = tempdir()?;
    let url = server.url("/feed/1?paging=0;100");

    let mut cmd = cargo_bin_cmd!("storyship");
    cmd.arg("--get-from-url")
        .arg(&url)
        .arg("--upwork-pages")
        .arg("3")
        .arg("--reload")
        .arg("--db")
        .arg(temp_dir.path().join("pages.db"));

    cmd.assert().success();
    assert_eq!(server.stats.requests.load(SeqCst), 3);
    Ok(())
}

#[test]
fn test_bare_get_from_url_uses_feed_link_not_story_link() -> Result<(), Box<dyn std::error::Error>>
{
    use std::sync::atomic::Ordering::SeqCst;
    let feed_server = feed_server::FeedServer::start(0, Duration::ZERO);
    let story_server = feed_server::FeedServer::start(0, Duration::ZERO);
    let temp_dir = tempdir()?;
    let file_path = temp_dir.path().join("local.xml");
    let rss = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0"><channel>
            <title>Local</title>
            <link>{}</link>
            <description>d</description>
            <item>
                <title>Story</title>
                <link>{}</link>
                <description>body</description>
            </item>
        </channel></rss>"#,
        feed_server.url("/feed/1?items=1"),
        story_server.url("/feed/2?items=1"),
    );
    fs::write(&file_path, rss)?;

    let mut cmd = cargo_bin_cmd!("storyship");
    cmd.arg("--get-from-url")
        .arg("--file")
        .arg(&file_path)
        .arg("--reload")
        .arg("--db")
        .arg(temp_dir.path().join("bare.db"));

    cmd.assert().success();
    assert_eq!(feed_server.stats.requests.load(SeqCst), 1);
    assert_eq!(story_server.stats.requests.load(SeqCst), 0);
    Ok(())
}

#[test]
fn test_reload_exits_nonzero_on_sqlite_write_lock() -> Result<(), Box<dyn std::error::Error>> {
    let server = feed_server::FeedServer::start(0, Duration::ZERO);
    let temp_dir = tempdir()?;
    let db = temp_dir.path().join("locked.db");
    let url = server.url("/feed/1?items=2");

    // Pre-create DB and feed row, then hold an exclusive write lock.
    let mut store = storyship::store::Store::open(&db)?;
    store.ensure_feeds(std::slice::from_ref(&url))?;
    drop(store);

    let locker = rusqlite::Connection::open(&db)?;
    locker.execute_batch("BEGIN EXCLUSIVE;")?;

    let mut cmd = cargo_bin_cmd!("storyship");
    cmd.arg("--get-from-url")
        .arg(&url)
        .arg("--reload")
        .arg("--db")
        .arg(&db);

    cmd.assert().failure().stderr(
        predicate::str::contains("Failed to commit")
            .or(predicate::str::contains("database is locked")),
    );
    let _ = locker.execute_batch("ROLLBACK;");
    Ok(())
}

#[test]
fn test_non_tty_empty_feed_exits_nonzero() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempdir()?;
    let file_path = temp_dir.path().join("empty.xml");
    fs::write(
        &file_path,
        r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Empty</title></channel></rss>"#,
    )?;
    let mut cmd = cargo_bin_cmd!("storyship");
    cmd.arg("--file")
        .arg(&file_path)
        .arg("--db")
        .arg(temp_dir.path().join("empty.db"));
    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("No RSS items found."));
    Ok(())
}

#[test]
fn test_local_file_truncation_exits_nonzero() -> Result<(), Box<dyn std::error::Error>> {
    use std::fmt::Write as _;
    let temp_dir = tempdir()?;
    let file_path = temp_dir.path().join("huge.xml");
    let mut xml =
        String::from(r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Big</title>"#);
    for i in 0..=storyship::parser::MAX_STORIES_PER_FEED {
        let _ = write!(xml, "<item><guid>{i}</guid><title>S{i}</title></item>");
    }
    xml.push_str("</channel></rss>");
    fs::write(&file_path, xml)?;

    let mut cmd = cargo_bin_cmd!("storyship");
    cmd.arg("--file")
        .arg(&file_path)
        .arg("--db")
        .arg(temp_dir.path().join("huge.db"));
    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("truncated"));
    Ok(())
}
