use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::NaiveDateTime;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::ListState;
use regex::Regex;
use webbrowser;

use crate::config::AppConfig;
use crate::fetcher::{FetchSummary, FetchTarget};
use crate::store::{FeedRecord, Store, StorySummary};

/// Number of story headers kept in memory around the current cursor in store-backed mode.
pub const STORY_WINDOW_SIZE: usize = 200;

/// Global program state
pub struct App<'a> {
    /// In-memory items used by legacy/unit-test construction (`App::new`)
    pub items: Vec<(String, Vec<Line<'a>>, String, usize)>,
    /// Indices of items that match the current filter (in-memory mode)
    pub filtered_indices: Vec<usize>,
    /// Current story index (0..total_items)
    pub index: usize,
    /// List state for the items sidebar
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

    // --- Store-backed fast path ---
    /// SQLite store for offline reading, read state, and windowed queries.
    pub store: Option<Store>,
    /// Feeds loaded from SQLite (with unread counts and error status).
    pub feeds: Vec<FeedRecord>,
    /// Total matching stories in SQLite for the active feed and search query.
    pub total_stories: usize,
    /// Starting offset of `window_stories` inside `0..total_stories`.
    pub window_offset: usize,
    /// Bounded window of story headers around `self.index`.
    pub window_stories: Vec<StorySummary>,
    /// Story ID whose formatted body is cached in `cached_body_lines`.
    pub cached_body_id: Option<i64>,
    /// Formatted detail lines for the currently selected story.
    pub cached_body_lines: Vec<Line<'static>>,
    /// Live background refresh progress or last summary.
    pub refresh_summary: Option<FetchSummary>,
    /// When true, skip automatic refresh on startup.
    pub offline: bool,
    /// Top visible row index for the items viewport.
    pub item_scroll_offset: usize,
    /// Top visible row index for the feeds viewport.
    pub feed_scroll_offset: usize,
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

/// Parses `[B]`/`[/B]` and `[I]`/`[/I]` markup into styled ratatui lines.
pub fn parse_styled_lines(description: &str) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for line_str in description.lines() {
        let mut styled_spans = Vec::new();
        let mut current_style = Style::default();
        let mut last_pos = 0;

        let markers = [
            ("[B]", "[/B]", Modifier::BOLD),
            ("[I]", "[/I]", Modifier::ITALIC),
        ];

        let mut i = 0;
        let bytes = line_str.as_bytes();
        while i < bytes.len() {
            let remaining = &line_str[i..];
            let mut found_marker = false;

            for (start_tag, end_tag, modifier) in markers {
                if remaining.starts_with(start_tag) {
                    if i > last_pos {
                        styled_spans.push(Span::styled(
                            line_str[last_pos..i].to_string(),
                            current_style,
                        ));
                    }
                    current_style = current_style.add_modifier(modifier);
                    i += start_tag.len();
                    last_pos = i;
                    found_marker = true;
                    break;
                } else if remaining.starts_with(end_tag) {
                    if i > last_pos {
                        styled_spans.push(Span::styled(
                            line_str[last_pos..i].to_string(),
                            current_style,
                        ));
                    }
                    current_style = current_style.remove_modifier(modifier);
                    i += end_tag.len();
                    last_pos = i;
                    found_marker = true;
                    break;
                }
            }

            if !found_marker {
                let ch = remaining.chars().next().unwrap();
                i += ch.len_utf8();
            }
        }

        if last_pos < line_str.len() {
            styled_spans.push(Span::styled(
                line_str[last_pos..].to_string(),
                current_style,
            ));
        }

        lines.push(Line::from(styled_spans));
    }
    lines
}

impl<'a> App<'a> {
    /// Constructs a store-backed [`App`] that opens in milliseconds even with 100k stories.
    pub fn from_store(
        mut store: Store,
        urls: Vec<String>,
        config: AppConfig,
        offline: bool,
    ) -> Result<Self> {
        let feeds = if urls.is_empty() {
            store.list_feeds()?
        } else {
            store.ensure_feeds(&urls)?
        };
        let feed_titles = feeds.iter().map(|f| f.title.clone()).collect();

        let mut app = Self {
            items: Vec::new(),
            filtered_indices: Vec::new(),
            scroll_offset: 0,
            index: 0,
            list_state: ListState::default(),
            should_quit: false,
            input_mode: false,
            input_string: String::new(),
            config,
            show_help: false,
            urls,
            feed_titles,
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
            store: Some(store),
            feeds,
            total_stories: 0,
            window_offset: 0,
            window_stories: Vec::new(),
            cached_body_id: None,
            cached_body_lines: Vec::new(),
            refresh_summary: None,
            offline,
            item_scroll_offset: 0,
            feed_scroll_offset: 0,
        };
        app.reload_from_store(true);
        Ok(app)
    }

    /// Constructs a new in-memory instance of [`App`].
    pub fn new(
        titles: Vec<String>,
        descriptions: Vec<String>,
        links: Vec<String>,
        dates: Vec<Option<String>>,
        source_indices: Vec<usize>,
        feed_titles: Vec<String>,
        config: AppConfig,
    ) -> Self {
        let mut items: Vec<(String, String, String, NaiveDateTime, usize)> = titles
            .into_iter()
            .zip(descriptions.into_iter())
            .zip(links.into_iter())
            .zip(dates.into_iter())
            .zip(source_indices.into_iter())
            .map(|((((t, d), l), date_opt), src_idx)| {
                let date = date_opt
                    .and_then(|s| App::parse_flexible_date(&s))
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

                    if let (Some(ba), Some(bb)) = (budget_a, budget_b) {
                        return bb.partial_cmp(&ba).unwrap_or(std::cmp::Ordering::Equal);
                    }

                    match (budget_a, budget_b) {
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        _ => std::cmp::Ordering::Equal,
                    }
                }
            }
        });

        let items: Vec<(String, Vec<Line<'a>>, String, usize)> = items
            .into_iter()
            .map(|(t, d, l, _, src_idx)| (t, parse_styled_lines(&d), l, src_idx))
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
            feed_titles,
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
            store: None,
            feeds: Vec::new(),
            total_stories: 0,
            window_offset: 0,
            window_stories: Vec::new(),
            cached_body_id: None,
            cached_body_lines: Vec::new(),
            refresh_summary: None,
            offline: false,
            item_scroll_offset: 0,
            feed_scroll_offset: 0,
        }
    }

    /// Total number of feeds (excluding the synthetic "All Feeds" row).
    pub fn feed_count(&self) -> usize {
        if self.store.is_some() {
            self.feeds.len()
        } else {
            self.feed_titles.len()
        }
    }

    /// Total number of stories in the current filtered view.
    pub fn visible_story_count(&self) -> usize {
        if self.store.is_some() {
            self.total_stories
        } else {
            self.filtered_indices.len()
        }
    }

    /// Returns the currently selected SQLite feed ID (`None` for "All Feeds").
    pub fn active_feed_id(&self) -> Option<i64> {
        if self.selected_feed == 0 {
            None
        } else {
            self.feeds.get(self.selected_feed - 1).map(|f| f.id)
        }
    }

    /// Returns fetch targets for all configured feeds in store-backed mode.
    pub fn fetch_targets(&self) -> Vec<FetchTarget> {
        if let Some(store) = &self.store {
            if let Ok(feeds) = store.list_feeds_for_urls(&self.urls) {
                return feeds.iter().map(FetchTarget::from).collect();
            }
        }
        self.feeds.iter().map(FetchTarget::from).collect()
    }

    /// Reloads feed list and story window from SQLite.
    pub fn reload_from_store(&mut self, reset_cursor: bool) {
        let Some(store) = &self.store else {
            return;
        };
        if let Ok(feeds) = store.list_feeds_for_urls(&self.urls) {
            self.feed_titles = feeds.iter().map(|f| f.title.clone()).collect();
            self.feeds = feeds;
            if self.selected_feed > self.feeds.len() {
                self.selected_feed = 0;
            }
        }
        let feed_id = self.active_feed_id();
        self.total_stories = store
            .count_stories(feed_id, &self.input_string)
            .unwrap_or(0);
        if reset_cursor || self.index >= self.total_stories {
            self.index = 0;
            self.item_scroll_offset = 0;
            self.scroll_offset = 0;
        }
        self.ensure_window_loaded(true);
        self.load_selected_body(true);
    }

    /// Ensures `self.index` (and visible rows) are present in `self.window_stories`.
    pub fn ensure_window_loaded(&mut self, force: bool) {
        let Some(store) = &self.store else {
            return;
        };
        if self.total_stories == 0 {
            self.window_offset = 0;
            self.window_stories.clear();
            self.list_state.select(None);
            return;
        }
        let in_window = !force
            && self.index >= self.window_offset
            && self.index < self.window_offset + self.window_stories.len();
        if !in_window {
            let half = STORY_WINDOW_SIZE / 2;
            let start = self.index.saturating_sub(half);
            let feed_id = self.active_feed_id();
            if let Ok(rows) =
                store.query_stories_window(feed_id, &self.input_string, start, STORY_WINDOW_SIZE)
            {
                self.window_offset = start;
                self.window_stories = rows;
            }
        }
        self.list_state.select(Some(self.index));
    }

    /// Ensures the viewport slice `[scroll_offset .. scroll_offset + height]` is covered by `window_stories`.
    pub fn ensure_viewport_loaded(&mut self, start: usize, height: usize) {
        let Some(store) = &self.store else {
            return;
        };
        if self.total_stories == 0 || height == 0 {
            return;
        }
        let end = (start + height).min(self.total_stories);
        let covered = start >= self.window_offset
            && end <= self.window_offset + self.window_stories.len();
        if !covered {
            let new_start = start.saturating_sub(STORY_WINDOW_SIZE / 4);
            let limit = STORY_WINDOW_SIZE.max(height + 32);
            let feed_id = self.active_feed_id();
            if let Ok(rows) =
                store.query_stories_window(feed_id, &self.input_string, new_start, limit)
            {
                self.window_offset = new_start;
                self.window_stories = rows;
            }
        }
    }

    /// Loads the selected story's body from SQLite into `cached_body_lines` if changed.
    pub fn load_selected_body(&mut self, force: bool) {
        let Some(store) = &self.store else {
            return;
        };
        let selected_id = self.current_story_summary().map(|s| s.id);
        if !force && selected_id == self.cached_body_id {
            return;
        }
        self.cached_body_id = selected_id;
        if let Some(id) = selected_id {
            let body = store.get_story_body(id).ok().flatten().unwrap_or_default();
            self.cached_body_lines = parse_styled_lines(&body);
        } else {
            self.cached_body_lines.clear();
        }
    }

    /// Returns the currently selected story summary in store-backed mode.
    pub fn current_story_summary(&self) -> Option<&StorySummary> {
        if self.index < self.window_offset {
            return None;
        }
        self.window_stories.get(self.index - self.window_offset)
    }

    /// Toggles read/unread state on the currently selected story and persists to SQLite.
    pub fn toggle_current_read(&mut self) {
        let Some((story_id, feed_id, new_read)) = self
            .current_story_summary()
            .map(|s| (s.id, s.feed_id, !s.is_read))
        else {
            return;
        };
        if let Some(store) = &self.store {
            if store.set_story_read(story_id, new_read).is_ok() {
                if let Some(slot) = self
                    .window_stories
                    .get_mut(self.index.saturating_sub(self.window_offset))
                {
                    slot.is_read = new_read;
                }
                if let Some(feed) = self.feeds.iter_mut().find(|f| f.id == feed_id) {
                    if new_read {
                        feed.unread_count = feed.unread_count.saturating_sub(1);
                    } else {
                        feed.unread_count += 1;
                    }
                }
            }
        }
    }

    /// Marks the currently selected story as read in SQLite.
    pub fn mark_current_read(&mut self) {
        let Some((story_id, feed_id, was_read)) = self
            .current_story_summary()
            .map(|s| (s.id, s.feed_id, s.is_read))
        else {
            return;
        };
        if was_read {
            return;
        }
        if let Some(store) = &self.store {
            if store.set_story_read(story_id, true).is_ok() {
                if let Some(slot) = self
                    .window_stories
                    .get_mut(self.index.saturating_sub(self.window_offset))
                {
                    slot.is_read = true;
                }
                if let Some(feed) = self.feeds.iter_mut().find(|f| f.id == feed_id) {
                    feed.unread_count = feed.unread_count.saturating_sub(1);
                }
            }
        }
    }

    /// Marks all stories in the active feed (or all feeds) as read in SQLite.
    pub fn mark_active_feed_read(&mut self) {
        let feed_id = self.active_feed_id();
        if let Some(store) = &self.store {
            if store.mark_all_read(feed_id).is_ok() {
                self.reload_from_store(false);
            }
        }
    }

    /// Refreshes the in-memory app state with new items.
    pub fn refresh(
        &mut self,
        titles: Vec<String>,
        descriptions: Vec<String>,
        links: Vec<String>,
        dates: Vec<Option<String>>,
        source_indices: Vec<usize>,
        feed_titles: Vec<String>,
    ) {
        let new_app = App::new(
            titles,
            descriptions,
            links,
            dates,
            source_indices,
            feed_titles,
            self.config.clone(),
        );
        self.items = new_app.items;
        self.filtered_indices = new_app.filtered_indices;
        self.feed_titles = new_app.feed_titles;
        self.index = 0;
        self.scroll_offset = 0;
        self.list_state.select(Some(0));
        self.refresh_requested = false;
        self.update_filter();
    }

    /// Handles the tick event of the terminal. Returns `true` if the UI needs redrawing.
    pub fn tick(&mut self) -> bool {
        let mut dirty = false;
        if !self.offline && self.last_refresh_time.elapsed() >= self.auto_refresh_interval {
            self.refresh_requested = true;
            self.last_refresh_time = Instant::now();
        }

        if self.auto_scroll && !self.is_refreshing && !self.show_help && !self.input_mode {
            self.auto_scroll_tick_counter += 1;
            if self.auto_scroll_tick_counter >= self.auto_scroll_delay {
                self.scroll_offset = self.scroll_offset.saturating_add(1);
                self.auto_scroll_tick_counter = 0;
                dirty = true;
            }
        }
        dirty
    }

    /// Set should_quit to true to quit the application.
    pub fn quit(&mut self) {
        self.should_quit = true;
    }

    /// Increment [`App`].index
    pub fn increment_index(&mut self) {
        let count = self.visible_story_count();
        if count == 0 {
            return;
        }
        self.index = if self.index + 1 < count {
            self.index + 1
        } else {
            0
        };
        self.list_state.select(Some(self.index));
        self.scroll_offset = 0;
        if self.store.is_some() {
            self.ensure_window_loaded(false);
            self.load_selected_body(false);
        }
    }

    /// Decrement [`App`].index
    pub fn decrement_index(&mut self) {
        let count = self.visible_story_count();
        if count == 0 {
            return;
        }
        self.index = if self.index == 0 {
            count - 1
        } else {
            self.index - 1
        };
        self.list_state.select(Some(self.index));
        self.scroll_offset = 0;
        if self.store.is_some() {
            self.ensure_window_loaded(false);
            self.load_selected_body(false);
        }
    }

    /// Jumps to a specific story index safely.
    pub fn select_index(&mut self, idx: usize) {
        let count = self.visible_story_count();
        if count == 0 {
            return;
        }
        self.index = idx.min(count - 1);
        self.list_state.select(Some(self.index));
        self.scroll_offset = 0;
        if self.store.is_some() {
            self.ensure_window_loaded(false);
            self.load_selected_body(false);
        }
    }

    /// Updates the filtered list based on the active feed and `input_string`.
    pub fn update_filter(&mut self) {
        if self.store.is_some() {
            let feed_id = self.active_feed_id();
            if let Some(store) = &self.store {
                self.total_stories = store
                    .count_stories(feed_id, &self.input_string)
                    .unwrap_or(0);
            }
            self.index = 0;
            self.item_scroll_offset = 0;
            self.scroll_offset = 0;
            self.ensure_window_loaded(true);
            self.load_selected_body(true);
            return;
        }

        let query = self.input_string.to_lowercase();
        self.filtered_indices = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, (title, lines, _, src_idx))| {
                if self.selected_feed != 0 && *src_idx != self.selected_feed - 1 {
                    return false;
                }

                if query.is_empty() {
                    return true;
                }
                let title_match = title.to_lowercase().contains(&query);
                let desc_match = lines
                    .iter()
                    .any(|l| l.to_string().to_lowercase().contains(&query));
                title_match || desc_match
            })
            .map(|(i, _)| i)
            .collect();

        self.index = 0;
        self.item_scroll_offset = 0;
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

    /// Opens the link of the currently selected item in the default browser and marks it read.
    pub fn open_link(&mut self) {
        let link = if self.store.is_some() {
            self.mark_current_read();
            self.current_story_summary().map(|s| s.link.clone())
        } else {
            self.filtered_indices
                .get(self.index)
                .and_then(|&ri| self.items.get(ri))
                .map(|(_, _, l, _)| l.clone())
        };
        if let Some(link) = link {
            if let Some(safe_url) = crate::sanitize::sanitize_url(&link) {
                let _ = webbrowser::open(&safe_url);
            }
        }
    }

    /// Returns the plain text of the currently selected story for clipboard copy.
    pub fn current_story_clipboard_text(&self) -> Option<String> {
        if self.store.is_some() {
            let summary = self.current_story_summary()?;
            let mut content = format!("{}\n\n", summary.title);
            for line in &self.cached_body_lines {
                content.push_str(&line.to_string());
                content.push('\n');
            }
            Some(content)
        } else {
            let &real_index = self.filtered_indices.get(self.index)?;
            let (title, lines, _, _) = self.items.get(real_index)?;
            let mut content = format!("{}\n\n", title);
            for line in lines {
                content.push_str(&line.to_string());
                content.push('\n');
            }
            Some(content)
        }
    }

    /// Attempts to parse a date string using common RSS/Atom formats (RFC 2822, RFC 3339).
    pub fn parse_flexible_date(date_str: &str) -> Option<NaiveDateTime> {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(date_str) {
            return Some(dt.naive_utc());
        }
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(date_str) {
            return Some(dt.naive_utc());
        }
        None
    }

    #[doc(hidden)]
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

    #[test]
    fn test_parse_flexible_date() {
        let date_2822 = "Mon, 02 Jan 2006 15:04:05 -0700";
        assert!(App::parse_flexible_date(date_2822).is_some());

        let date_3339 = "2006-01-02T15:04:05Z";
        assert!(App::parse_flexible_date(date_3339).is_some());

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
        let src_indices = vec![0, 1];
        let feed_titles = vec!["Feed 0".into(), "Feed 1".into()];
        let config = AppConfig::default();

        let mut app = App::new(
            titles,
            descriptions,
            links,
            dates,
            src_indices,
            feed_titles,
            config,
        );

        assert_eq!(app.filtered_indices.len(), 2);

        app.selected_feed = 1;
        app.update_filter();
        assert_eq!(app.filtered_indices.len(), 1);
        assert_eq!(app.items[app.filtered_indices[0]].0, "Feed A Item");

        app.selected_feed = 2;
        app.update_filter();
        assert_eq!(app.filtered_indices.len(), 1);
        assert_eq!(app.items[app.filtered_indices[0]].0, "Feed B Item");

        app.selected_feed = 0;
        app.update_filter();
        assert_eq!(app.filtered_indices.len(), 2);
    }

    #[test]
    fn test_app_increment_counter() {
        let mut app = App::new(
            vec!["t".into()],
            vec!["d".into()],
            vec!["l".into()],
            vec![None],
            vec![0],
            vec!["f".into()],
            AppConfig::default(),
        );
        app.increment_index();
        assert_eq!(app.index, 0);
    }

    #[test]
    fn test_app_decrement_counter() {
        let mut app = App::new(
            vec!["t".into()],
            vec!["d".into()],
            vec!["l".into()],
            vec![None],
            vec![0],
            vec!["f".into()],
            AppConfig::default(),
        );
        app.decrement_index();
        assert_eq!(app.index, 0);
    }
}
