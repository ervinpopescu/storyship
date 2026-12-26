//! Loopback feed server with generated feeds: good, slow, broken, very large and hostile.
//!
//! The integration tests and `examples/feed_server.rs` (for benchmarks) share this file. It
//! uses only the standard library, and the same path always gives the same feed.

use std::{
    fmt::Write as _,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, Ipv6Addr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicU64, Ordering::SeqCst},
        Arc,
    },
    thread,
    time::Duration,
};

/// What the server saw. Counts do not depend on the load of the machine.
#[derive(Default)]
pub struct Stats {
    pub requests: AtomicU64,
    pub not_modified: AtomicU64,
    pub bytes: AtomicU64,
    active: AtomicU64,
    pub max_active: AtomicU64,
    /// Extra stories that every good feed has published since the start.
    pub published: AtomicU64,
}

pub struct FeedServer {
    pub port: u16,
    #[allow(dead_code)]
    pub stats: Arc<Stats>,
}

impl FeedServer {
    /// Starts the server on loopback. Port 0 selects a free port.
    pub fn start(port: u16, latency: Duration) -> Self {
        let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).expect("bind loopback");
        let port = v4.local_addr().unwrap().port();
        let stats = Arc::new(Stats::default());
        // macOS resolves `*.localhost` to ::1, which gives each feed its own host name.
        let v6 = TcpListener::bind((Ipv6Addr::LOCALHOST, port)).ok();
        for listener in [Some(v4), v6].into_iter().flatten() {
            let stats = stats.clone();
            thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let stats = stats.clone();
                    thread::spawn(move || {
                        let active = stats.active.fetch_add(1, SeqCst) + 1;
                        stats.max_active.fetch_max(active, SeqCst);
                        let _ = handle(stream, &stats, latency);
                        stats.active.fetch_sub(1, SeqCst);
                    });
                }
            });
        }
        Self { port, stats }
    }

    #[allow(dead_code)]
    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

fn handle(stream: TcpStream, stats: &Stats, latency: Duration) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut validator = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("if-none-match") {
                validator = Some(value.trim().to_owned());
            }
        }
    }
    let target = request.split(' ').nth(1).unwrap_or("/").to_owned();
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let mut parts = path.trim_start_matches('/').split('/');
    let kind = parts.next().unwrap_or("");
    let n: u64 = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    let items = query
        .strip_prefix("items=")
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);

    if kind == "stats" {
        let body = format!(
            "{{\"requests\":{},\"not_modified\":{},\"bytes\":{},\"max_active\":{}}}\n",
            stats.requests.load(SeqCst),
            stats.not_modified.load(SeqCst),
            stats.bytes.load(SeqCst),
            stats.max_active.load(SeqCst)
        );
        return respond(stream, "200 OK", "", body.as_bytes());
    }
    if kind == "reset" {
        for counter in [
            &stats.requests,
            &stats.not_modified,
            &stats.bytes,
            &stats.max_active,
        ] {
            counter.store(0, SeqCst);
        }
        return respond(stream, "200 OK", "", b"ok\n");
    }
    if kind == "publish" {
        stats.published.fetch_add(1, SeqCst);
        return respond(stream, "200 OK", "", b"ok\n");
    }

    stats.requests.fetch_add(1, SeqCst);
    thread::sleep(latency);
    let extra = stats.published.load(SeqCst);
    let (status, headers, body) = match kind {
        "feed" | "huge" => {
            let etag = format!("\"{n}-{extra}\"");
            if validator.as_deref() == Some(&etag) {
                stats.not_modified.fetch_add(1, SeqCst);
                return respond(
                    stream,
                    "304 Not Modified",
                    &format!("ETag: {etag}\r\n"),
                    b"",
                );
            }
            let items = if kind == "huge" { 20_000 } else { items };
            (
                "200 OK",
                format!("ETag: {etag}\r\n"),
                feed(n, items, extra).into_bytes(),
            )
        }
        // Accepts the request and never answers.
        "slow" => {
            let _ = reader.read(&mut [0; 1]);
            return Ok(());
        }
        // Sends one byte each second, so that only a limit on the total time can stop it.
        "drip" => {
            let mut stream = stream;
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n")?;
            loop {
                stream.write_all(b" ")?;
                thread::sleep(Duration::from_secs(1));
            }
        }
        // Sends XML without an end.
        "endless" => {
            let mut stream = stream;
            stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n<rss><channel><title>")?;
            let chunk = [b'a'; 64 * 1024];
            loop {
                stream.write_all(&chunk)?;
            }
        }
        "broken" => return broken(stream, n, stats),
        "hostile" => ("200 OK", String::new(), HOSTILE.as_bytes().to_vec()),
        _ => ("404 Not Found", String::new(), b"not here".to_vec()),
    };
    stats.bytes.fetch_add(body.len() as u64, SeqCst);
    respond(stream, status, &headers, &body)
}

fn respond(mut stream: TcpStream, status: &str, headers: &str, body: &[u8]) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)
}

fn broken(stream: TcpStream, n: u64, stats: &Stats) -> std::io::Result<()> {
    let good = feed(n, 20, 0);
    let (status, body): (_, Vec<u8>) = match n % 8 {
        // The connection closes in the middle of story 15 or so.
        0 => ("200 OK", good.as_bytes()[..good.len() * 3 / 4].to_vec()),
        1 => ("200 OK", b"<!doctype html><html><body><p>Moved<br></body></html>".to_vec()),
        2 => ("500 Internal Server Error", b"oops".to_vec()),
        3 => ("200 OK", Vec::new()),
        // Closes without an answer.
        4 => return Ok(()),
        // Undeclared entities and a raw ampersand: not XML, but real feeds do it.
        5 => (
            "200 OK",
            b"<rss><channel><title>AT&T&nbsp;news</title><item><title>Q&A &eacute;t&eacute;</title><guid>1</guid></item></channel></rss>"
                .to_vec(),
        ),
        6 => (
            "200 OK",
            b"<?xml version=\"1.0\" encoding=\"windows-1251\"?><rss><channel><title>\xcf\xf0\xe8\xe2\xe5\xf2</title><item><title>\xcc\xe8\xf0</title></item></channel></rss>"
                .to_vec(),
        ),
        _ => ("410 Gone", b"gone".to_vec()),
    };
    stats.bytes.fetch_add(body.len() as u64, SeqCst);
    respond(stream, status, "", &body)
}

/// Escape codes in every field, as raw bytes, C1 codes, character references and HTML entities.
const HOSTILE: &str = "<?xml version=\"1.0\"?><rss><channel>\
<title>evil\x1b]0;pwned\x07 feed\u{9b}2J</title>\
<link>javascript:alert(1)</link>\
<item><guid>1</guid><title>&#27;[2J&#x1b;[31mred \u{202e}gnp.exe &amp;#27;]52;c;cHduZWQ=&amp;#7;</title>\
<link>file:///etc/passwd</link>\
<description><![CDATA[<p>body \x1b[?1049l &#27;]8;;http://evil&#7; &#x9b;31m \u{90}q\u{9c} <b>bold</b></p>]]></description></item>\
<item><guid>2</guid><title>line one&#10;line two\ttab\r</title><link>http://ok.example/\x1b[31m</link></item>\
</channel></rss>";

const WORDS: &[&str] = &[
    "the",
    "of",
    "and",
    "to",
    "in",
    "a",
    "is",
    "that",
    "for",
    "with",
    "on",
    "as",
    "it",
    "was",
    "release",
    "kernel",
    "network",
    "city",
    "council",
    "study",
    "energy",
    "market",
    "engine",
    "garden",
    "history",
    "compiler",
    "protocol",
    "museum",
    "climate",
    "language",
    "memory",
    "storage",
    "browser",
    "security",
    "update",
    "design",
    "research",
    "company",
    "people",
    "river",
    "mountain",
    "science",
    "public",
    "system",
    "report",
    "project",
    "library",
    "water",
    "music",
    "theory",
    "model",
    "problem",
    "question",
    "answer",
    "machine",
    "window",
    "morning",
    "evening",
    "travel",
    "coffee",
    "bridge",
    "signal",
    "pattern",
    "structure",
    "caf\u{e9}",
    "na\u{ef}ve",
    "\u{6771}\u{4eac}",
    "stra\u{df}e",
];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn words(&mut self, out: &mut String, count: u64) {
        for i in 0..count {
            if i > 0 {
                out.push(' ');
            }
            out.push_str(WORDS[(self.next() % WORDS.len() as u64) as usize]);
        }
    }
}

/// Feed `n` with about 1.5 KB of HTML for each story, as RSS 2.0, Atom or RSS 1.0.
pub fn feed(n: u64, items: u64, extra: u64) -> String {
    let mut out = String::with_capacity(items as usize * 2_300 + 500);
    let format = n % 4;
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = match format {
        2 => write!(out, "<feed xmlns=\"http://www.w3.org/2005/Atom\"><title>Feed {n:04}</title><id>urn:feed:{n}</id><updated>2026-01-01T00:00:00Z</updated><link href=\"http://site{n}.example/\"/>"),
        3 => write!(out, "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns=\"http://purl.org/rss/1.0/\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\"><channel rdf:about=\"http://site{n}.example/\"><title>Feed {n:04}</title><link>http://site{n}.example/</link><description>d</description></channel>"),
        _ => write!(out, "<rss version=\"2.0\" xmlns:content=\"http://purl.org/rss/1.0/modules/content/\"><channel><title>Feed {n:04}</title><link>http://site{n}.example/</link><description>d</description>"),
    };
    // The newest story comes first, as in real feeds.
    for i in (0..items + extra).rev() {
        let mut rng = Rng((n + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (i + 1));
        rng.next();
        let mut title = format!("Story {n:04}-{i:05} ");
        rng.words(&mut title, 7);
        let mut body = String::from("<p>");
        for p in 0..4 {
            rng.words(&mut body, 25);
            body.push_str(" <b>");
            rng.words(&mut body, 2);
            let _ = write!(
                body,
                "</b> &amp; <a href=\"http://site{n}.example/{i}/{p}\">"
            );
            rng.words(&mut body, 3);
            body.push_str("</a>.</p>\n<p>");
        }
        let _ = write!(body, "needle{n:04}x{i:05}</p>");
        // Stories of all feeds are mixed in time: one each 3 hours, with an offset for each feed.
        let secs = 1_735_689_600 + i as i64 * 10_800 + (n as i64 * 7_919) % 10_800;
        let date = chrono::DateTime::from_timestamp(secs, 0).unwrap();
        let link = format!("http://site{n}.example/story/{i}");
        let _ = match format {
            2 => write!(out, "<entry><id>urn:{n}:{i}</id><title>{title}</title><link href=\"{link}\"/><updated>{}</updated><content type=\"html\"><![CDATA[{body}]]></content></entry>\n", date.to_rfc3339()),
            3 => write!(out, "<item rdf:about=\"{link}\"><title>{title}</title><link>{link}</link><dc:date>{}</dc:date><description><![CDATA[{body}]]></description></item>\n", date.to_rfc3339()),
            _ => write!(out, "<item><guid>{link}</guid><title>{title}</title><link>{link}</link><pubDate>{}</pubDate><description>short</description><content:encoded><![CDATA[{body}]]></content:encoded></item>\n", date.to_rfc2822()),
        };
    }
    out.push_str(match format {
        2 => "</feed>\n",
        3 => "</rdf:RDF>\n",
        _ => "</channel></rss>\n",
    });
    out
}
