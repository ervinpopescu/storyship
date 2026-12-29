use ratatui::{
    prelude::{Alignment, Constraint, Direction, Frame, Layout, Line, Rect, Span},
    style::{Color, Modifier, Style},
    widgets::{
        block::Title, Block, BorderType, Borders, Clear, List, ListItem, ListState, Padding,
        Paragraph, Wrap,
    },
};
use std::str::FromStr;

use crate::app::{ActivePane, App};

fn parse_color(color_str: &str) -> Color {
    Color::from_str(color_str).unwrap_or(Color::White)
}

fn highlight_query<'a>(text: &str, query: &str, base_style: Style) -> Vec<Span<'a>> {
    if query.is_empty() {
        return vec![Span::styled(text.to_string(), base_style)];
    }

    let mut lower = String::with_capacity(text.len());
    let mut byte_map = Vec::with_capacity(text.len() + 1);
    for (orig_idx, ch) in text.char_indices() {
        for lc in ch.to_lowercase() {
            lower.push(lc);
            while byte_map.len() < lower.len() {
                byte_map.push(orig_idx);
            }
        }
    }
    byte_map.push(text.len());

    let mut spans = Vec::new();
    let mut last_lower = 0;
    let mut last_orig = 0;
    while let Some(pos) = lower[last_lower..].find(query) {
        let start = last_lower + pos;
        let end = start + query.len();
        if byte_map[start] < last_orig && byte_map[end] <= last_orig {
            last_lower = end;
            continue;
        }
        let orig_start = byte_map[start].max(last_orig);
        let mut orig_end = byte_map[end].max(orig_start);
        if orig_end == orig_start {
            if let Some(ch) = text[orig_start..].chars().next() {
                orig_end = orig_start + ch.len_utf8();
            }
        }

        if orig_start > last_orig {
            spans.push(Span::styled(
                text[last_orig..orig_start].to_string(),
                base_style,
            ));
        }
        if orig_end > orig_start {
            spans.push(Span::styled(
                text[orig_start..orig_end].to_string(),
                base_style.fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
        }
        last_lower = end;
        last_orig = orig_end;
    }

    if last_orig < text.len() {
        spans.push(Span::styled(text[last_orig..].to_string(), base_style));
    }
    spans
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

fn clamp_scroll(selected: usize, current_offset: usize, viewport: usize, total: usize) -> usize {
    if viewport == 0 || total == 0 {
        return 0;
    }
    let mut off = current_offset.min(total.saturating_sub(1));
    if selected < off {
        off = selected;
    } else if selected >= off + viewport {
        off = selected + 1 - viewport;
    }
    off
}

fn wrapped_row_count(lines: &[Line<'_>], width: u16) -> usize {
    let w = width.max(1) as usize;
    lines
        .iter()
        .map(|line| {
            let mut rows = 1usize;
            let mut col = 0usize;
            for word in line.to_string().split_whitespace() {
                let ww = Span::raw(word).width();
                let add = if col == 0 { ww } else { ww + 1 };
                if col > 0 && col + add > w {
                    rows += 1;
                    col = ww;
                } else {
                    col += add;
                }
                if col > w {
                    rows += (col - 1) / w;
                    col = (col - 1) % w + 1;
                }
            }
            rows
        })
        .sum()
}

fn bounded_detail_lines(
    lines: &[Line<'static>],
    query: &str,
    scroll_offset: u16,
    inner_height: u16,
) -> Vec<Line<'static>> {
    // Each logical line yields at least one wrapped row, so this slice always covers the viewport.
    let take_n = (scroll_offset as usize)
        .saturating_add(inner_height.max(1) as usize)
        .saturating_add(2);
    lines
        .iter()
        .take(take_n)
        .map(|line| {
            if query.is_empty() {
                line.clone()
            } else {
                let mut spans = Vec::new();
                for span in &line.spans {
                    spans.extend(highlight_query(span.content.as_ref(), query, span.style));
                }
                Line::from(spans)
            }
        })
        .collect()
}

/// Renders the 3-pane UI, slicing Feeds, Items, and Detail lines to visible viewport rows.
pub fn render(app: &mut App, frame: &mut Frame<'_>) {
    let mut highlight_color = parse_color(&app.config.theme.highlight_color);
    let mut border_color = parse_color(&app.config.theme.border_color);
    let mut title_color = parse_color(&app.config.theme.title_color);
    let mut selected_color = parse_color(&app.config.theme.selected_color);

    if app.config.theme.high_contrast {
        highlight_color = Color::Yellow;
        border_color = Color::White;
        title_color = Color::White;
        selected_color = Color::Cyan;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Title
            Constraint::Min(0),    // Content (3 panes)
            Constraint::Length(1), // Status Bar
        ])
        .split(frame.size());

    let (title_chunk, content_chunk, status_chunk) = (chunks[0], chunks[1], chunks[2]);

    // Title Bar
    let title_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(title_color));

    let title_para = Paragraph::new(" Storyship ")
        .block(title_block)
        .style(Style::default().add_modifier(Modifier::BOLD))
        .alignment(Alignment::Center);
    frame.render_widget(title_para, title_chunk);

    // 3-Pane Content Split: Feeds (Left), Items + Search (Middle), Detail (Right)
    let content_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(app.feeds_width_percentage),
            Constraint::Percentage(app.items_width_percentage),
            Constraint::Percentage(
                100u16.saturating_sub(app.feeds_width_percentage + app.items_width_percentage),
            ),
        ])
        .split(content_chunk);

    let (feeds_chunk, items_container_chunk, detail_chunk) =
        (content_chunks[0], content_chunks[1], content_chunks[2]);

    // Feeds List (windowed to visible viewport rows)
    let total_feed_rows = app.feed_count() + 1;
    let feed_vh = feeds_chunk.height.saturating_sub(2) as usize;
    app.feed_scroll_offset = clamp_scroll(
        app.selected_feed,
        app.feed_scroll_offset,
        feed_vh,
        total_feed_rows,
    );
    let feed_start = app.feed_scroll_offset;
    let feed_end = (feed_start + feed_vh.max(1)).min(total_feed_rows);

    let mut feed_items = Vec::with_capacity(feed_end.saturating_sub(feed_start));
    for row_idx in feed_start..feed_end {
        if row_idx == 0 {
            let label = if app.store.is_some() {
                let total_unread: usize = app.feeds.iter().map(|f| f.unread_count).sum();
                format!(" All Feeds ({total_unread}) ")
            } else {
                " All Feeds ".to_string()
            };
            feed_items.push(ListItem::new(label).style(Style::default().fg(Color::White)));
        } else if app.store.is_some() {
            if let Some(f) = app.feeds.get(row_idx - 1) {
                let err_mark = if f.last_error.is_some() { " [!]" } else { "" };
                let label = format!(" {} ({}){} ", f.title, f.unread_count, err_mark);
                let style = if f.unread_count > 0 {
                    Style::default().fg(Color::White)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                feed_items.push(ListItem::new(label).style(style));
            }
        } else if let Some(title) = app.feed_titles.get(row_idx - 1) {
            feed_items.push(
                ListItem::new(format!(" {} ", title)).style(Style::default().fg(Color::White)),
            );
        }
    }

    let feeds_block = Block::default()
        .title(format!(" Feeds ({}) ", app.feed_count()))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(
            Style::default().fg(if app.active_pane == ActivePane::Feeds {
                highlight_color
            } else {
                border_color
            }),
        );

    let feeds_list = List::new(feed_items)
        .block(feeds_block)
        .highlight_style(
            Style::default()
                .bg(selected_color)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("> ");

    let mut feed_state = ListState::default();
    if app.selected_feed >= feed_start && app.selected_feed < feed_end {
        feed_state.select(Some(app.selected_feed - feed_start));
    }
    frame.render_stateful_widget(feeds_list, feeds_chunk, &mut feed_state);

    // Middle Column: Search Bar (Top) + Items List (Bottom)
    let middle_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Search
            Constraint::Min(0),    // Items
        ])
        .split(items_container_chunk);

    let (search_chunk, items_chunk) = (middle_chunks[0], middle_chunks[1]);

    // Search Bar
    let input_label = if app.input_mode {
        " [EDIT] "
    } else {
        " [VIEW] "
    };
    let input_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if app.input_mode {
            highlight_color
        } else {
            border_color
        }))
        .title(format!(" Search{} ", input_label));

    let input = Paragraph::new(app.input_string.as_str())
        .style(if app.input_mode {
            Style::default().fg(highlight_color)
        } else {
            Style::default().fg(Color::DarkGray)
        })
        .block(input_block);
    frame.render_widget(input, search_chunk);

    // Items List (windowed to ONLY visible viewport rows -> O(viewport_height) per draw)
    let total_items = app.visible_story_count();
    let items_vh = items_chunk.height.saturating_sub(2) as usize;
    app.item_scroll_offset = clamp_scroll(app.index, app.item_scroll_offset, items_vh, total_items);
    let item_start = app.item_scroll_offset;
    let item_end = (item_start + items_vh.max(1)).min(total_items);

    if app.store.is_some() {
        app.ensure_viewport_loaded(item_start, items_vh.max(1));
    }

    let query = app.input_string.to_lowercase();
    let mut list_items = Vec::with_capacity(item_end.saturating_sub(item_start));

    if app.store.is_some() {
        for abs_idx in item_start..item_end {
            if let Some(local_idx) = abs_idx.checked_sub(app.window_offset) {
                if let Some(story) = app.window_stories.get(local_idx) {
                    let base_style = if story.is_read {
                        Style::default().fg(Color::DarkGray)
                    } else {
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD)
                    };
                    let prefix = if story.is_read { "  " } else { "* " };
                    let mut spans = Vec::with_capacity(4);
                    spans.push(Span::styled(prefix, base_style));
                    spans.extend(highlight_query(&story.title, &query, base_style));
                    list_items.push(ListItem::new(Line::from(spans)));
                }
            }
        }
    } else {
        for abs_idx in item_start..item_end {
            if let Some(&real_idx) = app.filtered_indices.get(abs_idx) {
                let title = &app.items[real_idx].0;
                let spans = highlight_query(title, &query, Style::default());
                list_items.push(
                    ListItem::new(Line::from(spans)).style(Style::default().fg(Color::White)),
                );
            }
        }
    }

    let list_block = Block::default()
        .title(format!(" Items ({total_items}) "))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(
            Style::default().fg(if app.active_pane == ActivePane::Items {
                highlight_color
            } else {
                border_color
            }),
        );

    let list = List::new(list_items)
        .block(list_block)
        .highlight_style(
            Style::default()
                .bg(selected_color)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol(">> ");

    let mut list_state = ListState::default();
    if total_items > 0 && app.index >= item_start && app.index < item_end {
        list_state.select(Some(app.index - item_start));
    }
    frame.render_stateful_widget(list, items_chunk, &mut list_state);

    let refresh_error = app
        .refresh_summary
        .as_ref()
        .filter(|summary| !app.is_refreshing || summary.commit_errors > 0)
        .and_then(|summary| summary.failure_message());
    let last_error = app.last_error.as_deref().or(refresh_error.as_deref());

    // Detail View
    if total_items == 0 {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::uniform(1))
            .border_style(Style::default().fg(border_color));
        let empty_msg = if let Some(err) = last_error {
            format!("Error: {err}")
        } else if app.is_refreshing {
            "Fetching feeds in background...".to_string()
        } else {
            "No results found.".to_string()
        };
        let text = Paragraph::new(empty_msg)
            .block(block)
            .style(Style::default().fg(if last_error.is_some() {
                Color::Red
            } else if app.is_refreshing {
                highlight_color
            } else {
                Color::Red
            }))
            .alignment(Alignment::Center);
        frame.render_widget(text, detail_chunk);
    } else if app.store.is_some() {
        if let Some(story) = app.current_story_summary() {
            let description_block = Block::default()
                .title(Title::from(format!(" {} ", story.title)).alignment(Alignment::Left))
                .title(
                    Title::from(format!(" Item {} of {} ", app.index + 1, total_items))
                        .alignment(Alignment::Right),
                )
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(border_color))
                .padding(Padding::uniform(1));

            let inner_w = detail_chunk.width.saturating_sub(4).max(1);
            let inner_h = detail_chunk.height.saturating_sub(4);
            let rendered_lines =
                bounded_detail_lines(&app.cached_body_lines, &query, app.scroll_offset, inner_h);
            let max_scroll = wrapped_row_count(&rendered_lines, inner_w)
                .saturating_sub(1)
                .min(u16::MAX as usize) as u16;
            app.scroll_offset = app.scroll_offset.min(max_scroll);

            let description = Paragraph::new(rendered_lines)
                .block(description_block)
                .style(Style::default().fg(Color::White))
                .alignment(Alignment::Left)
                .wrap(Wrap { trim: true })
                .scroll((app.scroll_offset, 0));

            frame.render_widget(description, detail_chunk);
        }
    } else if let Some(&real_index) = app.filtered_indices.get(app.index) {
        let (title, description_lines, _, _) = &app.items[real_index];

        let description_block = Block::default()
            .title(Title::from(format!(" {} ", title)).alignment(Alignment::Left))
            .title(
                Title::from(format!(" Item {} of {} ", app.index + 1, total_items))
                    .alignment(Alignment::Right),
            )
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_color))
            .padding(Padding::uniform(1));

        let mut highlighted_description = Vec::new();
        for line in description_lines {
            let mut spans = Vec::new();
            for span in &line.spans {
                spans.extend(highlight_query(span.content.as_ref(), &query, span.style));
            }
            highlighted_description.push(Line::from(spans));
        }

        let inner_w = detail_chunk.width.saturating_sub(4).max(1);
        let max_scroll = wrapped_row_count(&highlighted_description, inner_w)
            .saturating_sub(1)
            .min(u16::MAX as usize) as u16;
        app.scroll_offset = app.scroll_offset.min(max_scroll);

        let description = Paragraph::new(highlighted_description)
            .block(description_block)
            .wrap(Wrap { trim: false })
            .style(Style::default().fg(Color::White))
            .alignment(Alignment::Left)
            .scroll((app.scroll_offset, 0));

        frame.render_widget(description, detail_chunk);
    }

    // Status Bar
    let scroll_speed_info = if app.auto_scroll {
        format!(" (Speed: {})", 101 - app.auto_scroll_delay)
    } else {
        String::new()
    };

    let mouse_info = if app.mouse_capture {
        " (Mouse: ON)"
    } else {
        " (Mouse: OFF)"
    };

    let refresh_info = if app.is_refreshing {
        if let Some(s) = &app.refresh_summary {
            format!(
                " [Refreshing {}/{} (+{} new, {} err, {} db err)] ",
                s.completed, s.total, s.new_stories, s.errors, s.commit_errors
            )
        } else {
            " [Refreshing...] ".to_string()
        }
    } else {
        String::new()
    };

    let help_text = if let Some(err) = last_error {
        format!(" [ERR: {err}]  [r] Refresh  [q] Quit ")
    } else if app.input_mode {
        " [Enter] Search  [Esc] Back ".to_string()
    } else {
        format!(
            "{} [j/k] Nav  [Space] Read  [A] Mark All  [u/d] Scroll  [s] Auto{}  [m] Mouse{}  [/] Search  [r] Refresh  [?] Help  [q] Quit ",
            refresh_info, scroll_speed_info, mouse_info
        )
    };
    let status_bar = Paragraph::new(help_text).style(if last_error.is_some() {
        Style::default()
            .bg(Color::Red)
            .fg(Color::White)
            .add_modifier(Modifier::BOLD)
    } else if app.is_refreshing {
        Style::default()
            .bg(highlight_color)
            .fg(Color::Black)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().bg(Color::DarkGray).fg(Color::White)
    });
    frame.render_widget(status_bar, status_chunk);

    // Help Popup
    if app.show_help {
        let area = centered_rect(60, 60, frame.size());
        frame.render_widget(Clear, area);

        let help_block = Block::default()
            .title(" Help ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(highlight_color))
            .padding(Padding::uniform(1));

        let help_text = vec![
            Line::from(vec![Span::styled(
                "Navigation:",
                Style::default().add_modifier(Modifier::BOLD),
            )]),
            Line::from("  j, k, Up, Down  : Navigate list"),
            Line::from("  Left, Right     : Switch focus (Feeds / Items)"),
            Line::from("  u, d            : Scroll details"),
            Line::from("  s               : Toggle automatic scrolling"),
            Line::from("  +, -            : Increase/Decrease scroll speed"),
            Line::from("  Ctrl-u, Ctrl-d  : Page scroll details"),
            Line::from("  Home, End       : Go to first/last item"),
            Line::from(""),
            Line::from(vec![Span::styled(
                "Actions:",
                Style::default().add_modifier(Modifier::BOLD),
            )]),
            Line::from("  Space           : Toggle read/unread"),
            Line::from("  A               : Mark current feed (or all) read"),
            Line::from("  /               : Search mode"),
            Line::from("  y               : Copy details to clipboard"),
            Line::from("  m               : Toggle mouse capture"),
            Line::from("  r               : Refresh feeds in background"),
            Line::from("  o, Enter        : Open link in browser (marks read)"),
            Line::from("  ?               : Toggle help"),
            Line::from("  q, Ctrl-c       : Quit"),
        ];

        let help_para = Paragraph::new(help_text)
            .block(help_block)
            .wrap(Wrap { trim: true });
        frame.render_widget(help_para, area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finished_refresh_failure_is_visible_with_cached_stories() {
        let mut app = App::new(
            vec!["Cached story".into()],
            vec!["Body".into()],
            vec![String::new()],
            vec![None],
            vec![0],
            vec!["Feed".into()],
            crate::config::AppConfig::default(),
        );
        app.refresh_summary = Some(crate::fetcher::FetchSummary {
            total: 1,
            completed: 1,
            errors: 1,
            ..Default::default()
        });

        let backend = ratatui::backend::TestBackend::new(120, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(&mut app, frame)).unwrap();

        let buffer = terminal.backend().buffer();
        let status: String = (0..120).map(|x| buffer.get(x, 23).symbol()).collect();
        assert!(status.contains("Refresh failed (1 fetch error(s), 0 commit error(s))"));
    }

    #[test]
    fn test_highlight_query_unicode_safe() {
        let base = Style::default();
        let spans = highlight_query("İstanbul ẞ Rust", "i", base);
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "İstanbul ẞ Rust");
        assert!(spans.iter().any(|s| s.style.fg == Some(Color::Red)));

        let spans_sharp = highlight_query("Groẞe Straße", "ß", base);
        let joined_sharp: String = spans_sharp.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined_sharp, "Groẞe Straße");
        assert_eq!(
            spans_sharp
                .iter()
                .filter(|s| s.style.fg == Some(Color::Red))
                .count(),
            2
        );

        let spans_multi = highlight_query("İİa", "i", base);
        let joined_multi: String = spans_multi.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined_multi, "İİa");
        assert_eq!(
            spans_multi
                .iter()
                .filter(|s| s.style.fg == Some(Color::Red))
                .count(),
            2
        );
    }

    #[test]
    fn bounded_detail_lines_bounds_huge_article() {
        let lines: Vec<Line<'static>> = (0..5_000)
            .map(|i| Line::from(format!("Line {i:04} content")))
            .collect();
        let slice = bounded_detail_lines(&lines, "", 100, 30);
        assert_eq!(slice.len(), 132);
        assert_eq!(slice[100].to_string(), "Line 0100 content");
    }

    #[test]
    fn scroll_offset_clamps_to_last_wrapped_row() {
        let one_line = vec![Line::from("short")];
        assert_eq!(wrapped_row_count(&one_line, 40).saturating_sub(1), 0);
        let wrapped = vec![Line::from("hello world again")];
        assert_eq!(wrapped_row_count(&wrapped, 11), 2);
        assert_eq!(wrapped_row_count(&[], 40).saturating_sub(1), 0);
    }
}
