use crate::app::{ActivePane, App, DraggingBorder};
use arboard::Clipboard;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::prelude::{Constraint, Direction, Layout, Rect};

/// Update program on key input events
pub fn update_on_key(app: &mut App, key_event: KeyEvent, _height: u16) {
    if app.show_help {
        app.show_help = false;
        return;
    }

    if app.input_mode {
        match key_event.code {
            KeyCode::Enter | KeyCode::Esc => {
                app.input_mode = false;
            }
            KeyCode::Char(c) => {
                app.enter_char(c);
            }
            KeyCode::Backspace => {
                app.delete_char();
            }
            _ => {}
        }
        return;
    }

    match key_event.code {
        KeyCode::Char('?') => {
            app.show_help = !app.show_help;
        }
        KeyCode::Char('r') => {
            app.refresh_requested = true;
        }
        KeyCode::Char(' ') => {
            app.toggle_current_read();
        }
        KeyCode::Char('A') => {
            app.mark_active_feed_read();
        }
        KeyCode::Char('/') => {
            app.input_mode = true;
        }
        KeyCode::Char('s') => {
            app.auto_scroll = !app.auto_scroll;
            app.auto_scroll_tick_counter = 0;
        }
        KeyCode::Char('m') => {
            app.mouse_capture = !app.mouse_capture;
            app.toggle_mouse_capture = true;
        }
        KeyCode::Char('+') | KeyCode::Char('=') => {
            app.auto_scroll_delay = app.auto_scroll_delay.saturating_sub(1).max(1);
        }
        KeyCode::Char('-') | KeyCode::Char('_') => {
            app.auto_scroll_delay = app.auto_scroll_delay.saturating_add(1).min(100);
        }
        KeyCode::Char('y') => {
            if let Some(content) = app.current_story_clipboard_text() {
                if let Ok(mut clipboard) = Clipboard::new() {
                    let _ = clipboard.set_text(content);
                }
            }
        }
        KeyCode::Esc => {
            app.auto_scroll = false;
            if !app.input_string.is_empty() {
                app.input_string.clear();
                app.update_filter();
            } else {
                app.quit();
            }
        }
        KeyCode::Char('q') => app.quit(),
        KeyCode::Char('c') | KeyCode::Char('C') => {
            if key_event.modifiers == KeyModifiers::CONTROL {
                app.quit()
            }
        }
        KeyCode::Enter | KeyCode::Char('o') => {
            app.open_link();
        }
        KeyCode::Char('d') if key_event.modifiers.contains(KeyModifiers::CONTROL) => {
            app.auto_scroll = false;
            app.scroll_offset = app.scroll_offset.saturating_add(10);
        }
        KeyCode::Char('u') if key_event.modifiers.contains(KeyModifiers::CONTROL) => {
            app.auto_scroll = false;
            app.scroll_offset = app.scroll_offset.saturating_sub(10);
        }
        KeyCode::Char('j') | KeyCode::Down => {
            app.auto_scroll = false;
            match app.active_pane {
                ActivePane::Feeds => {
                    let total_feeds = app.feed_count() + 1;
                    app.selected_feed = (app.selected_feed + 1) % total_feeds;
                    app.feed_list_state.select(Some(app.selected_feed));
                    app.update_filter();
                }
                ActivePane::Items => app.increment_index(),
            }
        }
        KeyCode::Char('k') | KeyCode::Up => {
            app.auto_scroll = false;
            match app.active_pane {
                ActivePane::Feeds => {
                    let total_feeds = app.feed_count() + 1;
                    if app.selected_feed == 0 {
                        app.selected_feed = total_feeds - 1;
                    } else {
                        app.selected_feed -= 1;
                    }
                    app.feed_list_state.select(Some(app.selected_feed));
                    app.update_filter();
                }
                ActivePane::Items => app.decrement_index(),
            }
        }
        KeyCode::Left => {
            app.active_pane = ActivePane::Feeds;
        }
        KeyCode::Right => {
            app.active_pane = ActivePane::Items;
        }
        KeyCode::Char('h') => {
            if app.active_pane == ActivePane::Feeds {
                app.feeds_width_percentage = app.feeds_width_percentage.saturating_sub(1).max(5);
            } else {
                app.items_width_percentage = app.items_width_percentage.saturating_sub(1).max(5);
            }
        }
        KeyCode::Char('l') => {
            if app.active_pane == ActivePane::Feeds {
                app.feeds_width_percentage = (app.feeds_width_percentage + 1).min(40);
            } else {
                app.items_width_percentage = (app.items_width_percentage + 1).min(60);
            }
        }
        KeyCode::Char('d') => {
            app.auto_scroll = false;
            app.scroll_offset = app.scroll_offset.saturating_add(1);
        }
        KeyCode::Char('u') => {
            app.auto_scroll = false;
            app.scroll_offset = app.scroll_offset.saturating_sub(1);
        }
        KeyCode::Home | KeyCode::Char('g') => {
            app.auto_scroll = false;
            match app.active_pane {
                ActivePane::Feeds => {
                    app.selected_feed = 0;
                    app.feed_list_state.select(Some(0));
                    app.update_filter();
                }
                ActivePane::Items => app.select_index(0),
            }
        }
        KeyCode::End | KeyCode::Char('G') => {
            app.auto_scroll = false;
            match app.active_pane {
                ActivePane::Feeds => {
                    app.selected_feed = app.feed_count();
                    app.feed_list_state.select(Some(app.selected_feed));
                    app.update_filter();
                }
                ActivePane::Items => {
                    let count = app.visible_story_count();
                    if count > 0 {
                        app.select_index(count - 1);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Update program on mouse input events
pub fn update_on_mouse(app: &mut App, mouse_event: MouseEvent, width: u16, height: u16) {
    if app.show_help {
        if let MouseEventKind::Down(_) = mouse_event.kind {
            app.show_help = false;
        }
        return;
    }

    match mouse_event.kind {
        MouseEventKind::ScrollDown => {
            app.auto_scroll = false;
            let size = Rect::new(0, 0, width, height);
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(3),
                    Constraint::Min(0),
                    Constraint::Length(1),
                ])
                .split(size);
            let content_chunks =
                Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([
                        Constraint::Percentage(app.feeds_width_percentage),
                        Constraint::Percentage(app.items_width_percentage),
                        Constraint::Percentage(100u16.saturating_sub(
                            app.feeds_width_percentage + app.items_width_percentage,
                        )),
                    ])
                    .split(chunks[1]);

            if mouse_event.column < content_chunks[0].right() {
                let total_feeds = app.feed_count() + 1;
                app.selected_feed = (app.selected_feed + 1) % total_feeds;
                app.feed_list_state.select(Some(app.selected_feed));
                app.update_filter();
            } else if mouse_event.column < content_chunks[1].right() {
                app.increment_index();
            } else {
                app.scroll_offset = app.scroll_offset.saturating_add(3);
            }
        }
        MouseEventKind::ScrollUp => {
            app.auto_scroll = false;
            let size = Rect::new(0, 0, width, height);
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(3),
                    Constraint::Min(0),
                    Constraint::Length(1),
                ])
                .split(size);
            let content_chunks =
                Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([
                        Constraint::Percentage(app.feeds_width_percentage),
                        Constraint::Percentage(app.items_width_percentage),
                        Constraint::Percentage(100u16.saturating_sub(
                            app.feeds_width_percentage + app.items_width_percentage,
                        )),
                    ])
                    .split(chunks[1]);

            if mouse_event.column < content_chunks[0].right() {
                let total_feeds = app.feed_count() + 1;
                if app.selected_feed == 0 {
                    app.selected_feed = total_feeds - 1;
                } else {
                    app.selected_feed -= 1;
                }
                app.feed_list_state.select(Some(app.selected_feed));
                app.update_filter();
            } else if mouse_event.column < content_chunks[1].right() {
                app.decrement_index();
            } else {
                app.scroll_offset = app.scroll_offset.saturating_sub(3);
            }
        }
        MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
            app.auto_scroll = false;
            let size = Rect::new(0, 0, width, height);
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(3),
                    Constraint::Min(0),
                    Constraint::Length(1),
                ])
                .split(size);

            let content_chunks =
                Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([
                        Constraint::Percentage(app.feeds_width_percentage),
                        Constraint::Percentage(app.items_width_percentage),
                        Constraint::Percentage(100u16.saturating_sub(
                            app.feeds_width_percentage + app.items_width_percentage,
                        )),
                    ])
                    .split(chunks[1]);

            let feeds_chunk = content_chunks[0];
            let middle_container_chunk = content_chunks[1];

            let border1_x = feeds_chunk.right();
            let border2_x = middle_container_chunk.right();

            if mouse_event.column >= border1_x.saturating_sub(1)
                && mouse_event.column <= border1_x.saturating_add(1)
            {
                app.dragging_border = Some(DraggingBorder::FeedsItems);
                return;
            }
            if mouse_event.column >= border2_x.saturating_sub(1)
                && mouse_event.column <= border2_x.saturating_add(1)
            {
                app.dragging_border = Some(DraggingBorder::ItemsDetail);
                return;
            }

            let middle_chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(3), Constraint::Min(0)])
                .split(middle_container_chunk);

            let search_chunk = middle_chunks[0];
            let items_chunk = middle_chunks[1];

            if mouse_event.column >= feeds_chunk.left()
                && mouse_event.column < feeds_chunk.right()
                && mouse_event.row >= feeds_chunk.top()
                && mouse_event.row < feeds_chunk.bottom()
            {
                app.active_pane = ActivePane::Feeds;
                let list_top = feeds_chunk.top() + 1;
                if mouse_event.row >= list_top
                    && mouse_event.row < feeds_chunk.bottom().saturating_sub(1)
                {
                    let clicked_row =
                        app.feed_scroll_offset + (mouse_event.row - list_top) as usize;
                    if clicked_row < app.feed_count() + 1 {
                        app.selected_feed = clicked_row;
                        app.feed_list_state.select(Some(app.selected_feed));
                        app.update_filter();
                    }
                }
                return;
            }

            if mouse_event.column >= search_chunk.left()
                && mouse_event.column < search_chunk.right()
                && mouse_event.row >= search_chunk.top()
                && mouse_event.row < search_chunk.bottom()
            {
                app.input_mode = true;
                return;
            }

            if mouse_event.column >= items_chunk.left()
                && mouse_event.column < items_chunk.right()
                && mouse_event.row >= items_chunk.top()
                && mouse_event.row < items_chunk.bottom()
            {
                app.active_pane = ActivePane::Items;
                let list_top = items_chunk.top() + 1;
                if mouse_event.row >= list_top
                    && mouse_event.row < items_chunk.bottom().saturating_sub(1)
                {
                    let clicked_row =
                        app.item_scroll_offset + (mouse_event.row - list_top) as usize;
                    if clicked_row < app.visible_story_count() {
                        app.select_index(clicked_row);
                    }
                }
            }
        }
        MouseEventKind::Drag(crossterm::event::MouseButton::Left) => {
            if let Some(border) = app.dragging_border {
                let new_percentage = ((mouse_event.column as f32 / width as f32) * 100.0) as u16;
                match border {
                    DraggingBorder::FeedsItems => {
                        app.feeds_width_percentage = new_percentage.clamp(5, 40);
                    }
                    DraggingBorder::ItemsDetail => {
                        app.items_width_percentage = new_percentage
                            .saturating_sub(app.feeds_width_percentage)
                            .clamp(5, 60);
                    }
                }
            }
        }
        MouseEventKind::Up(crossterm::event::MouseButton::Left) => {
            app.dragging_border = None;
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;

    #[test]
    fn test_feed_navigation_uses_feed_titles_count() {
        let mut app = App::new(
            vec!["Item 1".into()],
            vec!["Desc 1".into()],
            vec!["Link 1".into()],
            vec![None],
            vec![0],
            vec!["Local Feed".into()],
            AppConfig::default(),
        );
        app.active_pane = ActivePane::Feeds;
        update_on_key(&mut app, KeyEvent::from(KeyCode::Char('j')), 24);
        assert_eq!(app.selected_feed, 1);
        update_on_key(&mut app, KeyEvent::from(KeyCode::Char('k')), 24);
        assert_eq!(app.selected_feed, 0);
    }
}
