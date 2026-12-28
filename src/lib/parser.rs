//! Fast streaming parser for RSS 2.0, RSS 1.0 (RDF), and Atom feeds.
//!
//! Uses `quick-xml` with a strictly O(N) HTML cleaner, XML charset decoding
//! (including `windows-1251`), Atom XHTML preservation, `xml:base` relative
//! link resolution, parse budgets/deadlines, and terminal escape sanitization.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{anyhow, Result};
use chrono::DateTime;
use html_escape::decode_html_entities;
use quick_xml::events::{BytesStart, Event};
use quick_xml::name::ResolveResult;
use quick_xml::NsReader;

use crate::sanitize::{sanitize_text, sanitize_url};

const NS_ATOM: &[u8] = b"http://www.w3.org/2005/Atom";
const NS_RSS1: &[u8] = b"http://purl.org/rss/1.0/";
const NS_RDF: &[u8] = b"http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const NS_DC: &[u8] = b"http://purl.org/dc/elements/1.1/";
const NS_CONTENT: &[u8] = b"http://purl.org/rss/1.0/modules/content/";
const NS_XHTML: &[u8] = b"http://www.w3.org/1999/xhtml";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NsKind {
    None,
    Atom,
    Rss1,
    Rdf,
    Dc,
    Content,
    Xhtml,
    Other,
}

fn classify_ns(res: &ResolveResult<'_>) -> NsKind {
    match res {
        ResolveResult::Unbound => NsKind::None,
        ResolveResult::Bound(ns) => match ns.as_ref() {
            b"" => NsKind::None,
            NS_ATOM => NsKind::Atom,
            NS_RSS1 => NsKind::Rss1,
            NS_RDF => NsKind::Rdf,
            NS_DC => NsKind::Dc,
            NS_CONTENT => NsKind::Content,
            NS_XHTML => NsKind::Xhtml,
            _ => NsKind::Other,
        },
        ResolveResult::Unknown(_) => NsKind::Other,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldKind {
    FeedTitle,
    FeedLink,
    ItemTitle,
    ItemLink,
    ItemGuid,
    ItemDescription,
    ItemContent,
    ItemDate,
    ItemDatePriority,
}

#[derive(Debug, Clone, Copy)]
struct ActiveField {
    kind: FieldKind,
    depth: usize,
}

/// Maximum number of stories parsed from a single feed.
pub const MAX_STORIES_PER_FEED: usize = 25_000;
/// Maximum raw body bytes kept for a single story.
pub const MAX_BODY_BYTES_PER_STORY: usize = 512 * 1024;
/// Maximum raw title/link/guid/date bytes kept for a single field.
pub const MAX_FIELD_BYTES: usize = 4 * 1024;
/// Maximum cumulative parsed story bytes across one feed.
pub const MAX_TOTAL_PARSED_BYTES: usize = 32 * 1024 * 1024;

/// A single parsed story from an RSS or Atom feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedStory {
    /// Stable identifier for deduplication (`guid`, `id`, link, or synthetic hash).
    pub guid: String,
    /// Single-line sanitized title.
    pub title: String,
    /// Sanitized `http://` or `https://` link (empty if absent or unsafe).
    pub link: String,
    /// Multi-line sanitized body with `[B]`/`[I]` markers.
    pub body: String,
    /// Publication timestamp as Unix seconds (0 if unknown).
    pub published_at: i64,
}

/// A parsed feed header and its stories.
#[derive(Debug, Clone)]
pub struct ParsedFeed {
    /// Single-line sanitized feed title.
    pub title: String,
    /// Sanitized feed-level `http://` or `https://` link (empty if absent or unsafe).
    pub link: String,
    /// Parsed stories in feed order.
    pub stories: Vec<ParsedStory>,
    /// True when parsing stopped early due to configured story/byte limits.
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FeedKind {
    Unknown,
    Rss,
    Atom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureTarget {
    Title,
    Description,
    Content,
    FeedTitle,
}

struct RichCapture {
    target: CaptureTarget,
    start_depth: usize,
    is_xhtml: bool,
    buf: String,
    limit: usize,
}

#[derive(Default)]
struct ItemBuf {
    guid: String,
    title: String,
    link: String,
    description: String,
    content: String,
    date: String,
    body_already_formatted: bool,
    title_already_formatted: bool,
    base_url: Option<String>,
}

/// Parses RSS 2.0, RSS 1.0 (RDF), or Atom XML bytes into a [`ParsedFeed`].
pub fn parse_feed(bytes: &[u8]) -> Result<ParsedFeed> {
    parse_feed_with_options(bytes, None, None)
}

/// Parses RSS 2.0, RSS 1.0 (RDF), or Atom XML bytes with an optional base URL and deadline.
pub fn parse_feed_with_options(
    bytes: &[u8],
    base_url: Option<&str>,
    deadline: Option<Instant>,
) -> Result<ParsedFeed> {
    parse_feed_with_cancel(bytes, base_url, deadline, None)
}

/// Parses RSS 2.0, RSS 1.0 (RDF), or Atom XML bytes with optional base URL, deadline, and cancel flag.
pub fn parse_feed_with_cancel(
    bytes: &[u8],
    base_url: Option<&str>,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<ParsedFeed> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(anyhow!("feed parse cancelled"));
    }
    if let Some(dl) = deadline {
        if Instant::now() >= dl {
            return Err(anyhow!("feed parse timed out"));
        }
    }

    let mut reader = NsReader::from_reader(bytes);
    reader.config_mut().trim_text(false);

    let mut buf = Vec::with_capacity(4096);
    let mut kind = FeedKind::Unknown;
    let mut core_ns: Option<NsKind> = None;
    let mut feed_title = String::new();
    let mut feed_link = String::new();
    let mut feed_link_rank = 0u8; // 0 = none, 1 = self, 2 = other, 3 = alternate/default
    let mut stories = Vec::new();
    let mut seen_synth_guids: HashMap<String, usize> = HashMap::new();
    let mut total_bytes = 0usize;
    let mut truncated = false;

    let mut depth = 0usize;
    let mut base_stack: Vec<(usize, String)> = Vec::new();
    if let Some(b) = base_url.and_then(sanitize_url) {
        base_stack.push((0, b));
    }

    let mut root_depth: Option<usize> = None;
    let mut channel_depth: Option<usize> = None;
    let mut item_depth: Option<usize> = None;
    let mut current_field: Option<ActiveField> = None;
    let mut text_buf = String::new();
    let mut text_limit = MAX_FIELD_BYTES;
    let mut item = ItemBuf::default();
    let mut capture: Option<RichCapture> = None;
    let mut events_seen = 0usize;

    loop {
        events_seen += 1;
        if events_seen & 0x3f == 0 {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(anyhow!("feed parse cancelled"));
            }
            if let Some(dl) = deadline {
                if Instant::now() >= dl {
                    return Err(anyhow!("feed parse timed out"));
                }
            }
        }

        let decoder = reader.decoder();
        match reader.read_resolved_event_into(&mut buf) {
            Ok((ns_res, Event::Start(e))) => {
                let ns = classify_ns(&ns_res);
                let local = local_name_lower(e.name().local_name().as_ref());
                let parent_depth = depth;
                depth += 1;

                if let Some(xml_base) = extract_attr(&e, b"xml:base", decoder) {
                    let parent = base_stack.last().map(|(_, s)| s.as_str());
                    if let Some(resolved) = resolve_link(&xml_base, parent) {
                        base_stack.push((depth, resolved));
                    }
                }

                if let Some(cap) = capture.as_mut() {
                    if cap.is_xhtml && matches!(ns, NsKind::None | NsKind::Xhtml) {
                        emit_xhtml_tag(&local, false, &mut cap.buf, cap.limit);
                    }
                    buf.clear();
                    continue;
                }

                if kind == FeedKind::Unknown {
                    match (ns, local.as_str()) {
                        (NsKind::None, "rss") => {
                            kind = FeedKind::Rss;
                            core_ns = Some(NsKind::None);
                            root_depth = Some(depth);
                        }
                        (NsKind::Rdf, "rdf") => {
                            kind = FeedKind::Rss;
                            root_depth = Some(depth);
                        }
                        (NsKind::None | NsKind::Atom, "feed") => {
                            kind = FeedKind::Atom;
                            core_ns = Some(ns);
                            root_depth = Some(depth);
                        }
                        _ => {}
                    }
                    buf.clear();
                    continue;
                }

                let is_core_ns = match core_ns {
                    Some(expected) => ns == expected,
                    None => matches!(ns, NsKind::None | NsKind::Rss1),
                };

                match (kind, item_depth) {
                    (FeedKind::Rss, None) => {
                        if channel_depth.is_none()
                            && root_depth == Some(parent_depth)
                            && is_core_ns
                            && local == "channel"
                        {
                            core_ns.get_or_insert(ns);
                            channel_depth = Some(depth);
                        } else if (channel_depth == Some(parent_depth)
                            || root_depth == Some(parent_depth))
                            && is_core_ns
                            && local == "item"
                        {
                            core_ns.get_or_insert(ns);
                            item_depth = Some(depth);
                            current_field = None;
                            text_buf.clear();
                            item = ItemBuf {
                                base_url: base_stack.last().map(|(_, s)| s.clone()),
                                ..Default::default()
                            };
                        } else if channel_depth == Some(parent_depth) && is_core_ns {
                            let fk = match local.as_str() {
                                "title" => Some(FieldKind::FeedTitle),
                                "link" => Some(FieldKind::FeedLink),
                                _ => None,
                            };
                            if let Some(fk) = fk {
                                current_field = Some(ActiveField { kind: fk, depth });
                                text_buf.clear();
                                text_limit = MAX_FIELD_BYTES;
                            }
                        }
                    }
                    (FeedKind::Rss, Some(id)) if parent_depth == id => {
                        let fk = match (is_core_ns, ns, local.as_str()) {
                            (true, _, "title") => Some(FieldKind::ItemTitle),
                            (true, _, "link") => Some(FieldKind::ItemLink),
                            (true, _, "guid") => Some(FieldKind::ItemGuid),
                            (true, _, "description") => Some(FieldKind::ItemDescription),
                            (_, NsKind::Content, "encoded") => Some(FieldKind::ItemContent),
                            (true, _, "pubdate") => Some(FieldKind::ItemDatePriority),
                            (_, NsKind::Dc, "date") => Some(FieldKind::ItemDate),
                            _ => None,
                        };
                        if let Some(fk) = fk {
                            current_field = Some(ActiveField { kind: fk, depth });
                            text_buf.clear();
                            text_limit = field_limit(fk);
                        }
                    }
                    (FeedKind::Atom, None) if root_depth == Some(parent_depth) && is_core_ns => {
                        match local.as_str() {
                            "entry" => {
                                item_depth = Some(depth);
                                current_field = None;
                                text_buf.clear();
                                item = ItemBuf {
                                    base_url: base_stack.last().map(|(_, s)| s.clone()),
                                    ..Default::default()
                                };
                            }
                            "link" => {
                                let active_base = base_stack.last().map(|(_, s)| s.as_str()).or(
                                    if !feed_link.is_empty() {
                                        Some(feed_link.as_str())
                                    } else {
                                        None
                                    },
                                );
                                if let Some((href, rank)) = extract_atom_feed_link(&e, decoder) {
                                    if rank > feed_link_rank {
                                        if let Some(resolved) = resolve_link(&href, active_base) {
                                            feed_link = resolved;
                                            feed_link_rank = rank;
                                        }
                                    }
                                }
                                current_field = None;
                            }
                            "title" if feed_title.is_empty() => {
                                let is_xhtml = extract_attr(&e, b"type", decoder)
                                    .is_some_and(|t| t.trim().eq_ignore_ascii_case("xhtml"));
                                if is_xhtml {
                                    capture = Some(RichCapture {
                                        target: CaptureTarget::FeedTitle,
                                        start_depth: depth,
                                        is_xhtml: true,
                                        buf: String::new(),
                                        limit: MAX_FIELD_BYTES,
                                    });
                                    current_field = None;
                                } else {
                                    current_field = Some(ActiveField {
                                        kind: FieldKind::FeedTitle,
                                        depth,
                                    });
                                    text_buf.clear();
                                    text_limit = MAX_FIELD_BYTES;
                                }
                            }
                            _ => {}
                        }
                    }
                    (FeedKind::Atom, Some(id)) if parent_depth == id => {
                        match (is_core_ns, ns, local.as_str()) {
                            (true, _, "link") => {
                                let active_base = base_stack.last().map(|(_, s)| s.as_str()).or(
                                    if !feed_link.is_empty() {
                                        Some(feed_link.as_str())
                                    } else {
                                        None
                                    },
                                );
                                if let Some((href, _)) = extract_atom_link(&e, decoder) {
                                    if item.link.is_empty() {
                                        if let Some(resolved) = resolve_link(&href, active_base) {
                                            item.link = resolved;
                                        }
                                    }
                                }
                                current_field = None;
                            }
                            (true, _, "title" | "summary" | "content") => {
                                let is_xhtml = extract_attr(&e, b"type", decoder)
                                    .is_some_and(|t| t.trim().eq_ignore_ascii_case("xhtml"));
                                let (target, fk) = match local.as_str() {
                                    "title" => (CaptureTarget::Title, FieldKind::ItemTitle),
                                    "summary" => {
                                        (CaptureTarget::Description, FieldKind::ItemDescription)
                                    }
                                    _ => (CaptureTarget::Content, FieldKind::ItemContent),
                                };
                                if is_xhtml {
                                    capture = Some(RichCapture {
                                        target,
                                        start_depth: depth,
                                        is_xhtml: true,
                                        buf: String::new(),
                                        limit: field_limit(fk),
                                    });
                                    current_field = None;
                                } else {
                                    current_field = Some(ActiveField { kind: fk, depth });
                                    text_buf.clear();
                                    text_limit = field_limit(fk);
                                }
                            }
                            (true, _, "id") => {
                                current_field = Some(ActiveField {
                                    kind: FieldKind::ItemGuid,
                                    depth,
                                });
                                text_buf.clear();
                                text_limit = MAX_FIELD_BYTES;
                            }
                            (true, _, "published") => {
                                current_field = Some(ActiveField {
                                    kind: FieldKind::ItemDatePriority,
                                    depth,
                                });
                                text_buf.clear();
                                text_limit = MAX_FIELD_BYTES;
                            }
                            (true, _, "updated") | (_, NsKind::Dc, "date") => {
                                current_field = Some(ActiveField {
                                    kind: FieldKind::ItemDate,
                                    depth,
                                });
                                text_buf.clear();
                                text_limit = MAX_FIELD_BYTES;
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            Ok((ns_res, Event::Empty(e))) => {
                let ns = classify_ns(&ns_res);
                let local = local_name_lower(e.name().local_name().as_ref());
                if let Some(cap) = capture.as_mut() {
                    if cap.is_xhtml && matches!(ns, NsKind::None | NsKind::Xhtml) && local == "br" {
                        push_bounded(&mut cap.buf, "\n", cap.limit);
                    }
                    buf.clear();
                    continue;
                }
                if kind == FeedKind::Atom && core_ns == Some(ns) && local == "link" {
                    let parent_base =
                        base_stack
                            .last()
                            .map(|(_, s)| s.as_str())
                            .or(if !feed_link.is_empty() {
                                Some(feed_link.as_str())
                            } else {
                                None
                            });
                    let link_base = extract_attr(&e, b"xml:base", decoder)
                        .and_then(|b| resolve_link(&b, parent_base));
                    let active_base = link_base.as_deref().or(parent_base);
                    if item_depth == Some(depth) {
                        if let Some((href, _)) = extract_atom_link(&e, decoder) {
                            if item.link.is_empty() {
                                if let Some(resolved) = resolve_link(&href, active_base) {
                                    item.link = resolved;
                                }
                            }
                        }
                    } else if item_depth.is_none() && root_depth == Some(depth) {
                        if let Some((href, rank)) = extract_atom_feed_link(&e, decoder) {
                            if rank > feed_link_rank {
                                if let Some(resolved) = resolve_link(&href, active_base) {
                                    feed_link = resolved;
                                    feed_link_rank = rank;
                                }
                            }
                        }
                    }
                }
            }
            Ok((_, Event::Text(e))) => {
                if let Some(cap) = capture.as_mut() {
                    if cap.buf.len() < cap.limit {
                        let decoded = decoder
                            .decode(e.as_ref())
                            .map(|c| c.into_owned())
                            .unwrap_or_else(|_| String::from_utf8_lossy(e.as_ref()).into_owned());
                        if cap.is_xhtml {
                            let unescaped = decode_html_entities(&decoded);
                            let safe = sanitize_text(&unescaped, true);
                            push_bounded(&mut cap.buf, &safe, cap.limit);
                        } else {
                            push_bounded(&mut cap.buf, &decoded, cap.limit);
                        }
                    }
                } else if current_field.is_some() && text_buf.len() < text_limit {
                    let decoded = decoder
                        .decode(e.as_ref())
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(e.as_ref()).into_owned());
                    push_bounded(&mut text_buf, &decoded, text_limit);
                }
            }
            Ok((_, Event::CData(e))) => {
                if let Some(cap) = capture.as_mut() {
                    if cap.buf.len() < cap.limit {
                        let decoded = decoder
                            .decode(e.as_ref())
                            .map(|c| c.into_owned())
                            .unwrap_or_else(|_| String::from_utf8_lossy(e.as_ref()).into_owned());
                        if cap.is_xhtml {
                            let safe = sanitize_text(&decoded, true);
                            push_bounded(&mut cap.buf, &safe, cap.limit);
                        } else {
                            push_bounded(&mut cap.buf, &decoded, cap.limit);
                        }
                    }
                } else if current_field.is_some() && text_buf.len() < text_limit {
                    let decoded = decoder
                        .decode(e.as_ref())
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(e.as_ref()).into_owned());
                    push_bounded(&mut text_buf, &decoded, text_limit);
                }
            }
            Ok((ns_res, Event::End(e))) => {
                let ns = classify_ns(&ns_res);
                let local = local_name_lower(e.name().local_name().as_ref());
                let ending_depth = depth;
                depth = depth.saturating_sub(1);

                if let Some(cap) = capture.as_mut() {
                    if ending_depth == cap.start_depth {
                        let finished = capture.take().unwrap();
                        let val = if finished.is_xhtml {
                            normalize_multiline(&finished.buf)
                        } else {
                            finished.buf
                        };
                        match finished.target {
                            CaptureTarget::Title => {
                                item.title =
                                    collapse_spaces_single_line(&sanitize_text(&val, false));
                                item.title_already_formatted = finished.is_xhtml;
                            }
                            CaptureTarget::Description => {
                                if item.description.is_empty() {
                                    item.description = val;
                                    if item.content.is_empty() {
                                        item.body_already_formatted = finished.is_xhtml;
                                    }
                                }
                            }
                            CaptureTarget::Content => {
                                item.content = val;
                                item.body_already_formatted = finished.is_xhtml;
                            }
                            CaptureTarget::FeedTitle => {
                                if feed_title.is_empty() {
                                    feed_title =
                                        collapse_spaces_single_line(&sanitize_text(&val, false));
                                }
                            }
                        }
                    } else if cap.is_xhtml && matches!(ns, NsKind::None | NsKind::Xhtml) {
                        emit_xhtml_tag(&local, true, &mut cap.buf, cap.limit);
                    }
                    if base_stack.last().is_some_and(|(d, _)| *d == ending_depth) {
                        base_stack.pop();
                    }
                    buf.clear();
                    continue;
                }

                if current_field.is_some_and(|f| f.depth == ending_depth) {
                    let fk = current_field.take().unwrap().kind;
                    match fk {
                        FieldKind::FeedTitle => {
                            if feed_title.is_empty() {
                                feed_title = clean_single_line(&text_buf);
                            }
                            text_buf.clear();
                        }
                        FieldKind::FeedLink => {
                            if feed_link.is_empty() {
                                let active_base = base_stack.last().map(|(_, s)| s.as_str());
                                if let Some(resolved) = resolve_link(&text_buf, active_base) {
                                    feed_link = resolved;
                                }
                            }
                            text_buf.clear();
                        }
                        FieldKind::ItemTitle => {
                            item.title = std::mem::take(&mut text_buf);
                            item.title_already_formatted = false;
                        }
                        FieldKind::ItemLink => {
                            item.link = std::mem::take(&mut text_buf);
                        }
                        FieldKind::ItemGuid => {
                            item.guid = std::mem::take(&mut text_buf);
                        }
                        FieldKind::ItemDescription => {
                            if item.description.is_empty() {
                                item.description = std::mem::take(&mut text_buf);
                            } else {
                                text_buf.clear();
                            }
                        }
                        FieldKind::ItemContent => {
                            item.content = std::mem::take(&mut text_buf);
                            item.body_already_formatted = false;
                        }
                        FieldKind::ItemDatePriority => {
                            item.date = std::mem::take(&mut text_buf);
                        }
                        FieldKind::ItemDate => {
                            if item.date.is_empty() {
                                item.date = std::mem::take(&mut text_buf);
                            } else {
                                text_buf.clear();
                            }
                        }
                    }
                }

                if item_depth == Some(ending_depth) {
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Err(anyhow!("feed parse cancelled"));
                    }
                    if let Some(dl) = deadline {
                        if Instant::now() >= dl {
                            return Err(anyhow!("feed parse timed out"));
                        }
                    }
                    if stories.len() < MAX_STORIES_PER_FEED && total_bytes < MAX_TOTAL_PARSED_BYTES
                    {
                        let active_base = item
                            .base_url
                            .as_deref()
                            .or_else(|| base_stack.last().map(|(_, s)| s.as_str()))
                            .or(if !feed_link.is_empty() {
                                Some(feed_link.as_str())
                            } else {
                                None
                            });
                        let story = finalize_item(&item, active_base, &mut seen_synth_guids);
                        total_bytes = total_bytes
                            .saturating_add(story.title.len())
                            .saturating_add(story.body.len())
                            .saturating_add(story.link.len());
                        stories.push(story);
                        item_depth = None;
                        current_field = None;
                        text_buf.clear();
                    } else {
                        truncated = true;
                        if base_stack.last().is_some_and(|(d, _)| *d == ending_depth) {
                            base_stack.pop();
                        }
                        break;
                    }
                } else if channel_depth == Some(ending_depth) {
                    channel_depth = None;
                } else if root_depth == Some(ending_depth) {
                    root_depth = None;
                }

                if base_stack.last().is_some_and(|(d, _)| *d == ending_depth) {
                    base_stack.pop();
                }
            }
            Ok((_, Event::Eof)) => {
                if kind != FeedKind::Unknown
                    && (item_depth.is_some()
                        || channel_depth.is_some()
                        || depth > 0
                        || capture.is_some())
                {
                    return Err(anyhow!("unexpected EOF: incomplete XML document"));
                }
                break;
            }
            Err(e) => {
                return Err(anyhow!("XML parse error: {e}"));
            }
            _ => {}
        }
        buf.clear();
    }

    if let Some(dl) = deadline {
        if Instant::now() >= dl {
            return Err(anyhow!("feed parse timed out"));
        }
    }

    if kind == FeedKind::Unknown {
        return Err(anyhow!("Unknown feed format (not RSS or Atom)"));
    }

    Ok(ParsedFeed {
        title: feed_title,
        link: feed_link,
        stories,
        truncated,
    })
}

fn field_limit(fk: FieldKind) -> usize {
    match fk {
        FieldKind::ItemDescription | FieldKind::ItemContent => MAX_BODY_BYTES_PER_STORY,
        _ => MAX_FIELD_BYTES,
    }
}

fn push_bounded(buf: &mut String, s: &str, limit: usize) {
    if buf.len() >= limit {
        return;
    }
    let remaining = limit - buf.len();
    if s.len() <= remaining {
        buf.push_str(s);
    } else {
        let mut end = remaining;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        buf.push_str(&s[..end]);
    }
}

fn local_name_lower(name: &[u8]) -> String {
    let slice = match name.iter().rposition(|&b| b == b':') {
        Some(pos) => &name[pos + 1..],
        None => name,
    };
    String::from_utf8_lossy(slice).to_ascii_lowercase()
}

fn extract_attr(
    e: &BytesStart<'_>,
    target_key: &[u8],
    decoder: quick_xml::Decoder,
) -> Option<String> {
    for attr in e.attributes().flatten() {
        if attr.key.as_ref() == target_key {
            return attr
                .decode_and_unescape_value(decoder)
                .ok()
                .map(|v| v.into_owned());
        }
    }
    None
}

fn extract_atom_link(e: &BytesStart<'_>, decoder: quick_xml::Decoder) -> Option<(String, bool)> {
    let href = extract_attr(e, b"href", decoder)?;
    let rel = extract_attr(e, b"rel", decoder);
    match rel.as_deref() {
        None | Some("alternate") => Some((href, true)),
        _ => None,
    }
}

fn extract_atom_feed_link(e: &BytesStart<'_>, decoder: quick_xml::Decoder) -> Option<(String, u8)> {
    let href = extract_attr(e, b"href", decoder)?;
    let rel = extract_attr(e, b"rel", decoder);
    match rel.as_deref() {
        None | Some("alternate") => Some((href, 3)),
        Some("self") => Some((href, 2)),
        _ => Some((href, 1)),
    }
}

fn has_uri_scheme(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    for c in chars {
        if c == ':' {
            return true;
        }
        if !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
            return false;
        }
    }
    false
}

fn resolve_link(raw: &str, base: Option<&str>) -> Option<String> {
    let cleaned = sanitize_text(raw, false);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(direct) = sanitize_url(trimmed) {
        return Some(direct);
    }
    if has_uri_scheme(trimmed) {
        return None;
    }
    let base_url = reqwest::Url::parse(base?).ok()?;
    let joined = base_url.join(trimmed).ok()?;
    sanitize_url(joined.as_str())
}

fn fnv1a_64(parts: &[&str]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for &b in part.as_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn finalize_item(
    item: &ItemBuf,
    base_url: Option<&str>,
    seen_synth_guids: &mut HashMap<String, usize>,
) -> ParsedStory {
    let use_content = !item.content.trim().is_empty();
    let raw_body = if use_content {
        &item.content
    } else if !item.description.trim().is_empty() {
        &item.description
    } else if !item.title.trim().is_empty() {
        &item.title
    } else {
        "No Description"
    };

    let body =
        if item.body_already_formatted && (use_content || !item.description.trim().is_empty()) {
            normalize_multiline(&sanitize_text(raw_body, true))
        } else {
            clean_html(raw_body)
        };

    let title = if !item.title.trim().is_empty() {
        if item.title_already_formatted {
            collapse_spaces_single_line(&sanitize_text(&item.title, false))
        } else {
            clean_single_line(&item.title)
        }
    } else {
        clean_single_line(raw_body)
    };

    let link = resolve_link(&item.link, base_url).unwrap_or_default();

    let guid = if !item.guid.trim().is_empty() {
        sanitize_text(item.guid.trim(), false)
    } else if !link.is_empty() {
        link.clone()
    } else {
        let base_synth = format!(
            "synth:{:016x}",
            fnv1a_64(&[&title, &body, item.date.trim()])
        );
        let count = seen_synth_guids.entry(base_synth.clone()).or_insert(0);
        *count += 1;
        if *count == 1 {
            base_synth
        } else {
            format!("{base_synth}#{count}")
        }
    };

    let published_at = parse_timestamp(item.date.trim())
        .unwrap_or_else(|| crate::app::App::extract_date(&body).and_utc().timestamp());

    ParsedStory {
        guid,
        title: if title.is_empty() {
            "No Title".to_string()
        } else {
            title
        },
        link,
        body,
        published_at,
    }
}

/// Parses RFC 2822 or RFC 3339 timestamps into Unix seconds.
pub fn parse_timestamp(s: &str) -> Option<i64> {
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(s) {
        return Some(dt.timestamp());
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp());
    }
    None
}

/// Single-line sanitized text with collapsed whitespace.
pub fn clean_single_line(s: &str) -> String {
    let cleaned = clean_html(s);
    let flat = sanitize_text(&cleaned, false);
    collapse_spaces_single_line(&flat)
}

fn emit_xhtml_tag(name: &str, is_close: bool, out: &mut String, limit: usize) {
    let marker = match name {
        "br" => "\n",
        "p" => {
            if is_close {
                "\n"
            } else {
                "\n\n"
            }
        }
        "div" => "\n",
        "li" => {
            if is_close {
                "\n"
            } else {
                "\n- "
            }
        }
        "h1" | "h2" | "h3" => {
            if is_close {
                "\n\n"
            } else {
                ""
            }
        }
        "b" | "strong" => {
            if is_close {
                "[/B]"
            } else {
                "[B]"
            }
        }
        "i" | "em" => {
            if is_close {
                "[/I]"
            } else {
                "[I]"
            }
        }
        _ => "",
    };
    if !marker.is_empty() {
        push_bounded(out, marker, limit);
    }
}

fn emit_html_tag(tag_raw: &str, out: &mut String) {
    let tag = tag_raw.trim();
    let is_close = tag.starts_with('/');
    let name_part = if is_close { tag[1..].trim_start() } else { tag };
    let name_end = name_part
        .find(|c: char| c.is_ascii_whitespace() || c == '/')
        .unwrap_or(name_part.len());
    let name = &name_part[..name_end];

    if name.eq_ignore_ascii_case("br") {
        out.push('\n');
    } else if name.eq_ignore_ascii_case("p") {
        if is_close {
            out.push('\n');
        } else {
            out.push_str("\n\n");
        }
    } else if name.eq_ignore_ascii_case("div") {
        out.push('\n');
    } else if name.eq_ignore_ascii_case("li") {
        if is_close {
            out.push('\n');
        } else {
            out.push_str("\n- ");
        }
    } else if is_close
        && (name.eq_ignore_ascii_case("h1")
            || name.eq_ignore_ascii_case("h2")
            || name.eq_ignore_ascii_case("h3"))
    {
        out.push_str("\n\n");
    } else if name.eq_ignore_ascii_case("b") || name.eq_ignore_ascii_case("strong") {
        out.push_str(if is_close { "[/B]" } else { "[B]" });
    } else if name.eq_ignore_ascii_case("i") || name.eq_ignore_ascii_case("em") {
        out.push_str(if is_close { "[/I]" } else { "[I]" });
    }
}

/// Strictly O(N) single-pass HTML cleaner and terminal sanitizer (no regex).
pub fn clean_html(s: &str) -> String {
    let decoded = decode_html_entities(s);
    let safe = sanitize_text(&decoded, true);

    let mut out = String::with_capacity(safe.len());
    let bytes = safe.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            let mut j = i + 1;
            let mut found_gt = None;
            let mut found_lt = None;
            while j < bytes.len() {
                match bytes[j] {
                    b'>' => {
                        found_gt = Some(j);
                        break;
                    }
                    b'<' => {
                        found_lt = Some(j);
                        break;
                    }
                    _ => j += 1,
                }
            }
            if let Some(end) = found_gt {
                emit_html_tag(&safe[i + 1..end], &mut out);
                i = end + 1;
                continue;
            } else if let Some(next_lt) = found_lt {
                out.push_str(&safe[i..next_lt]);
                i = next_lt;
                continue;
            } else {
                out.push_str(&safe[i..]);
                break;
            }
        }
        let start = i;
        while i < bytes.len() && bytes[i] != b'<' {
            i += 1;
        }
        out.push_str(&safe[start..i]);
    }

    normalize_multiline(&out)
}

fn collapse_spaces_single_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn normalize_multiline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank_run = 0usize;

    for raw_line in s.split('\n') {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            if !out.is_empty() && blank_run < 1 {
                out.push('\n');
                blank_run += 1;
            }
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        blank_run = 0;
        let mut prev_space = false;
        for ch in trimmed.chars() {
            if ch.is_whitespace() {
                if !prev_space {
                    out.push(' ');
                    prev_space = true;
                }
            } else {
                out.push(ch);
                prev_space = false;
            }
        }
    }
    while out.ends_with('\n') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rss2_atom_and_rss1_rdf() {
        let rss2 = br#"<?xml version="1.0"?><rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/"><channel><title>R2</title><link>http://a.example/</link><item><guid>g1</guid><title>T1</title><link>http://a.example/1</link><pubDate>Mon, 01 Jan 2024 00:00:00 GMT</pubDate><description>short</description><content:encoded><![CDATA[<p>Full <b>body</b></p>]]></content:encoded></item></channel></rss>"#;
        let p = parse_feed(rss2).unwrap();
        assert_eq!(p.title, "R2");
        assert_eq!(p.link, "http://a.example/");
        assert_eq!(p.stories.len(), 1);
        assert_eq!(p.stories[0].body, "Full [B]body[/B]");
        assert_eq!(p.stories[0].published_at, 1704067200);

        let atom = br#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"><title>AT</title><link href="https://b.example/"/><entry><id>e1</id><title>A1</title><link href="https://b.example/1"/><updated>2024-01-01T00:00:00Z</updated><content type="html">&lt;p&gt;Hi&lt;/p&gt;</content></entry></feed>"#;
        let p = parse_feed(atom).unwrap();
        assert_eq!(p.title, "AT");
        assert_eq!(p.link, "https://b.example/");
        assert_eq!(p.stories[0].guid, "e1");
        assert_eq!(p.stories[0].link, "https://b.example/1");
        assert_eq!(p.stories[0].body, "Hi");

        let rdf = br#"<?xml version="1.0"?><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns="http://purl.org/rss/1.0/" xmlns:dc="http://purl.org/dc/elements/1.1/"><channel><title>RDF</title><link>http://c.example/</link></channel><item><title>Rdf1</title><link>http://c.example/1</link><dc:date>2024-01-01T00:00:00Z</dc:date><description>Desc</description></item></rdf:RDF>"#;
        let p = parse_feed(rdf).unwrap();
        assert_eq!(p.title, "RDF");
        assert_eq!(p.link, "http://c.example/");
        assert_eq!(p.stories.len(), 1);
        assert_eq!(p.stories[0].title, "Rdf1");
        assert_eq!(p.stories[0].published_at, 1704067200);
    }

    #[test]
    fn preserves_atom_xhtml_body_and_resolves_relative_links_with_xml_base() {
        let atom = br#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xml:base="https://example.org/blog/">
  <title>XHTML Feed</title>
  <link rel="alternate" href="index.html"/>
  <entry xml:base="2026/">
    <id>urn:xhtml:1</id>
    <title>XHTML Article</title>
    <link href="post.html"/>
    <updated>2026-01-01T00:00:00Z</updated>
    <content type="xhtml">
      <div xmlns="http://www.w3.org/1999/xhtml">
        <p>Hello <b>world</b> &amp; 1 &lt; 2</p>
        <p>Second paragraph<br/>next line</p>
      </div>
    </content>
  </entry>
</feed>"#;
        let p = parse_feed(atom).unwrap();
        assert_eq!(p.link, "https://example.org/blog/index.html");
        assert_eq!(p.stories.len(), 1);
        assert_eq!(p.stories[0].link, "https://example.org/blog/2026/post.html");
        assert_eq!(
            p.stories[0].body,
            "Hello [B]world[/B] & 1 < 2\n\nSecond paragraph\nnext line"
        );
    }

    #[test]
    fn decodes_windows_1251_text_and_cdata() {
        let mut xml = b"<?xml version=\"1.0\" encoding=\"windows-1251\"?><rss><channel><title>\xcf\xf0\xe8\xe2\xe5\xf2</title><item><guid>1</guid><title>\xcc\xe8\xf0</title><description><![CDATA[\xd2\xe5\xea\xf1\xf2]]></description></item></channel></rss>".to_vec();
        let p = parse_feed(&xml).unwrap();
        assert_eq!(p.title, "Привет");
        assert_eq!(p.stories[0].title, "Мир");
        assert_eq!(p.stories[0].body, "Текст");
        xml.clear();
    }

    #[test]
    fn duplicate_titles_without_guid_or_link_do_not_collapse() {
        let rss = br#"<?xml version="1.0"?><rss version="2.0"><channel><title>Dup</title>
            <item><title>Same Title</title><description>Body A</description></item>
            <item><title>Same Title</title><description>Body B</description></item>
            <item><title>Same Title</title><description>Body A</description></item>
        </channel></rss>"#;
        let p = parse_feed(rss).unwrap();
        assert_eq!(p.stories.len(), 3);
        assert_ne!(p.stories[0].guid, p.stories[1].guid);
        assert_ne!(p.stories[0].guid, p.stories[2].guid);
        assert_ne!(p.stories[1].guid, p.stories[2].guid);
    }

    #[test]
    fn clean_html_is_linear_on_unclosed_angle_brackets() {
        let input = "<".repeat(256 * 1024);
        let start = Instant::now();
        let out = clean_html(&input);
        let elapsed = start.elapsed();
        assert_eq!(out.len(), 256 * 1024);
        assert!(
            elapsed.as_millis() < 200,
            "clean_html took too long: {elapsed:?}"
        );

        let mixed = format!("{}<b>ok</b>", "<".repeat(64 * 1024));
        let out_mixed = clean_html(&mixed);
        assert!(out_mixed.ends_with("[B]ok[/B]"));
    }

    #[test]
    fn clean_html_strips_escapes_and_preserves_formatting() {
        let input = "<p>Hello <b>World</b></p><br/>This is a <i>test</i> \x1b[31mred.";
        let cleaned = clean_html(input);
        assert_eq!(cleaned, "Hello [B]World[/B]\n\nThis is a [I]test[/I] red.");
    }

    #[test]
    fn parse_respects_cancel_flag() {
        let mut buf =
            br#"<?xml version="1.0"?><rss version="2.0"><channel><title>T</title>"#.to_vec();
        for i in 0..200 {
            buf.extend_from_slice(
                format!("<item><guid>{i}</guid><title>Item {i}</title></item>").as_bytes(),
            );
        }
        buf.extend_from_slice(b"</channel></rss>");
        let cancel = AtomicBool::new(true);
        let err = parse_feed_with_cancel(&buf, None, None, Some(&cancel)).unwrap_err();
        assert!(err.to_string().contains("cancelled"));
    }

    #[test]
    fn parse_respects_deadline() {
        let rss = br#"<?xml version="1.0"?><rss version="2.0"><channel><title>T</title>"#.to_vec();
        let mut buf = rss;
        for i in 0..500 {
            buf.extend_from_slice(
                format!("<item><guid>{i}</guid><title>Item {i}</title></item>").as_bytes(),
            );
        }
        buf.extend_from_slice(b"</channel></rss>");
        let expired = Instant::now();
        assert!(parse_feed_with_options(&buf, None, Some(expired)).is_err());
    }

    #[test]
    fn nested_and_foreign_namespace_elements_do_not_replace_fields() {
        struct Case {
            name: &'static str,
            xml: &'static [u8],
            feed_title: &'static str,
            feed_link: &'static str,
            stories: &'static [(&'static str, &'static str, &'static str, &'static str, i64)],
        }

        let cases = [
            Case {
                name: "atom_source_does_not_overwrite_entry_id_or_title",
                xml: br#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom">
                    <title>Feed</title><link href="https://a.example/"/>
                    <entry>
                        <id>e1</id><title>Story One</title><link href="https://a.example/1"/>
                        <source><id>shared-src</id><title>Src Title</title><link href="https://src.example/"/></source>
                        <summary>Body 1</summary>
                    </entry>
                    <entry>
                        <id>e2</id><title>Story Two</title><link href="https://a.example/2"/>
                        <source><id>shared-src</id><title>Src Title</title><link href="https://src.example/"/></source>
                        <summary>Body 2</summary>
                    </entry>
                </feed>"#,
                feed_title: "Feed",
                feed_link: "https://a.example/",
                stories: &[
                    ("e1", "Story One", "https://a.example/1", "Body 1", 0),
                    ("e2", "Story Two", "https://a.example/2", "Body 2", 0),
                ],
            },
            Case {
                name: "rss_channel_image_does_not_become_feed_title_or_link",
                xml: br#"<?xml version="1.0"?><rss version="2.0"><channel>
                    <image><title>Logo</title><link>http://img.example/</link><url>http://img.example/a.png</url></image>
                    <title>Real Feed</title><link>http://feed.example/</link>
                    <item><guid>1</guid><title>Item 1</title><link>http://feed.example/1</link><description>D1</description></item>
                </channel></rss>"#,
                feed_title: "Real Feed",
                feed_link: "http://feed.example/",
                stories: &[("1", "Item 1", "http://feed.example/1", "D1", 0)],
            },
            Case {
                name: "rss_media_title_and_atom_link_do_not_clobber_item",
                xml: br#"<?xml version="1.0"?><rss version="2.0"
                    xmlns:media="http://search.yahoo.com/mrss/"
                    xmlns:atom="http://www.w3.org/2005/Atom">
                    <channel><title>R</title><link>http://r.example/</link>
                        <atom:link href="http://r.example/self" rel="self"/>
                        <item>
                            <guid>g1</guid>
                            <title>Real Title</title>
                            <media:title>Media Title</media:title>
                            <media:description>Media Desc</media:description>
                            <link>http://r.example/1</link>
                            <atom:link href="http://other.example/x" rel="self"/>
                            <description>Real Desc</description>
                        </item>
                    </channel></rss>"#,
                feed_title: "R",
                feed_link: "http://r.example/",
                stories: &[("g1", "Real Title", "http://r.example/1", "Real Desc", 0)],
            },
            Case {
                name: "rss_media_without_xmlns_ignored",
                xml: br#"<?xml version="1.0"?><rss version="2.0"><channel>
                    <title>R</title><link>http://r.example/</link>
                    <item><guid>g1</guid><title>Real</title><media:title>Bad</media:title>
                        <link>http://r.example/1</link><atom:link href="http://bad/"/><description>D</description></item>
                </channel></rss>"#,
                feed_title: "R",
                feed_link: "http://r.example/",
                stories: &[("g1", "Real", "http://r.example/1", "D", 0)],
            },
            Case {
                name: "prefixed_atom_feed_parses_all_fields",
                xml: br#"<?xml version="1.0"?><a:feed xmlns:a="http://www.w3.org/2005/Atom">
                    <a:title>Prefixed Atom</a:title>
                    <a:link href="https://p.example/"/>
                    <a:entry>
                        <a:id>p1</a:id>
                        <a:title>Prefixed Entry</a:title>
                        <a:link href="https://p.example/1"/>
                        <a:updated>2024-01-01T00:00:00Z</a:updated>
                        <a:source><a:id>ignored</a:id><a:title>Ignored</a:title></a:source>
                        <a:content type="html">&lt;p&gt;Hello&lt;/p&gt;</a:content>
                    </a:entry>
                </a:feed>"#,
                feed_title: "Prefixed Atom",
                feed_link: "https://p.example/",
                stories: &[(
                    "p1",
                    "Prefixed Entry",
                    "https://p.example/1",
                    "Hello",
                    1704067200,
                )],
            },
            Case {
                name: "arbitrary_extension_prefixes_resolve_by_uri",
                xml: br#"<?xml version="1.0"?><rss version="2.0"
                    xmlns:c="http://purl.org/rss/1.0/modules/content/"
                    xmlns:d="http://purl.org/dc/elements/1.1/">
                    <channel><title>Ext</title><link>http://e.example/</link>
                        <item><guid>x1</guid><title>T</title><link>http://e.example/1</link>
                            <d:date>2024-01-01T00:00:00Z</d:date>
                            <description>short</description>
                            <c:encoded><![CDATA[<p>Full</p>]]></c:encoded>
                        </item>
                    </channel></rss>"#,
                feed_title: "Ext",
                feed_link: "http://e.example/",
                stories: &[("x1", "T", "http://e.example/1", "Full", 1704067200)],
            },
            Case {
                name: "wrong_namespace_for_encoded_and_date_ignored",
                xml: br#"<?xml version="1.0"?><rss version="2.0"
                    xmlns:fake="http://example.invalid/ns">
                    <channel><title>Fake</title><link>http://f.example/</link>
                        <item><guid>f1</guid><title>T</title><link>http://f.example/1</link>
                            <fake:date>2024-01-01T00:00:00Z</fake:date>
                            <description>Real</description>
                            <fake:encoded>Bad</fake:encoded>
                        </item>
                    </channel></rss>"#,
                feed_title: "Fake",
                feed_link: "http://f.example/",
                stories: &[("f1", "T", "http://f.example/1", "Real", 0)],
            },
            Case {
                name: "prefixed_atom_ignores_unqualified_id_and_title",
                xml: br#"<?xml version="1.0"?><a:feed xmlns:a="http://www.w3.org/2005/Atom">
                    <a:title>Prefixed Feed</a:title>
                    <title>Unqualified Feed Title</title>
                    <a:link href="https://p.example/"/>
                    <a:entry>
                        <a:id>entry-1</a:id>
                        <id>shared-unqualified</id>
                        <a:title>First</a:title>
                        <title>Wrong</title>
                        <a:link href="https://p.example/1"/>
                        <a:summary>Body 1</a:summary>
                    </a:entry>
                    <a:entry>
                        <a:id>entry-2</a:id>
                        <id>shared-unqualified</id>
                        <a:title>Second</a:title>
                        <title>Wrong</title>
                        <a:link href="https://p.example/2"/>
                        <a:summary>Body 2</a:summary>
                    </a:entry>
                </a:feed>"#,
                feed_title: "Prefixed Feed",
                feed_link: "https://p.example/",
                stories: &[
                    ("entry-1", "First", "https://p.example/1", "Body 1", 0),
                    ("entry-2", "Second", "https://p.example/2", "Body 2", 0),
                ],
            },
        ];

        for c in cases {
            let parsed = parse_feed(c.xml)
                .unwrap_or_else(|e| panic!("case {} failed to parse: {e}", c.name));
            assert_eq!(parsed.title, c.feed_title, "case {} feed_title", c.name);
            assert_eq!(parsed.link, c.feed_link, "case {} feed_link", c.name);
            assert_eq!(parsed.stories.len(), c.stories.len(), "case {} len", c.name);
            for (got, exp) in parsed.stories.iter().zip(c.stories.iter()) {
                assert_eq!(got.guid, exp.0, "case {} guid", c.name);
                assert_eq!(got.title, exp.1, "case {} title", c.name);
                assert_eq!(got.link, exp.2, "case {} link", c.name);
                assert_eq!(got.body, exp.3, "case {} body", c.name);
                assert_eq!(got.published_at, exp.4, "case {} date", c.name);
            }
        }
    }

    #[test]
    fn mismatched_closing_tag_is_rejected() {
        let bad = br#"<?xml version="1.0"?><rss version="2.0"><channel><title>T</title><item><guid>1</guid><title>Hi</wrong></item></channel></rss>"#;
        assert!(parse_feed(bad).is_err());
    }

    #[test]
    fn falls_back_to_upwork_posted_on_date_in_description() {
        let rss = br#"<?xml version="1.0"?><rss version="2.0"><channel><title>Jobs</title>
            <item><guid>u1</guid><title>Rust job</title>
            <description>Posted On: February 05, 2026 14:30 UTC&#10;Budget: $250</description>
            </item></channel></rss>"#;
        let p = parse_feed(rss).unwrap();
        assert_eq!(p.stories[0].published_at, 1_770_301_800);
    }

    #[test]
    fn exact_max_story_count_is_not_truncated() {
        use std::fmt::Write as _;
        let mut xml = String::from(
            r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Exact</title>"#,
        );
        for i in 0..MAX_STORIES_PER_FEED {
            let _ = write!(xml, "<item><guid>{i}</guid><title>S{i}</title></item>");
        }
        xml.push_str("</channel></rss>");
        let exact = parse_feed(xml.as_bytes()).unwrap();
        assert_eq!(exact.stories.len(), MAX_STORIES_PER_FEED);
        assert!(!exact.truncated);

        xml.truncate(xml.len() - "</channel></rss>".len());
        xml.push_str("<item><guid>extra</guid><title>Extra</title></item></channel></rss>");
        let over = parse_feed(xml.as_bytes()).unwrap();
        assert_eq!(over.stories.len(), MAX_STORIES_PER_FEED);
        assert!(over.truncated);
    }
}
