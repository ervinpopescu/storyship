use assert_cmd::prelude::*;
use predicates::prelude::*;
use std::fs;
use std::process::Command;
use std::time::Duration;
use tempfile::tempdir;

#[path = "support/feed_server.rs"]
mod feed_server;

#[test]
fn test_cli_help() -> Result<(), Box<dyn std::error::Error>> {
    let mut cmd = Command::cargo_bin("storyship")?;
    cmd.arg("--help");
    cmd.assert().success().stdout(predicate::str::contains("Usage: storyship"));
    Ok(())
}

#[tokio::test]
async fn test_main_without_args_fails() -> Result<(), Box<dyn std::error::Error>> {
    let mut cmd = Command::cargo_bin("storyship")?;
    // Point to an empty/non-existent config to ensure no URLs are picked up
    cmd.arg("--config").arg("/tmp/non-existent-config-storyship.toml");
    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("No feed sources provided."));
    Ok(())
}

#[tokio::test]
async fn test_main_with_file_arg_starts_and_quits() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempdir()?;
    let file_path = temp_dir.path().join("test_feed.xml");
    
    // A minimal valid RSS 2.0 feed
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

    let mut cmd = Command::cargo_bin("storyship")?;
    cmd.arg("--file")
        .arg(&file_path)
        .arg("--db")
        .arg(temp_dir.path().join("test.db"));

    // Check for a log message indicating feed parsing succeeded
    cmd.assert()
        .success()
        .stderr(predicate::str::contains("Parsing local feed with 1 items"))
        .stderr(predicate::str::contains("Running in test environment, skipping TUI start."));
    Ok(())
}

#[tokio::test]
async fn test_main_with_remote_url_arg_starts_and_quits() -> Result<(), Box<dyn std::error::Error>> {
    let server = feed_server::FeedServer::start(0, Duration::ZERO);
    let temp_dir = tempdir()?;
    let url = server.url("/feed/1?items=5");
    let mut cmd = Command::cargo_bin("storyship")?;
    cmd.arg("--get-from-url")
        .arg(&url)
        .arg("--db")
        .arg(temp_dir.path().join("test.db"));

    cmd.assert()
        .success()
        .stderr(predicate::str::contains("Running in test environment, skipping TUI start."));
    Ok(())
}

#[tokio::test]
async fn test_main_with_config_urls_starts_and_quits() -> Result<(), Box<dyn std::error::Error>> {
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

    let mut cmd = Command::cargo_bin("storyship")?;
    cmd.arg("--config")
        .arg(config_file_path.to_str().unwrap())
        .arg("--db")
        .arg(temp_dir.path().join("test.db"));

    cmd.assert()
        .success()
        .stderr(predicate::str::contains("Running in test environment, skipping TUI start."));

    Ok(())
}
