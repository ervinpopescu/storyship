use std::{
    io::{self},
    panic,
};

use anyhow::Result;
use crossterm::{
    event::{DisableMouseCapture, EnableMouseCapture},
    terminal::{self, size, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use reqwest::Client;
use is_terminal_polyfill::IsTerminal;

#[doc(hidden)]
pub type CrosstermTerminal = ratatui::Terminal<ratatui::backend::CrosstermBackend<std::io::Stderr>>;

use crate::{
    app::App,
    event::{Event, EventHandler},
    ui,
    update,
    channel::{get_channel, parse_channel},
    consts::DEFAULT_PAGES,
};

/// Representation of a terminal user interface.
///
/// It is responsible for setting up the terminal,
/// initializing the interface and handling the draw events.
pub struct Tui {
    /// Interface to the Terminal.
    terminal: CrosstermTerminal,
    /// Terminal event handler.
    pub events: EventHandler,
}

impl Tui {
    /// Constructs a new instance of [`Tui`].
    pub fn new(terminal: CrosstermTerminal, events: EventHandler) -> Self {
        Self { terminal, events }
    }

    /// Initializes the terminal interface.
    ///
    /// It enables the raw mode and sets terminal properties.
    pub fn enter(&mut self) -> Result<()> {
        terminal::enable_raw_mode()?;
        if std::io::stderr().is_terminal() {
            crossterm::execute!(io::stderr(), EnterAlternateScreen)?;
        }

        // Define a custom panic hook to reset the terminal properties.
        // This way, you won't have your terminal messed up if an unexpected error happens.
        let panic_hook = panic::take_hook();
        panic::set_hook(Box::new(move |panic| {
            Self::reset().expect("failed to reset the terminal");
            panic_hook(panic);
        }));

        self.terminal.hide_cursor()?;
        self.terminal.clear()?;
        Ok(())
    }

    /// [`Draw`] the terminal interface by [`rendering`] the widgets.
    ///
    /// [`Draw`]: crate::tui::Terminal::draw
    /// [`rendering`]: crate::ui::render
    pub fn draw(&mut self, app: &mut App) -> Result<()> {
        self.terminal.draw(|frame| ui::render(app, frame))?;
        Ok(())
    }

    /// Resets the terminal interface.
    ///
    /// This function is also used for the panic hook to revert
    /// the terminal properties if unexpected errors occur.
    fn reset() -> Result<()> {
        terminal::disable_raw_mode()?;
        // Only disable mouse capture if it was enabled (i.e., in a TTY)
        if std::io::stderr().is_terminal() {
            crossterm::execute!(io::stderr(), LeaveAlternateScreen, DisableMouseCapture)?;
        } else {
            crossterm::execute!(io::stderr(), LeaveAlternateScreen)?;
        }
        Ok(())
    }

    /// Exits the terminal interface.
    ///
    /// It disables the raw mode and reverts back the terminal properties.
    pub fn exit(&mut self) -> Result<()> {
        Self::reset()?;
        self.terminal.show_cursor()?;
        Ok(())
    }

    /// Enables mouse capture.
    pub fn enable_mouse_capture(&self) -> Result<()> {
        if std::io::stderr().is_terminal() {
            crossterm::execute!(io::stderr(), EnableMouseCapture)?;
        }
        Ok(())
    }

    /// Disables mouse capture.
    pub fn disable_mouse_capture(&self) -> Result<()> {
        if std::io::stderr().is_terminal() {
            crossterm::execute!(io::stderr(), DisableMouseCapture)?;
        }
        Ok(())
    }
}

/// Initialize [TUI](`Tui`) and execute main loop
pub async fn start_terminal(app: &mut App<'_>) -> Result<()> {
    // Initialize the terminal user interface.
    let backend = CrosstermBackend::new(std::io::stderr());
    let terminal = Terminal::new(backend)?;
    let events = EventHandler::new(50);
    let mut tui = Tui::new(terminal, events);
    tui.enter()?;

    // Start the main loop.
    while !app.should_quit {
        // Handle mouse capture toggle
        if app.toggle_mouse_capture {
            if app.mouse_capture {
                tui.enable_mouse_capture()?;
            } else {
                tui.disable_mouse_capture()?;
            }
            app.toggle_mouse_capture = false;
        }

        // Render the user interface.
        tui.draw(app)?;
        // Handle events.
        let (width, height) = size()?;
        match tui.events.next().await? {
            Event::Tick => {
                app.tick();
            }
            Event::Key(key_event) => {
                update::update_on_key(app, key_event, height);
                
                if app.refresh_requested {
                    let urls = app.urls.clone();
                    if !urls.is_empty() {
                         app.is_refreshing = true;
                         app.refresh_requested = false;
                         // Force a draw to show the refreshing state
                         tui.draw(app)?;

                         // Perform refresh
                         let client = Client::new();
                         let pages = app.config.upwork_pages.max(DEFAULT_PAGES);
                         let mut all_titles = Vec::new();
                         let mut all_descriptions = Vec::new();
                         let mut all_links = Vec::new();
                         let mut all_dates = Vec::new();
                         let mut all_source_indices = Vec::new();
                         let mut all_feed_titles = Vec::new();

                         for (url_idx, url) in urls.iter().enumerate() {
                             let mut current_feed_title = String::new();
                             for i in 1..=pages {
                                 if let Ok(remote_channel) = get_channel(url.clone(), i, &client).await {
                                     let (f_title, mut t, mut d, mut l, mut dates) = parse_channel(&remote_channel);
                                     if i == 1 {
                                         current_feed_title = f_title;
                                     }
                                     let count = t.len();
                                     all_titles.append(&mut t);
                                     all_descriptions.append(&mut d);
                                     all_links.append(&mut l);
                                     all_dates.append(&mut dates);
                                     all_source_indices.extend(std::iter::repeat(url_idx).take(count));
                                 }
                             }
                             if current_feed_title.is_empty() {
                                 current_feed_title = url.clone();
                             }
                             all_feed_titles.push(current_feed_title);
                         }
                         
                         app.refresh(all_titles, all_descriptions, all_links, all_dates, all_source_indices, all_feed_titles);
                         app.is_refreshing = false;
                    } else {
                        app.refresh_requested = false;
                    }
                }
            }
            Event::Mouse(mouse_event) => {
                if app.mouse_capture {
                    update::update_on_mouse(app, mouse_event, width, height);
                }
            }
            Event::Resize(_, _) => {}
        };
    }

    // Exit the user interface.
    tui.exit()?;
    Ok(())
}