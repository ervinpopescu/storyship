//! [RSS](https://www.rssboard.org/rss-specification) reader for the terminal. Built using [ratatui](https://docs.rs/ratatui/latest/ratatui/) and
//! [rss](https://docs.rs/rss/latest/rss/). Currently supports only [Upwork](https://upwork.com).

#![deny(missing_docs)]

/// contains the `clap`-based [`Args`] struct
///
/// [`Args`]: args::Args
pub mod args;

/// Constants
pub mod consts;

/// contains the [`App`] struct (global program state)
///
/// [`App`]: app::App
pub mod app;

/// gets a remote RSS channel (if [`Args.get_from_url`] is set) and parses the local/remote RSS channel
///
/// [`Args.get_from_url`]: args/struct.Args.html#structfield.get_from_url
pub mod channel;

/// defines the event handler [`EventHandler`]
///
/// [`EventHandler`]: event::EventHandler
pub mod event;

/// defines the [`Tui`] struct (a representation of a terminal user interface)
///
/// [`Tui`]: tui::Tui
pub mod tui;

/// UI rendering functions
pub mod ui;

/// handles key and mouse events
pub mod update;

/// handles application configuration
pub mod config;

/// sanitizes untrusted feed text and URLs before rendering or opening
pub mod sanitize;

/// fast streaming RSS 2.0, RSS 1.0 (RDF), and Atom parser
pub mod parser;

/// SQLite-backed offline storage with WAL mode, windowed queries, and read state
pub mod store;

/// parallel background feed fetcher with timeouts and conditional HTTP requests
pub mod fetcher;
