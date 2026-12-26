use reqwest::Client;
use std::time::Duration;
use storyship::channel::{get_channel, parse_channel};

#[path = "support/feed_server.rs"]
mod feed_server;

fn has_unsafe_chars(s: &str, allow_newlines: bool) -> bool {
    s.chars().any(|c| {
        if allow_newlines && c == '\n' {
            return false;
        }
        c.is_control()
            || matches!(
                c,
                '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{061c}'
            )
    })
}

#[tokio::test]
async fn hostile_feed_strips_all_terminal_escapes_and_unsafe_urls() {
    let server = feed_server::FeedServer::start(0, Duration::ZERO);
    let client = Client::new();
    let ch = get_channel(server.url("/hostile/1"), 1, &client)
        .await
        .expect("parse hostile RSS feed");
    let (feed_title, titles, descriptions, links, _) = parse_channel(&ch);

    assert!(
        !has_unsafe_chars(&feed_title, false),
        "unsafe feed_title: {feed_title:?}"
    );
    assert!(
        !feed_title.contains("pwned"),
        "OSC title payload leaked: {feed_title:?}"
    );

    assert_eq!(titles.len(), 2);
    for t in &titles {
        assert!(!has_unsafe_chars(t, false), "unsafe title: {t:?}");
        assert!(!t.contains("2J"), "CSI payload leaked: {t:?}");
    }
    assert_eq!(titles[1], "line one line two tab");

    for d in &descriptions {
        assert!(!has_unsafe_chars(d, true), "unsafe description: {d:?}");
        assert!(!d.contains("1049l"), "CSI payload leaked: {d:?}");
        assert!(!d.contains("http://evil"), "OSC 8 payload leaked: {d:?}");
    }
    assert!(descriptions[0].contains("[B]bold[/B]"));

    assert_eq!(links[0], "", "file:// URL must be rejected");
    assert_eq!(
        links[1], "http://ok.example/",
        "ESC sequence in URL must be stripped"
    );
}
