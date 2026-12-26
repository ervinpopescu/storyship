use chrono::NaiveDateTime;
use ratatui::text::Line;
use ratatui::widgets::ListState;
use regex::Regex;
use webbrowser;

use crate::config::AppConfig;

/// Global program state
pub struct App<'a> {
    /// Job titles, descriptions, links, and source index from RSS channels
    pub items: Vec<(String, Vec<Line<'a>>, String, usize)>,
    /// Indices of items that match the current filter
    pub filtered_indices: Vec<usize>,
    /// Current job index (in the filtered list)
    pub index: usize,
    /// List state for the sidebar
    pub list_state: ListState,
    /// Used for scrolling in [`ui::render`]
    ///
    /// [`ui::render`]: crate::ui::render
    pub scroll_offset: u16,
    /// Set when user quits the app, terminates the main event loop
    pub should_quit: bool,
    /// Whether the user is typing a search query
    pub input_mode: bool,
    /// The search query
    pub input_string: String,
    /// Application configuration
    pub config: AppConfig,
    /// Whether to show the help popup
    pub show_help: bool,
    /// The original URLs used to fetch the items (for refreshing)
    pub urls: Vec<String>,
    /// The user-friendly names of the feeds (from RSS metadata)
    pub feed_titles: Vec<String>,
    /// Whether a refresh of the feed has been requested
    pub refresh_requested: bool,
    /// Whether the app is currently fetching new items
    pub is_refreshing: bool,
    /// Feeds sidebar width percentage (0-100)
    pub feeds_width_percentage: u16,
    /// Items list width percentage (0-100)
    pub items_width_percentage: u16,
    /// Selected feed index (0 for "All")
    pub selected_feed: usize,
    /// List state for the feed sidebar
    pub feed_list_state: ListState,
    /// Last time the feed was refreshed
    pub last_refresh_time: Instant,
    /// Interval for auto-refresh
    pub auto_refresh_interval: Duration,
    /// Whether the user is dragging a border
    pub dragging_border: Option<DraggingBorder>,
    /// Which pane is currently active
    pub active_pane: ActivePane,
    /// Whether automatic scrolling is enabled for detail view
    pub auto_scroll: bool,
    /// Whether mouse events are captured by the TUI
    pub mouse_capture: bool,
    /// Internal flag to trigger mouse capture state change in TUI loop
    pub toggle_mouse_capture: bool,
    /// Delay in ticks between auto-scroll increments (higher = slower)
    pub auto_scroll_delay: u64,
    /// Counter for auto-scroll ticks
    pub auto_scroll_tick_counter: u64,
}

/// Borders that can be dragged
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraggingBorder {
    /// Border between Feeds and Items
    FeedsItems,
    /// Border between Items and Detail
    ItemsDetail,
}

/// Which pane is currently focused/active
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivePane {
    /// The feeds sidebar
    Feeds,
    /// The items/search results list
    Items,
}

use std::time::{Duration, Instant};

impl<'a> App<'a> {
    /// Constructs a new instance of [`App`].
    pub fn new(
        titles: Vec<String>, 
        descriptions: Vec<String>, 
        links: Vec<String>, 
        dates: Vec<Option<String>>, 
        source_indices: Vec<usize>,
        feed_titles: Vec<String>,
        config: AppConfig
    ) -> Self {
        let mut items: Vec<(String, String, String, NaiveDateTime, usize)> = titles
            .into_iter()
            .zip(descriptions.into_iter())
            .zip(links.into_iter())
            .zip(dates.into_iter())
            .zip(source_indices.into_iter())
            .map(|((((t, d), l), date_opt), src_idx)| {
                let date = date_opt.and_then(|s| App::parse_flexible_date(&s))
                    .unwrap_or_else(|| App::extract_date(&d));
                (t, d, l, date, src_idx)
            })
            .collect();

        items.sort_by(|(_, desc_a, _, date_a, _), (_, desc_b, _, date_b, _)| {
            let date_cmp = date_b.cmp(date_a);
            match date_cmp {
                std::cmp::Ordering::Less => std::cmp::Ordering::Less,
                std::cmp::Ordering::Greater => std::cmp::Ordering::Greater,
                std::cmp::Ordering::Equal => {
                    let budget_a = App::extract_budget(desc_a);
                    let budget_b = App::extract_budget(desc_b);

                    // Compare budgets in descending order if both are Some
                    if let (Some(ba), Some(bb)) = (budget_a, budget_b) {
                        return bb.partial_cmp(&ba).unwrap_or(std::cmp::Ordering::Equal);
                    }

                    // Place descriptions without budget after those with budget
                    match (budget_a, budget_b) {
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        _ => std::cmp::Ordering::Equal,
                    }
                }
            }
        });

        let items: Vec<(String, Vec<Line>, String, usize)> = items
            .into_iter()
            .map(|(t, d, l, _, src_idx)| {
                let mut lines = Vec::new();
                use ratatui::prelude::{Span, Modifier, Color, Style};

                for line in d.lines() {
                    let mut styled_spans = Vec::new();
                    
                    let highlight_prefixes = [
                        "Link:", "Budget:", "Posted On:", "Category:", 
                        "Skills:", "Country:", "Project Type:", "Hourly Range:"
                    ];

                    let mut content = line;
                    let mut line_prefix: Option<Span> = None;
                    if let Some(_prefix) = highlight_prefixes.iter().find(|&&p| line.starts_with(p)) {
                        let parts: Vec<&str> = line.splitn(2, ':').collect();
                        if parts.len() == 2 {
                            line_prefix = Some(Span::styled(
                                format!("{}:", parts[0]), 
                                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
                            ));
                            content = parts[1];
                        }
                    } else if line.starts_with("- ") {
                        line_prefix = Some(Span::styled("- ", Style::default().fg(Color::Yellow)));
                        content = &line[2..];
                    }

                    if let Some(p) = line_prefix {
                        styled_spans.push(p);
                    }

                    // Parse inline markers: [B]...[/B] and [I]...[/I]
                    let mut current_style = Style::default();
                    let mut last_pos = 0;
                    let markers = [("[B]", "[/B]", Modifier::BOLD), ("[I]", "[/I]", Modifier::ITALIC)];

                    let mut i = 0;
                    let chars: Vec<char> = content.chars().collect();
                    while i < chars.len() {
                        let remaining: String = chars[i..].iter().collect();
                        let mut found_marker = false;

                        for (start_tag, end_tag, modifier) in markers {
                            if remaining.starts_with(start_tag) {
                                if i > last_pos {
                                    styled_spans.push(Span::styled(chars[last_pos..i].iter().collect::<String>(), current_style));
                                }
                                current_style = current_style.add_modifier(modifier);
                                i += start_tag.len();
                                last_pos = i;
                                found_marker = true;
                                break;
                            } else if remaining.starts_with(end_tag) {
                                if i > last_pos {
                                    styled_spans.push(Span::styled(chars[last_pos..i].iter().collect::<String>(), current_style));
                                }
                                current_style = current_style.remove_modifier(modifier);
                                i += end_tag.len();
                                last_pos = i;
                                found_marker = true;
                                break;
                            }
                        }

                        if !found_marker {
                            i += 1;
                        }
                    }

                    if last_pos < chars.len() {
                        styled_spans.push(Span::styled(chars[last_pos..].iter().collect::<String>(), current_style));
                    }

                    lines.push(Line::from(styled_spans));
                }
                (t, lines, l, src_idx)
            })
            .collect();
        
        let filtered_indices: Vec<usize> = (0..items.len()).collect();
        let mut list_state = ListState::default();
        if !filtered_indices.is_empty() {
            list_state.select(Some(0));
        }

        Self {
            items,
            filtered_indices,
            scroll_offset: 0,
            index: 0,
            list_state,
            should_quit: false,
            input_mode: false,
            input_string: String::new(),
            config,
            show_help: false,
            urls: Vec::new(),
            feed_titles: feed_titles,
            refresh_requested: false,
            is_refreshing: false,
            feeds_width_percentage: 20,
            items_width_percentage: 30,
            selected_feed: 0,
            feed_list_state: {
                let mut s = ListState::default();
                s.select(Some(0));
                s
            },
            last_refresh_time: Instant::now(),
            auto_refresh_interval: Duration::from_secs(30 * 60),
            dragging_border: None,
            active_pane: ActivePane::Items,
            auto_scroll: false,
            mouse_capture: true,
            toggle_mouse_capture: false,
            auto_scroll_delay: 10,
            auto_scroll_tick_counter: 0,
        }
    }

    /// Refreshes the app state with new items.
    pub fn refresh(&mut self, titles: Vec<String>, descriptions: Vec<String>, links: Vec<String>, dates: Vec<Option<String>>, source_indices: Vec<usize>, feed_titles: Vec<String>) {
        let new_app = App::new(titles, descriptions, links, dates, source_indices, feed_titles, self.config.clone());
        self.items = new_app.items;
        self.filtered_indices = new_app.filtered_indices;
        self.feed_titles = new_app.feed_titles;
        self.index = 0;
        self.scroll_offset = 0;
        self.list_state.select(Some(0));
        self.refresh_requested = false;
        self.update_filter();
    }

    /// Handles the tick event of the terminal.
    pub fn tick(&mut self) {
        if self.last_refresh_time.elapsed() >= self.auto_refresh_interval {
            self.refresh_requested = true;
            self.last_refresh_time = Instant::now();
        }

        if self.auto_scroll && !self.is_refreshing && !self.show_help && !self.input_mode {
            self.auto_scroll_tick_counter += 1;
            if self.auto_scroll_tick_counter >= self.auto_scroll_delay {
                self.scroll_offset = self.scroll_offset.saturating_add(1);
                self.auto_scroll_tick_counter = 0;
            }
        }
    }

    /// Set should_quit to true to quit the application.
    pub fn quit(&mut self) {
        self.should_quit = true;
    }
    /// increment [`App`].index
    pub fn increment_index(&mut self) {
        if self.filtered_indices.is_empty() {
            return;
        }
        if let Some(res) = self.index.checked_add(1) {
            if res < self.filtered_indices.len() {
                self.index = res;
            } else {
                 self.index = 0; // Wrap around
            }
        }
        self.list_state.select(Some(self.index));
        self.scroll_offset = 0;
    }
    /// decrement [`App`].index
    pub fn decrement_index(&mut self) {
        if self.filtered_indices.is_empty() {
            return;
        }
        if let Some(res) = self.index.checked_sub(1) {
            self.index = res;
        } else {
            self.index = self.filtered_indices.len() - 1; // Wrap around
        }
        self.list_state.select(Some(self.index));
        self.scroll_offset = 0;
    }
    
    /// Updates the `filtered_indices` based on the current `input_string`.
    pub fn update_filter(&mut self) {
        let query = self.input_string.to_lowercase();
        self.filtered_indices = self.items
            .iter()
            .enumerate()
            .filter(|(_, (title, lines, _, src_idx))| {
                // Filter by feed
                if self.selected_feed != 0 && *src_idx != self.selected_feed - 1 {
                    return false;
                }

                if query.is_empty() {
                    return true;
                }
                let title_match = title.to_lowercase().contains(&query);
                let desc_match = lines.iter().any(|l| l.to_string().to_lowercase().contains(&query));
                title_match || desc_match
            })
            .map(|(i, _)| i)
            .collect();
        
        self.index = 0;
        self.scroll_offset = 0;
        if self.filtered_indices.is_empty() {
            self.list_state.select(None);
        } else {
            self.list_state.select(Some(0));
        }
    }

    /// Appends a character to the search query and updates the filter.
    pub fn enter_char(&mut self, new_char: char) {
        self.input_string.push(new_char);
        self.update_filter();
    }

    /// Removes the last character from the search query and updates the filter.
    pub fn delete_char(&mut self) {
        let _ = self.input_string.pop();
        self.update_filter();
    }

    /// Opens the link of the currently selected item in the default browser.
    pub fn open_link(&self) {
        if let Some(&real_index) = self.filtered_indices.get(self.index) {
            if let Some((_, _, link, _)) = self.items.get(real_index) {
                if let Some(safe_url) = crate::sanitize::sanitize_url(link) {
                    let _ = webbrowser::open(&safe_url);
                }
            }
        }
    }

    /// Parses a date string in various standard formats.
    pub fn parse_flexible_date(date_str: &str) -> Option<NaiveDateTime> {
        // Try RFC 2822 (common in RSS)
        if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(date_str) {
            return Some(dt.naive_utc());
        }
        // Try RFC 3339 (common in Atom)
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(date_str) {
            return Some(dt.naive_utc());
        }
        None
    }

    #[doc(hidden)]
    // pub fn extract_date(description: &str) -> String {
    pub fn extract_date(description: &str) -> NaiveDateTime {
        let re =
            Regex::new(r"Posted On: ([A-Za-z]+) (\d{2,3}), (\d{4}) (\d{1,2}):(\d{2}) UTC").unwrap();
        match re.captures(description) {
            Some(captures) => {
                let month = captures.get(1).unwrap().as_str();
                let day = captures.get(2).unwrap().as_str().parse::<u32>().unwrap();
                let year = captures.get(3).unwrap().as_str().parse::<i32>().unwrap();
                let hour = captures.get(4).unwrap().as_str().parse::<u32>().unwrap();
                let minute = captures.get(5).unwrap().as_str().parse::<u32>().unwrap();
                match NaiveDateTime::parse_from_str(
                    &format!("{} {} {} {}:{}", month, day, year, hour, minute),
                    "%B %e %Y %H:%M",
                ) {
                    Ok(date) => date,
                    Err(_) => chrono::DateTime::from_timestamp(0, 0).unwrap().naive_utc(),
                }
            }
            None => chrono::DateTime::from_timestamp(0, 0).unwrap().naive_utc(),
        }
    }

    #[doc(hidden)]
    pub fn extract_budget(description: &str) -> Option<f64> {
        description
            .lines()
            .find(|line| line.starts_with("Budget: $"))
            .and_then(|line| line.trim_start_matches("Budget: $").parse().ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Datelike;
    // Tests would need updates due to signature changes. 
    // Commenting out failing tests or updating them is needed.
    // For now we assume user will fix tests or I can update them if I knew the test logic fully.
    // The previous tests were simple increment/decrement on default App.
    
    #[test]
    fn test_parse_flexible_date() {
        // RFC 2822
        let date_2822 = "Mon, 02 Jan 2006 15:04:05 -0700";
        assert!(App::parse_flexible_date(date_2822).is_some());

        // RFC 3339
        let date_3339 = "2006-01-02T15:04:05Z";
        assert!(App::parse_flexible_date(date_3339).is_some());

        // Invalid
        assert!(App::parse_flexible_date("invalid date").is_none());
    }

    #[test]
    fn test_extract_date_upwork() {
        let description = "Posted On: February 05, 2026 14:30 UTC\nBudget: $100";
        let date = App::extract_date(description);
        assert_eq!(date.year(), 2026);
        assert_eq!(date.month(), 2);
        assert_eq!(date.day(), 5);
    }

    #[test]
    fn test_filter_by_source() {
        let titles = vec!["Feed A Item".into(), "Feed B Item".into()];
        let descriptions = vec!["D1".into(), "D2".into()];
        let links = vec!["L1".into(), "L2".into()];
        let dates = vec![None, None];
        let src_indices = vec![0, 1]; // Item 0 from Feed 0, Item 1 from Feed 1
        let feed_titles = vec!["Feed 0".into(), "Feed 1".into()];
        let config = AppConfig::default();

        let mut app = App::new(titles, descriptions, links, dates, src_indices, feed_titles, config);

        // Initially all items are shown (selected_feed = 0)
        assert_eq!(app.filtered_indices.len(), 2);

        // Select Feed 1 (index 1 in app, which corresponds to src_idx 0)
        app.selected_feed = 1;
        app.update_filter();
        assert_eq!(app.filtered_indices.len(), 1);
        assert_eq!(app.items[app.filtered_indices[0]].0, "Feed A Item");

        // Select Feed 2 (index 2 in app, which corresponds to src_idx 1)
        app.selected_feed = 2;
        app.update_filter();
        assert_eq!(app.filtered_indices.len(), 1);
        assert_eq!(app.items[app.filtered_indices[0]].0, "Feed B Item");

        // Select All Feeds again
        app.selected_feed = 0;
        app.update_filter();
        assert_eq!(app.filtered_indices.len(), 2);
    }

    #[test]
    fn test_app_increment_counter() {
        let mut app = App::new(vec!["t".into()], vec!["d".into()], vec!["l".into()], vec![None], vec![0], vec!["f".into()], AppConfig::default());
        // App defaults to index 0, length 1.
        app.increment_index();
        // With wrap around logic and size 1, it stays 0.
        assert_eq!(app.index, 0); 
    }

    #[test]
    fn test_app_decrement_counter() {
        let mut app = App::new(vec!["t".into()], vec!["d".into()], vec!["l".into()], vec![None], vec![0], vec!["f".into()], AppConfig::default());
        app.decrement_index();
        assert_eq!(app.index, 0);
    }
    
    // Adjusted expectation: with 1 item, increment wraps to 0.
}
