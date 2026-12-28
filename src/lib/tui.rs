use std::{
    io, panic,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::Result;
use crossterm::{
    event::{DisableMouseCapture, EnableMouseCapture, KeyCode},
    terminal::{self, size, EnterAlternateScreen, LeaveAlternateScreen},
};
use is_terminal_polyfill::IsTerminal;
use ratatui::{backend::CrosstermBackend, Terminal};
use tokio::sync::mpsc;

#[doc(hidden)]
pub type CrosstermTerminal = ratatui::Terminal<ratatui::backend::CrosstermBackend<std::io::Stderr>>;

use crate::{
    app::{App, DbWriteOp},
    event::{Event, EventHandler},
    fetcher::{spawn_refresh, FetchConfig, FetchEvent, RefreshCancel},
    store::Store,
    ui, update,
};

/// Representation of a terminal user interface with automatic cleanup on drop.
pub struct Tui {
    /// Interface to the Terminal.
    terminal: CrosstermTerminal,
    /// Terminal event handler.
    pub events: EventHandler,
    entered: bool,
}

impl Tui {
    /// Constructs a new instance of [`Tui`].
    pub fn new(terminal: CrosstermTerminal, events: EventHandler) -> Self {
        Self {
            terminal,
            events,
            entered: false,
        }
    }

    /// Initializes the terminal interface.
    pub fn enter(&mut self) -> Result<()> {
        terminal::enable_raw_mode()?;
        self.entered = true;
        if std::io::stderr().is_terminal() {
            if let Err(e) = crossterm::execute!(io::stderr(), EnterAlternateScreen) {
                let _ = Self::reset();
                self.entered = false;
                return Err(e.into());
            }
        }

        let panic_hook = panic::take_hook();
        panic::set_hook(Box::new(move |panic| {
            let _ = Self::reset();
            panic_hook(panic);
        }));

        if let Err(e) = self.terminal.hide_cursor() {
            let _ = Self::reset();
            self.entered = false;
            return Err(e.into());
        }
        if let Err(e) = self.terminal.clear() {
            let _ = Self::reset();
            self.entered = false;
            return Err(e.into());
        }
        Ok(())
    }

    /// Draws the terminal interface by rendering the widgets.
    pub fn draw(&mut self, app: &mut App) -> Result<()> {
        self.terminal.draw(|frame| ui::render(app, frame))?;
        Ok(())
    }

    fn reset() -> Result<()> {
        let _ = terminal::disable_raw_mode();
        if std::io::stderr().is_terminal() {
            crossterm::execute!(io::stderr(), LeaveAlternateScreen, DisableMouseCapture)?;
        } else {
            crossterm::execute!(io::stderr(), LeaveAlternateScreen)?;
        }
        Ok(())
    }

    /// Exits the terminal interface.
    pub fn exit(&mut self) -> Result<()> {
        if self.entered {
            self.entered = false;
            let _ = Self::reset();
            let _ = self.terminal.show_cursor();
        }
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

impl Drop for Tui {
    fn drop(&mut self) {
        if self.entered {
            let _ = Self::reset();
            let _ = self.terminal.show_cursor();
            self.entered = false;
        }
    }
}

fn spawn_db_writer(
    db_path: std::path::PathBuf,
    result_tx: mpsc::UnboundedSender<(DbWriteOp, Result<(), String>)>,
) -> (
    mpsc::UnboundedSender<DbWriteOp>,
    tokio::sync::oneshot::Receiver<()>,
    Arc<AtomicBool>,
) {
    let (op_tx, mut op_rx) = mpsc::unbounded_channel::<DbWriteOp>();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_c = cancel.clone();
    // Use a detached OS thread so Tokio runtime drop never blocks past the exit flush timeout.
    std::thread::spawn(move || {
        let mut store_opt = Store::open(&db_path).ok();
        while let Some(op) = op_rx.blocking_recv() {
            if cancel_c.load(Ordering::Relaxed) {
                break;
            }
            if store_opt.is_none() {
                store_opt = Store::open(&db_path).ok();
            }
            let res = match store_opt.as_ref() {
                Some(store) => match &op {
                    DbWriteOp::SetStoryRead {
                        story_id, is_read, ..
                    } => store.set_story_read(*story_id, *is_read),
                    DbWriteOp::MarkAllRead { feed_ids } => {
                        store.mark_all_read_in(feed_ids.as_deref())
                    }
                }
                .map_err(|e| e.to_string()),
                None => Err("failed to open SQLite database for write".to_string()),
            };
            let _ = result_tx.send((op, res));
        }
        let _ = done_tx.send(());
    });
    (op_tx, done_rx, cancel)
}

fn trigger_background_refresh(
    app: &mut App<'_>,
    fetch_tx: &mpsc::UnboundedSender<FetchEvent>,
    active_refresh: &mut Option<RefreshCancel>,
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
    let urls = app.remote_urls();
    if urls.is_empty() {
        app.refresh_requested = false;
        return;
    }
    app.is_refreshing = true;
    app.refresh_requested = false;
    app.refresh_summary = None;
    let cfg = FetchConfig {
        upwork_pages: app.upwork_pages,
        ..Default::default()
    };
    let cancel = RefreshCancel::new();
    *active_refresh = Some(cancel.clone());
    let _handle = spawn_refresh(db_path, urls, cfg, fetch_tx.clone(), cancel);
}

fn apply_key_batched(
    app: &mut App<'_>,
    key_event: crossterm::event::KeyEvent,
    height: u16,
    deferred_filter: &mut bool,
) {
    if app.input_mode {
        match key_event.code {
            KeyCode::Char(c) => {
                app.input_string.push(c);
                *deferred_filter = true;
            }
            KeyCode::Backspace => {
                app.input_string.pop();
                *deferred_filter = true;
            }
            _ => {
                if *deferred_filter {
                    app.update_filter();
                    *deferred_filter = false;
                }
                update::update_on_key(app, key_event, height);
            }
        }
    } else {
        update::update_on_key(app, key_event, height);
    }
}

/// Drains queued terminal events so fast typing is coalesced without dropping mouse events.
pub fn drain_queued_events(
    app: &mut App<'_>,
    events: &mut EventHandler,
    width: u16,
    height: u16,
    deferred_filter: &mut bool,
) {
    while !app.should_quit {
        match events.try_next() {
            Some(Event::Key(next_key)) => {
                apply_key_batched(app, next_key, height, deferred_filter);
            }
            Some(Event::Mouse(mouse_event)) => {
                if *deferred_filter {
                    app.update_filter();
                    *deferred_filter = false;
                }
                if app.mouse_capture {
                    update::update_on_mouse(app, mouse_event, width, height);
                }
            }
            Some(Event::Tick) => {
                let _ = app.tick();
            }
            Some(Event::Resize(_, _)) => {}
            None => break,
        }
    }
}

/// Initialize [TUI](`Tui`) and execute non-blocking main event loop.
pub async fn start_terminal(app: &mut App<'_>) -> Result<()> {
    let backend = CrosstermBackend::new(std::io::stderr());
    let terminal = Terminal::new(backend)?;
    let events = EventHandler::new(50);
    let mut tui = Tui::new(terminal, events);
    tui.enter()?;

    // Keep actual terminal mouse capture state synchronized with status bar indicator.
    if app.mouse_capture && tui.enable_mouse_capture().is_err() {
        app.mouse_capture = false;
    }

    let (fetch_tx, mut fetch_rx) = mpsc::unbounded_channel::<FetchEvent>();
    let (write_res_tx, mut write_res_rx) =
        mpsc::unbounded_channel::<(DbWriteOp, Result<(), String>)>();

    let (write_tx, write_done, write_cancel) = if let Some(store) = &app.store {
        app.async_writes = true;
        let (tx, done, cancel) = spawn_db_writer(store.path().to_path_buf(), write_res_tx);
        (Some(tx), Some(done), Some(cancel))
    } else {
        (None, None, None)
    };

    // Draw immediately before kicking off background work so startup is < 50 ms.
    tui.draw(app)?;

    let mut active_refresh: Option<RefreshCancel> = None;
    if !app.offline && app.store.is_some() && !app.urls.is_empty() {
        trigger_background_refresh(app, &fetch_tx, &mut active_refresh);
    }

    let mut dirty = false;
    let mut last_seen_new = 0usize;

    let mut in_flight_writes = 0usize;
    let mut failed_writes: Vec<String> = Vec::new();

    while !app.should_quit {
        if app.toggle_mouse_capture {
            let res = if app.mouse_capture {
                tui.enable_mouse_capture()
            } else {
                tui.disable_mouse_capture()
            };
            if res.is_err() {
                app.mouse_capture = !app.mouse_capture;
            }
            app.toggle_mouse_capture = false;
            dirty = true;
        }

        if app.refresh_requested {
            trigger_background_refresh(app, &fetch_tx, &mut active_refresh);
            dirty = true;
        }

        if let Some(tx) = &write_tx {
            for op in app.pending_db_writes.drain(..) {
                if tx.send(op).is_ok() {
                    in_flight_writes += 1;
                } else {
                    failed_writes.push("background writer channel closed".to_string());
                }
            }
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
                        apply_key_batched(app, key_event, height, &mut deferred_filter);
                        drain_queued_events(app, &mut tui.events, width, height, &mut deferred_filter);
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
                        let commit_err = if summary.commit_errors > 0 {
                            Some(format!(
                                "DB write failed ({} feeds): {}",
                                summary.commit_errors,
                                summary.commit_error_message.as_deref().unwrap_or("locked")
                            ))
                        } else {
                            None
                        };
                        app.refresh_summary = Some(summary);
                        if had_new || app.total_stories == 0 {
                            app.reload_from_store(false);
                        }
                        if commit_err.is_some() {
                            app.last_error = commit_err;
                        }
                        dirty = true;
                    }
                    FetchEvent::Finished(summary) => {
                        app.is_refreshing = false;
                        active_refresh = None;
                        let commit_err = if summary.commit_errors > 0 {
                            Some(format!(
                                "DB write failed ({} feeds): {}",
                                summary.commit_errors,
                                summary.commit_error_message.as_deref().unwrap_or("locked")
                            ))
                        } else if summary.errors > 0 {
                            summary.commit_error_message.clone()
                        } else {
                            None
                        };
                        app.refresh_summary = Some(summary);
                        last_seen_new = 0;
                        app.reload_from_store(false);
                        if commit_err.is_some() {
                            app.last_error = commit_err;
                        }
                        dirty = true;
                    }
                }
            }
            Some((op, res)) = write_res_rx.recv() => {
                in_flight_writes = in_flight_writes.saturating_sub(1);
                if let Err(ref e) = res {
                    failed_writes.push(e.clone());
                }
                app.handle_db_write_result(op, res);
                dirty = true;
            }
        }
    }

    // Restore the terminal FIRST so exit never leaves raw mode stuck while writes finish.
    tui.exit()?;

    // Stop any live background refresh so it releases SQLite and does not stall exit.
    if let Some(cancel) = active_refresh.take() {
        cancel.cancel();
    }

    // Flush any final pending writes and report failures/unfinished saves on exit.
    if let Some(tx) = write_tx {
        for op in app.pending_db_writes.drain(..) {
            if tx.send(op).is_ok() {
                in_flight_writes += 1;
            } else {
                failed_writes.push("background writer channel closed".to_string());
            }
        }
        drop(tx);
    }
    let mut timed_out = false;
    if let Some(done) = write_done {
        if tokio::time::timeout(Duration::from_millis(500), done)
            .await
            .is_err()
        {
            if let Some(cancel) = write_cancel {
                cancel.store(true, Ordering::Relaxed);
            }
            timed_out = true;
        }
    }
    while let Ok((op, res)) = write_res_rx.try_recv() {
        in_flight_writes = in_flight_writes.saturating_sub(1);
        if let Err(ref e) = res {
            failed_writes.push(e.clone());
        }
        app.handle_db_write_result(op, res);
    }
    if timed_out || in_flight_writes > 0 || !failed_writes.is_empty() {
        let detail = if !failed_writes.is_empty() {
            failed_writes.join("; ")
        } else {
            format!("{in_flight_writes} pending write(s) did not finish before exit")
        };
        return Err(anyhow::anyhow!("Failed to save read state: {detail}"));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};

    #[test]
    fn drain_queued_events_does_not_drop_mouse_events() {
        let mut app = App::new(
            vec!["A".into(), "B".into()],
            vec!["d1".into(), "d2".into()],
            vec!["l1".into(), "l2".into()],
            vec![None, None],
            vec![0, 0],
            vec!["Feed".into()],
            AppConfig::default(),
        );
        let (tx, rx) = mpsc::unbounded_channel();
        // Queue a ScrollDown over the middle (Items) pane at (40, 10) inside 120x40.
        tx.send(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 40,
            row: 10,
            modifiers: KeyModifiers::NONE,
        }))
        .unwrap();
        let mut events = EventHandler::from_receiver(rx);
        let mut deferred = false;
        drain_queued_events(&mut app, &mut events, 120, 40, &mut deferred);
        assert_eq!(app.index, 1, "queued mouse scroll event must be processed");
    }

    #[tokio::test]
    async fn db_writer_stops_draining_on_cancel_under_lock() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("writer_cancel.db");
        let mut store = Store::open(&db).unwrap();
        let fid = store
            .ensure_feeds(&["http://example.com/rss".to_string()])
            .unwrap()[0]
            .id;
        store
            .apply_feed_updates(&[crate::store::FeedUpdate {
                feed_id: fid,
                title: Some("F".into()),
                etag: None,
                last_modified: None,
                replace_validators: true,
                generation: None,
                error: None,
                stories: vec![crate::parser::ParsedStory {
                    guid: "1".into(),
                    title: "S1".into(),
                    link: String::new(),
                    body: "b".into(),
                    published_at: 1,
                }],
            }])
            .unwrap();
        let sid = store.query_stories_window(Some(fid), "", 0, 1).unwrap()[0].id;
        drop(store);

        let locker = rusqlite::Connection::open(&db).unwrap();
        locker.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let (res_tx, mut res_rx) = mpsc::unbounded_channel();
        let (tx, done, cancel) = spawn_db_writer(db.clone(), res_tx);
        for i in 0..10 {
            tx.send(DbWriteOp::SetStoryRead {
                seq: i as u64,
                story_id: sid,
                is_read: i % 2 == 0,
                feed_id: fid,
            })
            .unwrap();
        }
        drop(tx);
        assert!(
            tokio::time::timeout(Duration::from_millis(500), done)
                .await
                .is_err(),
            "writer should still be blocked under write lock"
        );
        cancel.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let mut count = 0usize;
        while res_rx.try_recv().is_ok() {
            count += 1;
        }
        let _ = locker.execute_batch("ROLLBACK;");
        assert!(
            count <= 2,
            "canceled writer must stop draining remaining queued ops (saw {count})"
        );
    }
}
