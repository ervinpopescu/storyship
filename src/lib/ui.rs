use ratatui::{
    prelude::{Alignment, Constraint, Direction, Frame, Layout, Rect, Line, Span},
    style::{Color, Style, Modifier},
    widgets::{block::Title, Block, BorderType, Borders, Clear, List, ListItem, Padding, Paragraph, Wrap},
};
use std::str::FromStr;

use crate::app::{App, ActivePane};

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
            spans.push(Span::styled(text[last_orig..orig_start].to_string(), base_style));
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

/// select title and description from global [`App`] struct based on current [`index`] and `render` them
///
/// [`App`]: crate::app::App
/// [`index`]: crate::app::App#structfield.index
pub fn render(app: &App, frame: &mut Frame<'_>) {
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

    let (title_chunk, content_chunk, status_chunk) = 
        (chunks[0], chunks[1], chunks[2]);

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
            Constraint::Percentage(app.feeds_width_percentage), // Feeds
            Constraint::Percentage(app.items_width_percentage), // Items + Search
            Constraint::Percentage(100 - app.feeds_width_percentage - app.items_width_percentage), // Detail
        ])
        .split(content_chunk);
    
    let (feeds_chunk, items_container_chunk, detail_chunk) = 
        (content_chunks[0], content_chunks[1], content_chunks[2]);

    // Feeds List
    let mut feed_items = vec![ListItem::new(" All Feeds ").style(Style::default().fg(Color::White))];
    for title in &app.feed_titles {
        feed_items.push(ListItem::new(format!(" {} ", title)).style(Style::default().fg(Color::White)));
    }

    let feeds_block = Block::default()
        .title(" Feeds ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if app.active_pane == ActivePane::Feeds { highlight_color } else { border_color }));

    let feeds_list = List::new(feed_items)
        .block(feeds_block)
        .highlight_style(Style::default().bg(selected_color).fg(Color::Black).add_modifier(Modifier::BOLD))
        .highlight_symbol("> ");
    
    let mut feed_list_state = app.feed_list_state.clone();
    frame.render_stateful_widget(feeds_list, feeds_chunk, &mut feed_list_state);

    // Middle Column: Search Bar (Top) + Items List (Bottom)
    let middle_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Search
            Constraint::Min(0),    // Items
        ])
        .split(items_container_chunk);
    
    let (search_chunk, items_chunk) = (middle_chunks[0], middle_chunks[1]);

    // Search Bar (now in the middle column)
    let input_label = if app.input_mode { " [EDIT] " } else { " [VIEW] " };
    let input_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if app.input_mode { highlight_color } else { border_color }))
        .title(format!(" Search{} ", input_label));
    
    let input = Paragraph::new(app.input_string.clone())
        .style(match app.input_mode {
            true => Style::default().fg(highlight_color),
            false => Style::default().fg(Color::DarkGray),
        })
        .block(input_block);
    frame.render_widget(input, search_chunk);

    // Items List (Search Results)
    let query = app.input_string.to_lowercase();
    let list_items: Vec<ListItem> = app.filtered_indices.iter()
        .map(|&i| {
            let title = &app.items[i].0;
            let spans = highlight_query(title, &query, Style::default());

            ListItem::new(Line::from(spans))
                .style(Style::default().fg(Color::White))
        })
        .collect();

    let list_block = Block::default()
        .title(" Items ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if app.active_pane == ActivePane::Items { highlight_color } else { border_color }));

    let list = List::new(list_items)
        .block(list_block)
        .highlight_style(Style::default().bg(selected_color).fg(Color::Black).add_modifier(Modifier::BOLD))
        .highlight_symbol(">> ");
    
    let mut list_state = app.list_state.clone();
    frame.render_stateful_widget(list, items_chunk, &mut list_state);

    // Detail View
    if app.filtered_indices.is_empty() {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::uniform(1))
            .border_style(Style::default().fg(border_color));
        let text = Paragraph::new("No results found.")
            .block(block)
            .style(Style::default().fg(Color::Red))
            .alignment(Alignment::Center);
        frame.render_widget(text, detail_chunk);
    } else {
        if let Some(&real_index) = app.filtered_indices.get(app.index) {
             let (title, description_lines, _, _) = &app.items[real_index];

             let description_block = Block::default()
                .title(Title::from(format!(" {} ", title)).alignment(Alignment::Left))
                .title(
                    Title::from(format!(" Item {} of {} ", app.index + 1, app.filtered_indices.len()))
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

            let description = Paragraph::new(highlighted_description)
                .block(description_block)
                .wrap(Wrap { trim: false })
                .style(Style::default().fg(Color::White))
                .alignment(Alignment::Left)
                .scroll((app.scroll_offset, 0));
            
            frame.render_widget(description, detail_chunk);
        }
    }

    // Status Bar
    let scroll_speed_info = if app.auto_scroll {
        format!(" (Speed: {})", 101 - app.auto_scroll_delay)
    } else {
        "".to_string()
    };

    let mouse_info = if app.mouse_capture {
        " (Mouse: ON)"
    } else {
        " (Mouse: OFF)"
    };

    let help_text = if app.is_refreshing {
        " Refreshing... Please wait. ".to_string()
    } else if app.input_mode {
        " [Enter] Search  [Esc] Back ".to_string()
    } else {
        format!(" [j/k] Nav  [u/d] Scroll  [s] Auto-scroll{}  [m] Mouse{}  [y] Copy  [/] Search  [r] Refresh  [?] Help  [q] Quit ", scroll_speed_info, mouse_info)
    };
    let status_bar = Paragraph::new(help_text)
        .style(if app.is_refreshing {
            Style::default().bg(highlight_color).fg(Color::Black).add_modifier(Modifier::BOLD)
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
            Line::from(vec![Span::styled("Navigation:", Style::default().add_modifier(Modifier::BOLD))]),
            Line::from("  j, k, Up, Down  : Navigate list"),
            Line::from("  Left, Right     : Switch focus (Feeds / Items)"),
            Line::from("  u, d            : Scroll details"),
            Line::from("  s               : Toggle automatic scrolling"),
            Line::from("  +, -            : Increase/Decrease scroll speed"),
            Line::from("  Ctrl-u, Ctrl-d  : Page scroll details"),
            Line::from("  Home, End       : Go to first/last item"),
            Line::from(""),
            Line::from(vec![Span::styled("Actions:", Style::default().add_modifier(Modifier::BOLD))]),
            Line::from("  /               : Search mode"),
            Line::from("  y               : Copy details to clipboard"),
            Line::from("  m               : Toggle mouse capture (disable to select text)"),
            Line::from("  r               : Refresh feed"),
            Line::from("  o, Enter        : Open link in browser"),
            Line::from("  ?               : Toggle help"),
            Line::from("  q, Ctrl-c       : Quit"),
            Line::from(""),
            Line::from(vec![Span::styled("Search Mode:", Style::default().add_modifier(Modifier::BOLD))]),
            Line::from("  Enter, Esc      : Exit search mode"),
            Line::from("  Backspace       : Delete character"),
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
    fn test_highlight_query_unicode_safe() {
        let base = Style::default();
        let spans = highlight_query("İstanbul ẞ Rust", "i", base);
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "İstanbul ẞ Rust");
        assert!(spans.iter().any(|s| s.style.fg == Some(Color::Red)));

        let spans_sharp = highlight_query("Groẞe Straße", "ß", base);
        let joined_sharp: String = spans_sharp.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined_sharp, "Groẞe Straße");
        assert_eq!(spans_sharp.iter().filter(|s| s.style.fg == Some(Color::Red)).count(), 2);

        let spans_multi = highlight_query("İİa", "i", base);
        let joined_multi: String = spans_multi.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined_multi, "İİa");
        assert_eq!(spans_multi.iter().filter(|s| s.style.fg == Some(Color::Red)).count(), 2);
    }
}