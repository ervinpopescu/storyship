//! Runs the generated feeds of the tests as a server: `feed_server [PORT] [LATENCY_MS]`.

#[path = "../tests/support/feed_server.rs"]
mod feed_server;

fn main() {
    let mut args = std::env::args()
        .skip(1)
        .map(|a| a.parse::<u64>().expect("a number"));
    let port = args.next().unwrap_or(0) as u16;
    let latency = std::time::Duration::from_millis(args.next().unwrap_or(0));
    let server = feed_server::FeedServer::start(port, latency);
    println!("{}", server.port);
    loop {
        std::thread::park();
    }
}
