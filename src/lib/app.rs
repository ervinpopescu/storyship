use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::NaiveDateTime;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::ListState;
use regex::Regex;
use webbrowser;

use crate::config::AppConfig;
use crate::consts::DEFAULT_PAGES;
use crate::fetcher::FetchSummary;
use crate::store::{FeedRecord, Store, StorySummary};

/// Number of story headers kept in memory around the current cursor in store-backed mode.
pub const STORY_WINDOW_SIZE: usize = 200;
/// Maximum article body bytes converted into styled UI lines for display.
pub const MAX_DETAIL_DISPLAY_BYTES: usize = 256 * 1024;
/// Maximum byte length of one logical line passed to the detail renderer.
const MAX_RENDER_LINE_BYTES: usize = 512;

/// Background database write requested by the TUI without blocking the event loop.
#[derive(Debug, Clone)]
pub enum DbWriteOp {
    /// Persist a single story's read/unread flag.
    SetStoryRead {
        /// Monotonic per-app sequence number so older completions never clear newer toggles.
        seq: u64,
        /// SQLite story ID.
        story_id: i64,
        /// Owning feed ID (used to revert unread count on failure).
        feed_id: i64,
        /// Desired read flag.
        is_read: bool,
    },
    /// Persist mark-all-read strictly scoped to `feed_ids`.
    MarkAllRead {
        /// Active feed IDs (`None` only if explicitly targeting entire DB).
        feed_ids: Option<Vec<i64>>,
    },
}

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
    /// Effective Upwork paging count (CLI override or config default).
    pub upwork_pages: usize,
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
    /// Feeds loaded from SQLite (strictly scoped to the active session URLs).
    pub feeds: Vec<FeedRecord>,
    /// Total matching stories in SQLite for the active feed scope and search query.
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
    /// When true, enqueue SQLite writes to `pending_db_writes` instead of writing synchronously.
    pub async_writes: bool,
    /// Queued read-state writes drained by the TUI background writer thread.
    pub pending_db_writes: Vec<DbWriteOp>,
    /// Optimistic read flags for stories with in-flight background writes (`(seq, is_read)`).
    pub pending_read_overrides: HashMap<i64, (u64, bool)>,
    next_write_seq: u64,
    /// Most recent SQLite/query/write error message surfaced in the UI.
    pub last_error: Option<String>,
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

fn push_wrapped_styled_line(
    out: &mut Vec<Line<'static>>,
    spans: Vec<Span<'static>>,
    max_line_bytes: usize,
) {
    let total_bytes: usize = spans.iter().map(|s| s.content.len()).sum();
    if total_bytes <= max_line_bytes {
        out.push(Line::from(spans));
        return;
    }

    let mut current: Vec<Span<'static>> = Vec::new();
    let mut current_len = 0usize;

    for span in spans {
        let style = span.style;
        let text = span.content;
        let mut pos = 0usize;
        while pos < text.len() {
            let remaining_cap = max_line_bytes.saturating_sub(current_len).max(1);
            let avail = text.len() - pos;
            if avail <= remaining_cap {
                current.push(Span::styled(text[pos..].to_string(), style));
                current_len += avail;
                break;
            }
            let mut end = pos + remaining_cap;
            while end > pos && !text.is_char_boundary(end) {
                end -= 1;
            }
            if end == pos {
                end = pos + text[pos..].chars().next().map_or(1, char::len_utf8);
            }
            // Prefer breaking on whitespace so words stay intact.
            if let Some(ws_rel) = text[pos..end].rfind(' ') {
                if ws_rel > remaining_cap / 2 {
                    end = pos + ws_rel + 1;
                }
            }
            current.push(Span::styled(text[pos..end].to_string(), style));
            out.push(Line::from(std::mem::take(&mut current)));
            current_len = 0;
            pos = end;
        }
    }
    if !current.is_empty() {
        out.push(Line::from(current));
    }
}

/// Parses `[B]`/`[/B]` and `[I]`/`[/I]` markup into bounded, chunked styled ratatui lines.
pub fn parse_styled_lines(description: &str) -> Vec<Line<'static>> {
    let truncated = description.len() > MAX_DETAIL_DISPLAY_BYTES;
    let slice = if truncated {
        let mut end = MAX_DETAIL_DISPLAY_BYTES;
        while end > 0 && !description.is_char_boundary(end) {
            end -= 1;
        }
        &description[..end]
    } else {
        description
    };

    let mut lines = Vec::new();
    for line_str in slice.lines() {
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

        push_wrapped_styled_line(&mut lines, styled_spans, MAX_RENDER_LINE_BYTES);
    }

    if truncated {
        lines.push(Line::from(Span::styled(
            "[... article truncated for display; press Enter or o to open full link ...]"
                .to_string(),
            Style::default().add_modifier(Modifier::ITALIC),
        )));
    }
    lines
}

impl<'a> App<'a> {
    /// Constructs a store-backed [`App`] that opens in milliseconds even with 100k stories.
    pub fn from_store(
        store: Store,
        urls: Vec<String>,
        config: AppConfig,
        offline: bool,
    ) -> Result<Self> {
        let upwork_pages = config.upwork_pages.max(DEFAULT_PAGES);
        let feeds = if urls.is_empty() {
            store.list_feeds()?
        } else {
            // Read-only lookup so startup never blocks on SQLite writes for new URLs.
            // Missing URLs are registered on the background refresh path.
            store.list_feeds_for_urls(&urls)?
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
            upwork_pages,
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
            async_writes: false,
            pending_db_writes: Vec::new(),
            pending_read_overrides: HashMap::new(),
            next_write_seq: 0,
            last_error: None,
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
        let upwork_pages = config.upwork_pages.max(DEFAULT_PAGES);
        let mut items: Vec<(String, String, String, NaiveDateTime, usize)> = titles
            .into_iter()
            .zip(descriptions)
            .zip(links)
            .zip(dates)
            .zip(source_indices)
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
            upwork_pages,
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
            async_writes: false,
            pending_db_writes: Vec::new(),
            pending_read_overrides: HashMap::new(),
            next_write_seq: 0,
            last_error: None,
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

    /// Returns the feed IDs strictly scoped to the current selection and session URLs.
    pub fn scoped_feed_ids(&self) -> Option<Vec<i64>> {
        if self.selected_feed > 0 {
            Some(
                self.feeds
                    .get(self.selected_feed - 1)
                    .map(|f| vec![f.id])
                    .unwrap_or_default(),
            )
        } else if self.store.is_some() {
            Some(self.feeds.iter().map(|f| f.id).collect())
        } else {
            None
        }
    }

    /// Returns configured remote (non-`file:`) URLs for background refresh.
    pub fn remote_urls(&self) -> Vec<String> {
        self.urls
            .iter()
            .filter(|u| {
                !u.trim_start()
                    .get(..5)
                    .is_some_and(|p| p.eq_ignore_ascii_case("file:"))
            })
            .cloned()
            .collect()
    }

    fn apply_read_overrides(&self, rows: &mut [StorySummary]) {
        if self.pending_read_overrides.is_empty() {
            return;
        }
        for row in rows {
            if let Some(&(_, override_val)) = self.pending_read_overrides.get(&row.id) {
                row.is_read = override_val;
            }
        }
    }

    /// Reloads feed list and story window from SQLite while preserving selection by story ID.
    pub fn reload_from_store(&mut self, reset_cursor: bool) {
        let Some(store) = &self.store else {
            return;
        };
        let prev_selected_id = if reset_cursor {
            None
        } else {
            self.current_story_summary().map(|s| s.id)
        };
        let prev_index = self.index;
        let prev_scroll = self.item_scroll_offset;

        match store.list_feeds_for_urls(&self.urls) {
            Ok(feeds) => {
                self.feed_titles = feeds.iter().map(|f| f.title.clone()).collect();
                self.feeds = feeds;
                if self.selected_feed > self.feeds.len() {
                    self.selected_feed = 0;
                }
            }
            Err(e) => {
                self.last_error = Some(format!("Failed to list feeds: {e}"));
                return;
            }
        }

        let scope = self.scoped_feed_ids();
        let scope_slice = scope.as_deref();
        match store.count_stories_in(scope_slice, &self.input_string) {
            Ok(count) => {
                self.total_stories = count;
                self.last_error = None;
            }
            Err(e) => {
                self.total_stories = 0;
                self.window_stories.clear();
                self.window_offset = 0;
                self.last_error = Some(format!("Query failed: {e}"));
                return;
            }
        }

        if reset_cursor || self.total_stories == 0 {
            self.index = 0;
            self.item_scroll_offset = 0;
            self.scroll_offset = 0;
        } else if let Some(sid) = prev_selected_id {
            match store.find_story_index_in(scope_slice, &self.input_string, sid) {
                Ok(Some(new_idx)) => {
                    let delta = new_idx as isize - prev_index as isize;
                    self.index = new_idx;
                    self.item_scroll_offset = (prev_scroll as isize + delta)
                        .max(0)
                        .min(self.total_stories.saturating_sub(1) as isize)
                        as usize;
                }
                Ok(None) => {
                    self.index = self.index.min(self.total_stories.saturating_sub(1));
                }
                Err(e) => {
                    self.index = self.index.min(self.total_stories.saturating_sub(1));
                    self.last_error = Some(format!("Lookup failed: {e}"));
                }
            }
        } else if self.index >= self.total_stories {
            self.index = self.total_stories.saturating_sub(1);
            self.scroll_offset = 0;
        }

        self.ensure_window_loaded(true);
        self.load_selected_body(true);
    }

    /// Ensures `self.index` (and visible rows) are present in `self.window_stories`.
    pub fn ensure_window_loaded(&mut self, force: bool) {
        if self.store.is_none() {
            return;
        }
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
            let scope = self.scoped_feed_ids();
            let store = self.store.as_ref().unwrap();
            match store.query_stories_window_in(
                scope.as_deref(),
                &self.input_string,
                start,
                STORY_WINDOW_SIZE,
            ) {
                Ok(mut rows) => {
                    self.apply_read_overrides(&mut rows);
                    self.window_offset = start;
                    self.window_stories = rows;
                }
                Err(e) => {
                    self.window_stories.clear();
                    self.window_offset = 0;
                    self.last_error = Some(format!("Window load failed: {e}"));
                }
            }
        }
        self.list_state.select(Some(self.index));
    }

    /// Ensures the viewport slice `[start .. start + height]` is covered by `window_stories`.
    pub fn ensure_viewport_loaded(&mut self, start: usize, height: usize) {
        if self.store.is_none() || self.total_stories == 0 || height == 0 {
            return;
        }
        let end = (start + height).min(self.total_stories);
        let covered =
            start >= self.window_offset && end <= self.window_offset + self.window_stories.len();
        if !covered {
            let new_start = start.saturating_sub(STORY_WINDOW_SIZE / 4);
            let limit = STORY_WINDOW_SIZE.max(height + 32);
            let scope = self.scoped_feed_ids();
            let store = self.store.as_ref().unwrap();
            match store.query_stories_window_in(
                scope.as_deref(),
                &self.input_string,
                new_start,
                limit,
            ) {
                Ok(mut rows) => {
                    self.apply_read_overrides(&mut rows);
                    self.window_offset = new_start;
                    self.window_stories = rows;
                }
                Err(e) => {
                    self.last_error = Some(format!("Viewport load failed: {e}"));
                }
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
            match store.get_story_body(id) {
                Ok(body) => {
                    self.cached_body_lines = parse_styled_lines(&body.unwrap_or_default());
                }
                Err(e) => {
                    self.cached_body_lines.clear();
                    self.last_error = Some(format!("Body load failed: {e}"));
                }
            }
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

    fn apply_local_read_state(&mut self, story_id: i64, feed_id: i64, new_read: bool) {
        if let Some(slot) = self.window_stories.iter_mut().find(|s| s.id == story_id) {
            if slot.is_read != new_read {
                slot.is_read = new_read;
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

    /// Handles completion of a background [`DbWriteOp`].
    pub fn handle_db_write_result(&mut self, op: DbWriteOp, result: Result<(), String>) {
        match op {
            DbWriteOp::SetStoryRead {
                seq,
                story_id,
                feed_id,
                is_read,
            } => {
                let is_latest = self
                    .pending_read_overrides
                    .get(&story_id)
                    .is_some_and(|(cur_seq, _)| *cur_seq == seq);
                if is_latest {
                    self.pending_read_overrides.remove(&story_id);
                    if let Err(err) = result {
                        self.apply_local_read_state(story_id, feed_id, !is_read);
                        self.last_error = Some(format!("Save read state failed: {err}"));
                    }
                } else if let Err(err) = result {
                    self.last_error = Some(format!("Save read state failed: {err}"));
                }
            }
            DbWriteOp::MarkAllRead { .. } => {
                if let Err(err) = result {
                    self.last_error = Some(format!("Mark all read failed: {err}"));
                    self.reload_from_store(false);
                }
            }
        }
    }

    /// Toggles read/unread state on the currently selected story.
    pub fn toggle_current_read(&mut self) {
        let Some((story_id, feed_id, new_read)) = self
            .current_story_summary()
            .map(|s| (s.id, s.feed_id, !s.is_read))
        else {
            return;
        };
        if self.async_writes {
            let seq = self.next_write_seq;
            self.next_write_seq = self.next_write_seq.wrapping_add(1);
            self.pending_read_overrides
                .insert(story_id, (seq, new_read));
            self.apply_local_read_state(story_id, feed_id, new_read);
            self.pending_db_writes.push(DbWriteOp::SetStoryRead {
                seq,
                story_id,
                feed_id,
                is_read: new_read,
            });
            return;
        }
        if let Some(store) = &self.store {
            match store.set_story_read(story_id, new_read) {
                Ok(()) => self.apply_local_read_state(story_id, feed_id, new_read),
                Err(e) => self.last_error = Some(format!("Save read state failed: {e}")),
            }
        }
    }

    /// Marks the currently selected story as read.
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
        if self.async_writes {
            let seq = self.next_write_seq;
            self.next_write_seq = self.next_write_seq.wrapping_add(1);
            self.pending_read_overrides.insert(story_id, (seq, true));
            self.apply_local_read_state(story_id, feed_id, true);
            self.pending_db_writes.push(DbWriteOp::SetStoryRead {
                seq,
                story_id,
                feed_id,
                is_read: true,
            });
            return;
        }
        if let Some(store) = &self.store {
            match store.set_story_read(story_id, true) {
                Ok(()) => self.apply_local_read_state(story_id, feed_id, true),
                Err(e) => self.last_error = Some(format!("Save read state failed: {e}")),
            }
        }
    }

    /// Marks all stories strictly within the active feed (or active session feed set) as read.
    pub fn mark_active_feed_read(&mut self) {
        let scope = self.scoped_feed_ids();
        if self.async_writes {
            if let Some(ids) = &scope {
                for row in &mut self.window_stories {
                    if ids.contains(&row.feed_id) {
                        row.is_read = true;
                    }
                }
                for feed in &mut self.feeds {
                    if ids.contains(&feed.id) {
                        feed.unread_count = 0;
                    }
                }
            }
            self.pending_db_writes
                .push(DbWriteOp::MarkAllRead { feed_ids: scope });
            return;
        }
        if let Some(store) = &self.store {
            match store.mark_all_read_in(scope.as_deref()) {
                Ok(()) => self.reload_from_store(false),
                Err(e) => self.last_error = Some(format!("Mark all read failed: {e}")),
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

    /// Updates the filtered list based on the active feed scope and `input_string`.
    pub fn update_filter(&mut self) {
        if self.store.is_some() {
            let scope = self.scoped_feed_ids();
            let store = self.store.as_ref().unwrap();
            match store.count_stories_in(scope.as_deref(), &self.input_string) {
                Ok(count) => {
                    self.total_stories = count;
                    self.last_error = None;
                }
                Err(e) => {
                    self.total_stories = 0;
                    self.window_stories.clear();
                    self.window_offset = 0;
                    self.last_error = Some(format!("Search failed: {e}"));
                }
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
        static RE: OnceLock<Regex> = OnceLock::new();
        let re = RE.get_or_init(|| {
            Regex::new(r"Posted On: ([A-Za-z]+) (\d{1,2}), (\d{4}) (\d{1,2}):(\d{2}) UTC").unwrap()
        });
        re.captures(description)
            .and_then(|c| {
                let month = c.get(1)?.as_str();
                let day: u32 = c.get(2)?.as_str().parse().ok()?;
                let year: i32 = c.get(3)?.as_str().parse().ok()?;
                let hour: u32 = c.get(4)?.as_str().parse().ok()?;
                let minute: u32 = c.get(5)?.as_str().parse().ok()?;
                NaiveDateTime::parse_from_str(
                    &format!("{month} {day} {year} {hour}:{minute}"),
                    "%B %e %Y %H:%M",
                )
                .ok()
            })
            .unwrap_or_else(|| chrono::DateTime::from_timestamp(0, 0).unwrap().naive_utc())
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
    use crate::parser::ParsedStory;
    use crate::store::FeedUpdate;
    use chrono::Datelike;
    use tempfile::tempdir;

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

        let single_day = App::extract_date("Posted On: February 5, 2026 9:05 UTC");
        assert_eq!(single_day.year(), 2026);
        assert_eq!(single_day.month(), 2);
        assert_eq!(single_day.day(), 5);

        let bad_day = App::extract_date("Posted On: February 99, 2026 9:05 UTC");
        assert_eq!(bad_day.and_utc().timestamp(), 0);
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

    #[test]
    fn preserves_selected_story_id_when_newer_story_arrives() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("sel.db");
        let mut store = Store::open(&db).unwrap();
        let url = "http://example.com/feed".to_string();
        let fid = store.ensure_feeds(std::slice::from_ref(&url)).unwrap()[0].id;
        store
            .apply_feed_updates(&[FeedUpdate {
                feed_id: fid,
                title: Some("Feed".into()),
                etag: None,
                last_modified: None,
                replace_validators: true,
                generation: None,
                error: None,
                stories: vec![ParsedStory {
                    guid: "alpha".into(),
                    title: "Alpha".into(),
                    link: "http://example.com/alpha".into(),
                    body: "Alpha body".into(),
                    published_at: 100,
                }],
            }])
            .unwrap();

        let mut app = App::from_store(store, vec![url], AppConfig::default(), true).unwrap();
        assert_eq!(app.current_story_summary().unwrap().title, "Alpha");

        // A newer story ("Bravo") arrives in the DB on another connection.
        let mut writer = Store::open(&db).unwrap();
        writer
            .apply_feed_updates(&[FeedUpdate {
                feed_id: fid,
                title: None,
                etag: None,
                last_modified: None,
                replace_validators: false,
                generation: None,
                error: None,
                stories: vec![ParsedStory {
                    guid: "bravo".into(),
                    title: "Bravo".into(),
                    link: "http://example.com/bravo".into(),
                    body: "Bravo body".into(),
                    published_at: 200,
                }],
            }])
            .unwrap();

        app.reload_from_store(false);
        assert_eq!(app.index, 1, "Alpha shifted to index 1");
        assert_eq!(
            app.current_story_summary().unwrap().title,
            "Alpha",
            "selection must stay on Alpha"
        );
        app.toggle_current_read();

        let check = Store::open(&db).unwrap();
        let rows = check.query_stories_window(Some(fid), "", 0, 10).unwrap();
        assert_eq!(rows[0].title, "Bravo");
        assert!(!rows[0].is_read, "Bravo must remain unread");
        assert_eq!(rows[1].title, "Alpha");
        assert!(rows[1].is_read, "Alpha must be marked read");
    }

    #[test]
    fn app_all_feeds_scopes_to_session_urls_only() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("scope.db");
        let mut store = Store::open(&db).unwrap();
        let u1 = "http://old.example/rss".to_string();
        let u2 = "http://active.example/rss".to_string();
        let feeds = store.ensure_feeds(&[u1, u2.clone()]).unwrap();
        store
            .apply_feed_updates(&[
                FeedUpdate {
                    feed_id: feeds[0].id,
                    title: Some("Old".into()),
                    etag: None,
                    last_modified: None,
                    replace_validators: true,
                    generation: None,
                    error: None,
                    stories: vec![ParsedStory {
                        guid: "old1".into(),
                        title: "Old Story".into(),
                        link: "".into(),
                        body: "Old".into(),
                        published_at: 300,
                    }],
                },
                FeedUpdate {
                    feed_id: feeds[1].id,
                    title: Some("Active".into()),
                    etag: None,
                    last_modified: None,
                    replace_validators: true,
                    generation: None,
                    error: None,
                    stories: vec![ParsedStory {
                        guid: "act1".into(),
                        title: "Active Story".into(),
                        link: "".into(),
                        body: "Active".into(),
                        published_at: 100,
                    }],
                },
            ])
            .unwrap();

        let mut app = App::from_store(store, vec![u2], AppConfig::default(), true).unwrap();
        assert_eq!(app.total_stories, 1, "must not leak Old Story");
        assert_eq!(app.current_story_summary().unwrap().title, "Active Story");

        app.mark_active_feed_read();
        let check = Store::open(&db).unwrap();
        let old_rows = check
            .query_stories_window(Some(feeds[0].id), "", 0, 10)
            .unwrap();
        assert!(!old_rows[0].is_read, "Old Story must stay unread");
    }

    #[test]
    fn remote_urls_skips_file_urls() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("file_targets.db");
        let store = Store::open(&db).unwrap();
        let file_url = "file:///tmp/local.xml".to_string();
        let http_url = "http://example.com/feed.xml".to_string();

        let app = App::from_store(
            store,
            vec![file_url, http_url.clone()],
            AppConfig::default(),
            true,
        )
        .unwrap();
        assert_eq!(app.remote_urls(), vec![http_url]);
    }

    #[test]
    fn double_space_keeps_latest_override_until_last_write_finishes() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("double_space.db");
        let mut store = Store::open(&db).unwrap();
        let url = "http://example.com/feed".to_string();
        let fid = store.ensure_feeds(std::slice::from_ref(&url)).unwrap()[0].id;
        store
            .apply_feed_updates(&[FeedUpdate {
                feed_id: fid,
                title: Some("Feed".into()),
                etag: None,
                last_modified: None,
                replace_validators: true,
                generation: None,
                error: None,
                stories: vec![ParsedStory {
                    guid: "1".into(),
                    title: "S1".into(),
                    link: "".into(),
                    body: "b".into(),
                    published_at: 100,
                }],
            }])
            .unwrap();

        let mut app = App::from_store(store, vec![url], AppConfig::default(), true).unwrap();
        app.async_writes = true;
        // Toggle false -> true -> false before any DB write finishes.
        app.toggle_current_read();
        app.toggle_current_read();
        assert_eq!(app.pending_db_writes.len(), 2);
        let op1 = app.pending_db_writes.remove(0);
        let op2 = app.pending_db_writes.remove(0);

        // Simulate DB having committed op1 (true) while op2 (false) is still in flight.
        let writer = Store::open(&db).unwrap();
        let sid = app.current_story_summary().unwrap().id;
        writer.set_story_read(sid, true).unwrap();

        app.handle_db_write_result(op1, Ok(()));
        app.reload_from_store(false);
        assert!(
            !app.current_story_summary().unwrap().is_read,
            "second Space toggle (unread) must stay visible while op2 is in flight"
        );

        app.handle_db_write_result(op2, Ok(()));
        assert!(app.pending_read_overrides.is_empty());
    }

    #[test]
    fn from_store_draws_cached_feed_without_blocking_on_missing_url_under_lock() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("s6_lock.db");
        let cached_url = "http://cached.example/rss".to_string();
        let new_url = "http://new.example/rss".to_string();
        let mut store = Store::open(&db).unwrap();
        let fid = store
            .ensure_feeds(std::slice::from_ref(&cached_url))
            .unwrap()[0]
            .id;
        store
            .apply_feed_updates(&[FeedUpdate {
                feed_id: fid,
                title: Some("Cached".into()),
                etag: None,
                last_modified: None,
                replace_validators: true,
                generation: None,
                error: None,
                stories: vec![ParsedStory {
                    guid: "1".into(),
                    title: "Cached Story".into(),
                    link: "".into(),
                    body: "b".into(),
                    published_at: 100,
                }],
            }])
            .unwrap();
        drop(store);

        let locker = rusqlite::Connection::open(&db).unwrap();
        locker.execute_batch("BEGIN EXCLUSIVE;").unwrap();

        let reader = Store::open(&db).unwrap();
        let t0 = Instant::now();
        let app = App::from_store(
            reader,
            vec![cached_url, new_url.clone()],
            AppConfig::default(),
            true,
        )
        .unwrap();
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "startup blocked under lock: {:?}",
            t0.elapsed()
        );
        assert_eq!(app.total_stories, 1);
        assert_eq!(app.remote_urls().len(), 2);
        let _ = locker.execute_batch("ROLLBACK;");
    }

    #[test]
    fn parse_styled_lines_bounds_2mb_article_and_long_lines() {
        let huge = "a".repeat(2 * 1024 * 1024);
        let start = Instant::now();
        let lines = parse_styled_lines(&huge);
        assert!(start.elapsed().as_millis() < 200);
        assert!(lines.len() > 100, "huge single line must be chunked");
        assert!(lines
            .last()
            .unwrap()
            .to_string()
            .contains("truncated for display"));
    }
}
