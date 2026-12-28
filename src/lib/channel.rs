use crate::consts::PAGING_MAX;
use crate::sanitize::{sanitize_text, sanitize_url};
use atom_syndication::Feed;
use html_escape::decode_html_entities;
use log::error;
use regex::Regex;

use reqwest::{Client, Url};
use rss::Channel;
use std::{collections::HashMap, error::Error};

/// Represents a unified feed (either RSS or Atom)
pub enum UnifiedChannel {
    /// RSS channel
    Rss(Channel),
    /// Atom feed
    Atom(Feed),
}

/// get a remote channel (RSS or Atom)
pub async fn get_channel(
    url: String,
    page: usize,
    client: &Client,
) -> Result<UnifiedChannel, Box<dyn Error>> {
    let mut url = Url::parse(&url)?;

    // Only apply Upwork-specific paging if the query parameter exists
    let mut query_pairs: HashMap<String, String> = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    if query_pairs.contains_key("paging") {
        query_pairs.insert(
            "paging".to_string(),
            format!("{};{}", (page - 1) * PAGING_MAX, (page) * PAGING_MAX),
        );

        url.query_pairs_mut().clear();
        for (key, value) in query_pairs.iter() {
            url.query_pairs_mut().append_pair(key, value);
        }
    }

    let response = client.get(url.clone()).send().await?;
    let bytes = response.bytes().await?;

    // Try RSS first
    if let Ok(channel) = Channel::read_from(&bytes[..]) {
        log::info!("Detected RSS feed");
        return Ok(UnifiedChannel::Rss(channel));
    }

    // Try Atom
    if let Ok(feed) = Feed::read_from(&bytes[..]) {
        log::info!("Detected Atom feed");
        return Ok(UnifiedChannel::Atom(feed));
    }

    Err("Unknown feed format (not RSS or Atom)".into())
}

/// parse channel and return a `(feed_title, titles, descriptions, links, dates)` [`tuple`]
pub fn parse_channel(
    channel: &UnifiedChannel,
) -> (
    String,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<Option<String>>,
) {
    let mut titles = Vec::new();
    let mut descriptions = Vec::new();
    let mut links = Vec::new();
    let mut dates = Vec::new();
    let re = Regex::new(r"([^\S\n])+").unwrap();

    let feed_title = match channel {
        UnifiedChannel::Rss(channel) => {
            log::info!("Parsing RSS channel with {} items", channel.items().len());
            for item in channel.items() {
                let title = item
                    .title()
                    .or(item.description())
                    .unwrap_or("No Title")
                    .to_string();
                titles.push(clean_single_line(&title, &re));

                let desc = item
                    .description()
                    .or(item.title())
                    .unwrap_or("No Description")
                    .to_string();
                descriptions.push(clean_string(&desc, &re));

                links.push(item.link().and_then(sanitize_url).unwrap_or_default());
                dates.push(item.pub_date().map(|s| s.to_string()));
            }
            clean_single_line(channel.title(), &re)
        }
        UnifiedChannel::Atom(feed) => {
            log::info!("Parsing Atom feed with {} entries", feed.entries().len());
            for entry in feed.entries() {
                let title = entry.title().to_string();
                titles.push(clean_single_line(&title, &re));

                let desc = entry
                    .summary()
                    .map(|s| s.to_string())
                    .or_else(|| {
                        entry
                            .content()
                            .and_then(|c| c.value().map(|v| v.to_string()))
                    })
                    .unwrap_or_else(|| "No Description".to_string());
                descriptions.push(clean_string(&desc, &re));

                links.push(
                    entry
                        .links()
                        .first()
                        .and_then(|l| sanitize_url(l.href()))
                        .unwrap_or_default(),
                );
                let date = entry
                    .published()
                    .or_else(|| Some(entry.updated()))
                    .map(|d| d.to_rfc3339());
                dates.push(date);
            }
            clean_single_line(feed.title().as_str(), &re)
        }
    };

    (feed_title, titles, descriptions, links, dates)
}

fn clean_single_line(s: &str, re_whitespace: &Regex) -> String {
    let cleaned = clean_string(s, re_whitespace);
    let flat = sanitize_text(&cleaned, false);
    re_whitespace.replace_all(flat.trim(), " ").to_string()
}

fn clean_string(s: &str, re_whitespace: &Regex) -> String {
    let decoded = decode_html_entities(s);
    // Sanitize after entity decoding so numeric/named entities cannot smuggle escapes.
    let decoded = sanitize_text(&decoded, true);

    // Replace block tags with newlines
    let s = decoded
        .replace("<br>", "\n")
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("<p>", "\n\n")
        .replace("</p>", "\n")
        .replace("<div>", "\n")
        .replace("</div>", "\n")
        .replace("<li>", "\n- ")
        .replace("</li>", "\n")
        .replace("</h1>", "\n\n")
        .replace("</h2>", "\n\n")
        .replace("</h3>", "\n\n");

    // Convert bold and italic to internal markers to preserve them
    let s = s
        .replace("<b>", "[B]")
        .replace("</b>", "[/B]")
        .replace("<strong>", "[B]")
        .replace("</strong>", "[/B]")
        .replace("<i>", "[I]")
        .replace("</i>", "[/I]")
        .replace("<em>", "[I]")
        .replace("</em>", "[/I]");

    // Remove remaining HTML tags
    let re_html = Regex::new(r"<[^>]*>").unwrap();
    let no_html = re_html.replace_all(&s, "");

    // Normalize spaces but preserve newlines
    let lines: Vec<String> = no_html
        .lines()
        .map(|line| re_whitespace.replace_all(line.trim(), " ").to_string())
        .collect();

    let mut result = lines.join("\n");
    // Remove excessive newlines
    while result.contains("\n\n\n") {
        result = result.replace("\n\n\n", "\n\n");
    }
    result.trim().to_string()
}

/// handle errors raised by the remote connection
pub fn handle_errors(e: Box<dyn Error>) {
    let msg = e.to_string();
    let mut current: &dyn Error = e.as_ref();
    while let Some(source) = current.source() {
        current = source;
    }
    let last_source = current.to_string();
    let re = Regex::new(r"^.*Temporary failure in name resolution$").unwrap();
    if re.is_match(&last_source) {
        error!("No internet connection!");
        error!("Please run without `--get-from-url` or connect to the internet.");
    } else {
        error!("Error: {}", msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;

    #[test]
    fn test_clean_string_html_removal() {
        let re = Regex::new(r"([^\S\n])+").unwrap();
        let input = "<p>Hello <b>World</b></p><br/>This is a <i>test</i>.";
        let cleaned = clean_string(input, &re);
        // <p> adds \n\n, <br/> adds \n
        assert_eq!(cleaned, "Hello [B]World[/B]\n\nThis is a [I]test[/I].");
    }

    #[test]
    fn test_clean_string_list_formatting() {
        let re = Regex::new(r"([^\S\n])+").unwrap();
        let input = "<ul><li>Item 1</li><li>Item 2</li></ul>";
        let cleaned = clean_string(input, &re);
        assert_eq!(cleaned, "- Item 1\n\n- Item 2");
    }

    #[test]
    fn test_clean_string_whitespace_normalization() {
        let re = Regex::new(r"([^\S\n])+").unwrap();
        let input = "  Multiple    spaces   and\n\n\nexcessive newlines  ";
        let cleaned = clean_string(input, &re);
        assert_eq!(cleaned, "Multiple spaces and\n\nexcessive newlines");
    }

    #[test]
    fn test_clean_string_entities() {
        let re = Regex::new(r"([^\S\n])+").unwrap();
        let input = "R&amp;D &quot;Testing&quot; &lt; &gt;";
        let cleaned = clean_string(input, &re);
        // The current clean_string removes all remaining HTML tags, so < > will be removed
        assert_eq!(cleaned, "R&D \"Testing\"");
    }

    #[test]
    fn test_handle_errors_nested_source() {
        #[derive(Debug)]
        struct Inner;
        impl std::fmt::Display for Inner {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "Temporary failure in name resolution")
            }
        }
        impl Error for Inner {}

        #[derive(Debug)]
        struct Outer(Inner);
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "request failed")
            }
        }
        impl Error for Outer {
            fn source(&self) -> Option<&(dyn Error + 'static)> {
                Some(&self.0)
            }
        }

        handle_errors(Box::new(Outer(Inner)));
    }

    #[test]
    fn test_parse_channel_sanitizes_text_newlines_and_urls() {
        let rss = br#"<?xml version="1.0"?><rss version="2.0"><channel>
            <title>bad&#27;]0;pwned&#7; feed</title>
            <item>
                <title>line one&#10;line two&#27;[31m</title>
                <link>javascript:alert(1)</link>
                <description><![CDATA[<p>ok &#27;[2J <b>bold</b></p>]]></description>
            </item>
            <item>
                <title>ok</title>
                <link>http://ok.example/</link>
                <description>plain</description>
            </item>
        </channel></rss>"#;
        let ch = UnifiedChannel::Rss(Channel::read_from(&rss[..]).unwrap());
        let (feed_title, titles, descs, links, _) = parse_channel(&ch);
        assert!(!feed_title.contains("pwned") && !feed_title.contains('\x1b'));
        assert_eq!(titles[0], "line one line two");
        assert!(!descs[0].contains("2J") && descs[0].contains("[B]bold[/B]"));
        assert_eq!(links[0], "");
        assert_eq!(links[1], "http://ok.example/");
    }
}
