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
    let list_items: Vec<ListItem> = app.filtered_indices.iter()
        .map(|&i| {
            let title = &app.items[i].0;
            let mut spans = Vec::new();
            
            let query = app.input_string.to_lowercase();
            if query.is_empty() {
                spans.push(Span::raw(title.clone()));
            } else {
                let title_lower = title.to_lowercase();
                let mut last_pos = 0;
                while let Some(pos) = title_lower[last_pos..].find(&query) {
                    let start = last_pos + pos;
                    let end = start + query.len();
                    
                    if start > last_pos {
                        spans.push(Span::raw(title[last_pos..start].to_string()));
                    }
                    spans.push(Span::styled(
                        title[start..end].to_string(),
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                    ));
                    last_pos = end;
                }
                if last_pos < title.len() {
                    spans.push(Span::raw(title[last_pos..].to_string()));
                }
            }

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
            let query = app.input_string.to_lowercase();

            for line in description_lines {
                let mut spans = Vec::new();
                for span in &line.spans {
                    if query.is_empty() {
                        spans.push(span.clone());
                    } else {
                        let text = span.content.as_ref();
                        let text_lower = text.to_lowercase();
                        let mut last_pos = 0;
                        while let Some(pos) = text_lower[last_pos..].find(&query) {
                            let start = last_pos + pos;
                            let end = start + query.len();

                            if start > last_pos {
                                spans.push(Span::styled(
                                    text[last_pos..start].to_string(),
                                    span.style,
                                ));
                            }
                            spans.push(Span::styled(
                                text[start..end].to_string(),
                                span.style.fg(Color::Red).add_modifier(Modifier::BOLD),
                            ));
                            last_pos = end;
                        }
                        if last_pos < text.len() {
                            spans.push(Span::styled(
                                text[last_pos..].to_string(),
                                span.style,
                            ));
                        }
                    }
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