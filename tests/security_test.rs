use reqwest::Client;
use std::time::Duration;
use storyship::parser::parse_feed;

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
    let bytes = client
        .get(server.url("/hostile/1"))
        .send()
        .await
        .expect("fetch hostile RSS feed")
        .bytes()
        .await
        .expect("read hostile body");
    let parsed = parse_feed(&bytes).expect("parse hostile RSS feed");

    assert!(
        !has_unsafe_chars(&parsed.title, false),
        "unsafe feed_title: {:?}",
        parsed.title
    );
    assert!(
        !parsed.title.contains("pwned"),
        "OSC title payload leaked: {:?}",
        parsed.title
    );
    assert_eq!(parsed.link, "", "javascript: feed link must be rejected");

    assert_eq!(parsed.stories.len(), 2);
    for s in &parsed.stories {
        assert!(
            !has_unsafe_chars(&s.title, false),
            "unsafe title: {:?}",
            s.title
        );
        assert!(!s.title.contains("2J"), "CSI payload leaked: {:?}", s.title);
        assert!(
            !has_unsafe_chars(&s.body, true),
            "unsafe body: {:?}",
            s.body
        );
        assert!(
            !s.body.contains("1049l"),
            "CSI payload leaked: {:?}",
            s.body
        );
        assert!(
            !s.body.contains("http://evil"),
            "OSC 8 payload leaked: {:?}",
            s.body
        );
    }
    assert_eq!(parsed.stories[1].title, "line one line two tab");
    assert!(parsed.stories[0].body.contains("[B]bold[/B]"));

    assert_eq!(parsed.stories[0].link, "", "file:// URL must be rejected");
    assert_eq!(
        parsed.stories[1].link, "http://ok.example/",
        "ESC sequence in URL must be stripped"
    );
}
