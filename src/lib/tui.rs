use std::{io, panic};

use anyhow::Result;
use crossterm::{
    event::{DisableMouseCapture, EnableMouseCapture},
    terminal::{self, size, EnterAlternateScreen, LeaveAlternateScreen},
};
use is_terminal_polyfill::IsTerminal;
use ratatui::{backend::CrosstermBackend, Terminal};
use tokio::sync::mpsc;

#[doc(hidden)]
pub type CrosstermTerminal = ratatui::Terminal<ratatui::backend::CrosstermBackend<std::io::Stderr>>;

use crate::{
    app::App,
    event::{Event, EventHandler},
    fetcher::{spawn_refresh, FetchConfig, FetchEvent},
    ui, update,
};

/// Representation of a terminal user interface.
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
    pub fn enter(&mut self) -> Result<()> {
        terminal::enable_raw_mode()?;
        if std::io::stderr().is_terminal() {
            crossterm::execute!(io::stderr(), EnterAlternateScreen)?;
        }

        let panic_hook = panic::take_hook();
        panic::set_hook(Box::new(move |panic| {
            let _ = Self::reset();
            panic_hook(panic);
        }));

        self.terminal.hide_cursor()?;
        self.terminal.clear()?;
        Ok(())
    }

    /// Draws the terminal interface by rendering the widgets.
    pub fn draw(&mut self, app: &mut App) -> Result<()> {
        self.terminal.draw(|frame| ui::render(app, frame))?;
        Ok(())
    }

    fn reset() -> Result<()> {
        terminal::disable_raw_mode()?;
        if std::io::stderr().is_terminal() {
            crossterm::execute!(io::stderr(), LeaveAlternateScreen, DisableMouseCapture)?;
        } else {
            crossterm::execute!(io::stderr(), LeaveAlternateScreen)?;
        }
        Ok(())
    }

    /// Exits the terminal interface.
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

fn trigger_background_refresh(
    app: &mut App<'_>,
    fetch_tx: &mpsc::UnboundedSender<FetchEvent>,
) {
    if app.is_refreshing || app.urls.is_empty() {
        app.refresh_requested = false;
        return;
    }
    let Some(store) = &app.store else {
        app.refresh_requested = false;
        return;
    };
    let db_path = store.path().to_path_buf();
    let targets = app.fetch_targets();
    if targets.is_empty() {
        app.refresh_requested = false;
        return;
    }
    app.is_refreshing = true;
    app.refresh_requested = false;
    app.refresh_summary = None;
    let _ = spawn_refresh(db_path, targets, FetchConfig::default(), fetch_tx.clone());
}

/// Initialize [TUI](`Tui`) and execute non-blocking main event loop.
pub async fn start_terminal(app: &mut App<'_>) -> Result<()> {
    let backend = CrosstermBackend::new(std::io::stderr());
    let terminal = Terminal::new(backend)?;
    let events = EventHandler::new(50);
    let mut tui = Tui::new(terminal, events);
    tui.enter()?;

    let (fetch_tx, mut fetch_rx) = mpsc::unbounded_channel::<FetchEvent>();

    // Draw immediately before kicking off background work so startup is < 50 ms.
    tui.draw(app)?;

    if !app.offline && app.store.is_some() && !app.urls.is_empty() {
        trigger_background_refresh(app, &fetch_tx);
    }

    let mut dirty = false;
    let mut last_seen_new = 0usize;

    while !app.should_quit {
        if app.toggle_mouse_capture {
            if app.mouse_capture {
                tui.enable_mouse_capture()?;
            } else {
                tui.disable_mouse_capture()?;
            }
            app.toggle_mouse_capture = false;
            dirty = true;
        }

        if app.refresh_requested {
            trigger_background_refresh(app, &fetch_tx);
            dirty = true;
        }

        if dirty {
            tui.draw(app)?;
            dirty = false;
        }

        tokio::select! {
            ev = tui.events.next() => {
                let (width, height) = size()?;
                match ev? {
                    Event::Tick => {
                        if app.tick() {
                            dirty = true;
                        }
                    }
                    Event::Key(key_event) => {
                        let mut deferred_filter = false;
                        if app.input_mode {
                            match key_event.code {
                                crossterm::event::KeyCode::Char(c) => {
                                    app.input_string.push(c);
                                    deferred_filter = true;
                                }
                                crossterm::event::KeyCode::Backspace => {
                                    app.input_string.pop();
                                    deferred_filter = true;
                                }
                                _ => update::update_on_key(app, key_event, height),
                            }
                        } else {
                            update::update_on_key(app, key_event, height);
                        }
                        // Drain any queued keys from fast typing or paste before querying/redrawing.
                        while !app.should_quit {
                            match tui.events.try_next() {
                                Some(Event::Key(next_key)) => {
                                    if app.input_mode {
                                        match next_key.code {
                                            crossterm::event::KeyCode::Char(c) => {
                                                app.input_string.push(c);
                                                deferred_filter = true;
                                            }
                                            crossterm::event::KeyCode::Backspace => {
                                                app.input_string.pop();
                                                deferred_filter = true;
                                            }
                                            _ => {
                                                if deferred_filter {
                                                    app.update_filter();
                                                    deferred_filter = false;
                                                }
                                                update::update_on_key(app, next_key, height);
                                            }
                                        }
                                    } else {
                                        update::update_on_key(app, next_key, height);
                                    }
                                }
                                Some(Event::Resize(_, _)) => {}
                                _ => break,
                            }
                        }
                        if deferred_filter {
                            app.update_filter();
                        }
                        dirty = true;
                    }
                    Event::Mouse(mouse_event) => {
                        if app.mouse_capture {
                            update::update_on_mouse(app, mouse_event, width, height);
                            dirty = true;
                        }
                    }
                    Event::Resize(_, _) => {
                        dirty = true;
                    }
                }
            }
            Some(fev) = fetch_rx.recv() => {
                match fev {
                    FetchEvent::BatchApplied(summary) => {
                        let had_new = summary.new_stories > last_seen_new;
                        last_seen_new = summary.new_stories;
                        app.refresh_summary = Some(summary);
                        if had_new || app.total_stories == 0 {
                            app.reload_from_store(false);
                        }
                        dirty = true;
                    }
                    FetchEvent::Finished(summary) => {
                        app.is_refreshing = false;
                        app.refresh_summary = Some(summary);
                        last_seen_new = 0;
                        app.reload_from_store(false);
                        dirty = true;
                    }
                }
            }
        }
    }

    tui.exit()?;
    Ok(())
}
