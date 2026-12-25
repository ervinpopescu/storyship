#[macro_use]
extern crate log;

use anyhow::Result;
use clap::Parser;
use is_terminal_polyfill::IsTerminal;
use reqwest::Client;
use rss::Channel;
use std::{fs::File, io::BufReader};
use storyship::{
    app::App,
    args::Args,
    channel::{get_channel, handle_errors, parse_channel, UnifiedChannel},
    config::AppConfig,
    consts::DEFAULT_PAGES,
    tui::start_terminal,
};
use atom_syndication::Feed;

#[doc(hidden)]
#[tokio::main]
async fn main() -> Result<()> {
    // Initialize env_logger to ensure logs are always captured for assert_cmd
    // Only init if it hasn't been done already (e.g. by test harness)
    let _ = env_logger::Builder::from_env("RUST_LOG") // Use RUST_LOG env var for filter
        .filter_level(log::LevelFilter::Info) // Set default level to INFO
        .target(env_logger::Target::Stderr)
        .try_init();

    let args = Args::parse();
    let config = AppConfig::new(args.config.as_deref()).unwrap_or_default();

    let mut urls = Vec::new();
    
    // Add URLs from CLI
    if let Some(cli_urls) = args.get_from_url.clone() {
        if !cli_urls.is_empty() {
            urls.extend(cli_urls);
        } else {
            // Try to get URL from file if get_from_url is specified but empty
            let file_path = args.file.as_ref().ok_or_else(|| {
                anyhow::anyhow!("File path is required if --get-from-url is used without a value. To use config URLs, remove --get-from-url flag.")
            })?;
            let read_file = File::open(file_path)?;
            let mut reader = BufReader::new(read_file);
            let mut buffer = Vec::new();
            use std::io::Read;
            reader.read_to_end(&mut buffer)?;
            
            if let Ok(channel) = Channel::read_from(&buffer[..]) {
                urls.push(channel.link().to_string());
            } else if let Ok(feed) = Feed::read_from(&buffer[..]) {
                if let Some(l) = feed.links().first() {
                    urls.push(l.href().to_string());
                }
            }
        }
    }

    // Add URLs from config if no URLs from CLI AND no file argument
    if urls.is_empty() && args.file.is_none() {
        urls.extend(config.urls.clone());
    }
    
    // If no URLs are found and no file, return an error
    if urls.is_empty() && args.file.is_none() {
        // Log the error for visibility before returning
        error!("No feed sources provided. Use --file, --get-from-url, or configure URLs in config.toml.");
        return Err(anyhow::anyhow!("No feed sources provided."));
    }

    let (titles, descriptions, links, dates, source_indices, feed_titles) = if !urls.is_empty() {
        log::info!("reading from {} remote RSS channels", urls.len());
        let mut all_titles = Vec::<String>::new();
        let mut all_descriptions = Vec::<String>::new();
        let mut all_links = Vec::<String>::new();
        let mut all_dates = Vec::<Option<String>>::new();
        let mut all_source_indices = Vec::<usize>::new();
        let mut all_feed_titles = Vec::<String>::new();
        let client = Client::new();
        let pages = args.upwork_pages.unwrap_or(config.upwork_pages).max(DEFAULT_PAGES);

        for (url_idx, url) in urls.iter().enumerate() {
            let mut current_feed_title = String::new();
            for i in 1..=pages {
                let remote_channel = get_channel(url.clone(), i, &client).await;
                match remote_channel {
                    Ok(remote_channel) => {
                        let (f_title, mut remote_titles, mut remote_descriptions, mut remote_links, mut remote_dates) =
                            parse_channel(&remote_channel);
                        if i == 1 {
                            current_feed_title = f_title;
                        }
                        let count = remote_titles.len();
                        all_titles.append(&mut remote_titles);
                        all_descriptions.append(&mut remote_descriptions);
                        all_links.append(&mut remote_links);
                        all_dates.append(&mut remote_dates);
                        all_source_indices.extend(std::iter::repeat(url_idx).take(count));
                    }
                    Err(e) => {
                        handle_errors(e);
                    }
                }
            }
            if current_feed_title.is_empty() {
                current_feed_title = url.clone();
            }
            all_feed_titles.push(current_feed_title);
        }
        (all_titles, all_descriptions, all_links, all_dates, all_source_indices, all_feed_titles)
    } else {
        // Fallback to local file if provided (this branch should only be hit if args.file.is_some())
        let file_path = args.file.as_ref().expect("File path should exist here.");
        let read_file = File::open(file_path)?;
        let mut reader = BufReader::new(read_file);
        let mut buffer = Vec::new();
        use std::io::Read;
        reader.read_to_end(&mut buffer)?;

        let unified = if let Ok(channel) = Channel::read_from(&buffer[..]) {
            UnifiedChannel::Rss(channel)
        } else if let Ok(feed) = Feed::read_from(&buffer[..]) {
            UnifiedChannel::Atom(feed)
        } else {
            return Err(anyhow::anyhow!("Local file is neither RSS nor Atom"));
        };

        let (f_title, t, d, l, dates) = parse_channel(&unified);
        let count = t.len();
        (t, d, l, dates, vec![0; count], vec![f_title])
    };

    let mut app = App::new(titles, descriptions, links, dates, source_indices, feed_titles, config);
    app.urls = urls; // Store the final list of URLs used
    if app.items.is_empty() {
        error!("No RSS items found. Check the URL or your internet connection.");
        // Return an error to indicate failure
        return Err(anyhow::anyhow!("No RSS items found. Check the URL or your internet connection."));
    }

    // Only start the terminal if running interactively (not piped / test harness)
    if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
        start_terminal(&mut app).await?;
    } else {
        // If running as a test, just exit after fetching
        // This prevents the TUI from starting and hanging the test runner
        info!("Running in test environment, skipping TUI start.");
    }
    
    Ok(())
}
