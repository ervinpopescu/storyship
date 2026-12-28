#[macro_use]
extern crate log;

use std::{fs::File, io::BufReader, path::PathBuf, time::Duration};

use anyhow::Result;
use clap::Parser;
use is_terminal_polyfill::IsTerminal;
use storyship::{
    app::App,
    args::Args,
    config::AppConfig,
    consts::DEFAULT_PAGES,
    fetcher::{refresh_all, FetchConfig, FetchTarget},
    parser::parse_feed,
    store::{FeedUpdate, Store},
    tui::start_terminal,
};

#[doc(hidden)]
fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let res = runtime.block_on(async_main());
    // Never block exit indefinitely on uninterruptible blocking tasks (e.g. DNS lookup).
    runtime.shutdown_timeout(Duration::from_millis(250));
    res
}

async fn async_main() -> Result<()> {
    let _ = env_logger::Builder::from_env("RUST_LOG")
        .filter_level(log::LevelFilter::Info)
        .target(env_logger::Target::Stderr)
        .try_init();

    let args = Args::parse();
    let config = AppConfig::new(args.config.as_deref()).unwrap_or_default();
    let upwork_pages = args
        .upwork_pages
        .unwrap_or(config.upwork_pages)
        .max(DEFAULT_PAGES);

    let mut urls = Vec::new();
    if let Some(cli_urls) = args.get_from_url.clone() {
        if !cli_urls.is_empty() {
            urls.extend(cli_urls);
        } else {
            let file_path = args.file.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "File path is required if --get-from-url is used without a value. To use config URLs, remove --get-from-url flag."
                )
            })?;
            let read_file = File::open(file_path)?;
            let mut reader = BufReader::new(read_file);
            let mut buffer = Vec::new();
            use std::io::Read;
            reader.read_to_end(&mut buffer)?;

            let parsed = parse_feed(&buffer)?;
            if !parsed.link.is_empty() {
                urls.push(parsed.link);
            } else {
                return Err(anyhow::anyhow!(
                    "Local feed file does not contain a valid HTTP(S) feed link."
                ));
            }
        }
    }

    if urls.is_empty() && args.file.is_none() {
        urls.extend(config.urls.clone());
    }

    if urls.is_empty() && args.file.is_none() {
        error!(
            "No feed sources provided. Use --file, --get-from-url, or configure URLs in config.toml."
        );
        return Err(anyhow::anyhow!("No feed sources provided."));
    }

    let db_path = args
        .db
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(Store::default_path);
    let mut store = Store::open(&db_path)?;

    // Import local --file into SQLite store when provided
    let mut local_truncated = None;
    if urls.is_empty() {
        if let Some(file_path) = args.file.as_ref() {
            let bytes = std::fs::read(file_path)?;
            let parsed = parse_feed(&bytes)?;
            let truncated_msg = if parsed.truncated {
                let msg = format!(
                    "local feed exceeded parser limits (truncated at {} stories)",
                    parsed.stories.len()
                );
                warn!("{msg}");
                Some(msg)
            } else {
                None
            };
            info!("Parsing local feed with {} items", parsed.stories.len());
            let canonical = std::fs::canonicalize(file_path)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| file_path.clone());
            let file_url = format!("file://{canonical}");
            let feeds = store.ensure_feeds(std::slice::from_ref(&file_url))?;
            let fid = feeds[0].id;
            store.apply_feed_updates(&[FeedUpdate {
                feed_id: fid,
                title: if parsed.title.is_empty() {
                    Some(file_path.clone())
                } else {
                    Some(parsed.title)
                },
                etag: None,
                last_modified: None,
                replace_validators: true,
                generation: None,
                error: truncated_msg.clone(),
                stories: parsed.stories,
            }])?;
            local_truncated = truncated_msg;
            urls.push(file_url);
        }
    }

    let is_tty = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let is_local_only = urls.len() == 1 && urls[0].starts_with("file://");

    // Headless reload mode (--reload) or non-TTY test harness
    if args.reload || !is_tty {
        if let Some(msg) = local_truncated {
            return Err(anyhow::anyhow!("{msg}"));
        }
        if !urls.is_empty() && !is_local_only {
            if args.offline {
                info!("Offline mode enabled, skipping remote refresh.");
            } else {
                let feeds = store.ensure_feeds(&urls)?;
                let targets: Vec<FetchTarget> = feeds.iter().map(FetchTarget::from).collect();
                let fetch_cfg = FetchConfig {
                    upwork_pages,
                    ..Default::default()
                };
                let summary = refresh_all(db_path.clone(), targets, fetch_cfg).await;
                info!(
                    "Refresh complete: {}/{} feeds (+{} new, {} unchanged, {} errors, {} commit errors)",
                    summary.completed,
                    summary.total,
                    summary.new_stories,
                    summary.not_modified,
                    summary.errors,
                    summary.commit_errors
                );
                if summary.commit_errors > 0 || summary.errors > 0 {
                    return Err(anyhow::anyhow!(
                        "Refresh failed ({} fetch error(s), {} commit error(s)){}",
                        summary.errors,
                        summary.commit_errors,
                        summary
                            .commit_error_message
                            .map(|m| format!(": {m}"))
                            .unwrap_or_default()
                    ));
                }
            }
        }
        if !args.offline || is_local_only {
            let feeds = store.list_feeds_for_urls(&urls)?;
            let feed_ids: Vec<i64> = feeds.iter().map(|f| f.id).collect();
            if store.count_stories_in(Some(&feed_ids), "")? == 0 {
                error!("No RSS items found. Check the URL or your internet connection.");
                return Err(anyhow::anyhow!(
                    "No RSS items found. Check the URL or your internet connection."
                ));
            }
        }
        if !is_tty && !args.reload {
            info!("Running in test environment, skipping TUI start.");
        }
        return Ok(());
    }

    // Interactive TUI: open immediately from SQLite (< 50 ms) and refresh in background
    let mut app = App::from_store(store, urls, config, args.offline || is_local_only)?;
    if let Some(msg) = local_truncated {
        app.last_error = Some(msg);
    }
    app.upwork_pages = upwork_pages;
    start_terminal(&mut app).await?;

    Ok(())
}
