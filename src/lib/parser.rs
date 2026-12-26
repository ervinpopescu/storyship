//! Fast streaming parser for RSS 2.0, RSS 1.0 (RDF), and Atom feeds.
//!
//! Uses `quick-xml` with a single-pass HTML cleaner (no regex compilation per item)
//! and sanitizes all text and URLs through [`crate::sanitize`].

use anyhow::{anyhow, Result};
use chrono::DateTime;
use html_escape::decode_html_entities;
use quick_xml::events::Event;
use quick_xml::Reader;

use crate::sanitize::{sanitize_text, sanitize_url};

/// A single parsed story from an RSS or Atom feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedStory {
    /// Stable identifier for deduplication (`guid`, `id`, or fallback link/title).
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

/// A parsed feed title and its stories.
#[derive(Debug, Clone)]
pub struct ParsedFeed {
    /// Single-line sanitized feed title.
    pub title: String,
    /// Parsed stories in feed order.
    pub stories: Vec<ParsedStory>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FeedKind {
    Unknown,
    Rss,
    Atom,
}

#[derive(Default)]
struct ItemBuf {
    guid: String,
    title: String,
    link: String,
    description: String,
    content: String,
    date: String,
}

/// Parses RSS 2.0, RSS 1.0 (RDF), or Atom XML bytes into a [`ParsedFeed`].
pub fn parse_feed(bytes: &[u8]) -> Result<ParsedFeed> {
    let mut reader = Reader::from_reader(bytes);
    reader.config_mut().trim_text(false);
    // Allow slightly malformed feeds without failing on missing end tags or entities.
    reader.config_mut().check_end_names = false;

    let mut buf = Vec::with_capacity(4096);
    let mut kind = FeedKind::Unknown;
    let mut feed_title = String::new();
    let mut stories = Vec::new();

    let mut in_item = false;
    let mut in_channel = false;
    let mut current_tag = String::new();
    let mut text_buf = String::new();
    let mut item = ItemBuf::default();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let local = local_name_lower(e.name().as_ref());
                if kind == FeedKind::Unknown {
                    match local.as_str() {
                        "rss" | "rdf" => kind = FeedKind::Rss,
                        "feed" => kind = FeedKind::Atom,
                        _ => {}
                    }
                }
                match local.as_str() {
                    "channel" if kind == FeedKind::Rss => in_channel = true,
                    "item" if kind == FeedKind::Rss => {
                        in_item = true;
                        item = ItemBuf::default();
                    }
                    "entry" if kind == FeedKind::Atom => {
                        in_item = true;
                        item = ItemBuf::default();
                    }
                    "link" if kind == FeedKind::Atom && in_item => {
                        if let Some(href) = extract_atom_link(&e, reader.decoder()) {
                            if item.link.is_empty() {
                                item.link = href;
                            }
                        }
                        current_tag.clear();
                    }
                    _ => {
                        current_tag = local;
                        text_buf.clear();
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                let local = local_name_lower(e.name().as_ref());
                if kind == FeedKind::Atom && in_item && local == "link" {
                    if let Some(href) = extract_atom_link(&e, reader.decoder()) {
                        if item.link.is_empty() {
                            item.link = href;
                        }
                    }
                }
            }
            Ok(Event::Text(e)) => {
                if !current_tag.is_empty() {
                    if let Ok(t) = e.unescape() {
                        text_buf.push_str(&t);
                    } else if let Ok(raw) = std::str::from_utf8(e.as_ref()) {
                        text_buf.push_str(raw);
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if !current_tag.is_empty() {
                    text_buf.push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            Ok(Event::End(e)) => {
                let local = local_name_lower(e.name().as_ref());
                if in_item {
                    match local.as_str() {
                        "item" | "entry" => {
                            stories.push(finalize_item(&item));
                            in_item = false;
                            current_tag.clear();
                            text_buf.clear();
                        }
                        "title" if current_tag == "title" => {
                            item.title = std::mem::take(&mut text_buf);
                            current_tag.clear();
                        }
                        "link" if current_tag == "link" && kind == FeedKind::Rss => {
                            item.link = std::mem::take(&mut text_buf);
                            current_tag.clear();
                        }
                        "guid" | "id" if current_tag == local => {
                            item.guid = std::mem::take(&mut text_buf);
                            current_tag.clear();
                        }
                        "description" | "summary" if current_tag == local => {
                            if item.description.is_empty() {
                                item.description = std::mem::take(&mut text_buf);
                            }
                            current_tag.clear();
                        }
                        "encoded" | "content" if current_tag == local => {
                            item.content = std::mem::take(&mut text_buf);
                            current_tag.clear();
                        }
                        "pubdate" | "published" | "updated" | "date" if current_tag == local => {
                            if item.date.is_empty() || local == "pubdate" || local == "published" {
                                item.date = std::mem::take(&mut text_buf);
                            }
                            current_tag.clear();
                        }
                        _ => {
                            if current_tag == local {
                                current_tag.clear();
                                text_buf.clear();
                            }
                        }
                    }
                } else {
                    if local == "title"
                        && current_tag == "title"
                        && feed_title.is_empty()
                        && (kind == FeedKind::Atom || in_channel)
                    {
                        feed_title = clean_single_line(&text_buf);
                    }
                    if local == "channel" {
                        in_channel = false;
                    }
                    if current_tag == local {
                        current_tag.clear();
                        text_buf.clear();
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                if kind != FeedKind::Unknown && !stories.is_empty() {
                    break;
                }
                return Err(anyhow!("XML parse error: {e}"));
            }
            _ => {}
        }
        buf.clear();
    }

    if kind == FeedKind::Unknown {
        return Err(anyhow!("Unknown feed format (not RSS or Atom)"));
    }

    Ok(ParsedFeed {
        title: feed_title,
        stories,
    })
}

fn local_name_lower(name: &[u8]) -> String {
    let slice = match name.iter().rposition(|&b| b == b':') {
        Some(pos) => &name[pos + 1..],
        None => name,
    };
    String::from_utf8_lossy(slice).to_ascii_lowercase()
}

fn extract_atom_link(
    e: &quick_xml::events::BytesStart<'_>,
    decoder: quick_xml::Decoder,
) -> Option<String> {
    let mut href = None;
    let mut rel = None;
    for attr in e.attributes().flatten() {
        let key = attr.key.as_ref();
        if key == b"href" {
            href = attr
                .decode_and_unescape_value(decoder)
                .ok()
                .map(|v| v.into_owned());
        } else if key == b"rel" {
            rel = attr
                .decode_and_unescape_value(decoder)
                .ok()
                .map(|v| v.into_owned());
        }
    }
    match rel.as_deref() {
        None | Some("alternate") => href,
        _ => None,
    }
}

fn finalize_item(item: &ItemBuf) -> ParsedStory {
    let raw_body = if !item.content.trim().is_empty() {
        &item.content
    } else if !item.description.trim().is_empty() {
        &item.description
    } else if !item.title.trim().is_empty() {
        &item.title
    } else {
        "No Description"
    };

    let raw_title = if !item.title.trim().is_empty() {
        &item.title
    } else {
        raw_body
    };

    let title = clean_single_line(raw_title);
    let body = clean_html(raw_body);
    let link = sanitize_url(&item.link).unwrap_or_default();

    let guid_src = if !item.guid.trim().is_empty() {
        item.guid.trim().to_string()
    } else if !link.is_empty() {
        link.clone()
    } else {
        title.clone()
    };
    let guid = sanitize_text(&guid_src, false);

    let published_at = parse_timestamp(item.date.trim()).unwrap_or(0);

    ParsedStory {
        guid,
        title: if title.is_empty() { "No Title".to_string() } else { title },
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

/// Fast single-pass HTML cleaner and terminal sanitizer (no regex).
pub fn clean_html(s: &str) -> String {
    let decoded = decode_html_entities(s);
    let safe = sanitize_text(&decoded, true);

    let mut out = String::with_capacity(safe.len());
    let bytes = safe.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some(end_rel) = safe[i + 1..].find('>') {
                let tag_raw = &safe[i + 1..i + 1 + end_rel];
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

                i += end_rel + 2;
                continue;
            }
        }
        let ch = safe[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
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
        let rss2 = br#"<?xml version="1.0"?><rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/"><channel><title>R2</title><item><guid>g1</guid><title>T1</title><link>http://a.example/1</link><pubDate>Mon, 01 Jan 2024 00:00:00 GMT</pubDate><description>short</description><content:encoded><![CDATA[<p>Full <b>body</b></p>]]></content:encoded></item></channel></rss>"#;
        let p = parse_feed(rss2).unwrap();
        assert_eq!(p.title, "R2");
        assert_eq!(p.stories.len(), 1);
        assert_eq!(p.stories[0].body, "Full [B]body[/B]");
        assert_eq!(p.stories[0].published_at, 1704067200);

        let atom = br#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"><title>AT</title><entry><id>e1</id><title>A1</title><link href="https://b.example/1"/><updated>2024-01-01T00:00:00Z</updated><content type="html">&lt;p&gt;Hi&lt;/p&gt;</content></entry></feed>"#;
        let p = parse_feed(atom).unwrap();
        assert_eq!(p.title, "AT");
        assert_eq!(p.stories[0].guid, "e1");
        assert_eq!(p.stories[0].link, "https://b.example/1");
        assert_eq!(p.stories[0].body, "Hi");

        let rdf = br#"<?xml version="1.0"?><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns="http://purl.org/rss/1.0/" xmlns:dc="http://purl.org/dc/elements/1.1/"><channel><title>RDF</title></channel><item><title>Rdf1</title><link>http://c.example/1</link><dc:date>2024-01-01T00:00:00Z</dc:date><description>Desc</description></item></rdf:RDF>"#;
        let p = parse_feed(rdf).unwrap();
        assert_eq!(p.title, "RDF");
        assert_eq!(p.stories.len(), 1);
        assert_eq!(p.stories[0].title, "Rdf1");
        assert_eq!(p.stories[0].published_at, 1704067200);
    }

    #[test]
    fn clean_html_strips_escapes_and_preserves_formatting() {
        let input = "<p>Hello <b>World</b></p><br/>This is a <i>test</i> \x1b[31mred.";
        let cleaned = clean_html(input);
        assert_eq!(cleaned, "Hello [B]World[/B]\n\nThis is a [I]test[/I] red.");
    }
}
