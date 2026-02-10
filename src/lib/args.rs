use clap::Parser;

/// Command line arguments
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    /// URL(s) to get RSS from. If provided without a value, it will try to use the link from the local file.
    #[arg(short, long, num_args = 0..)]
    pub get_from_url: Option<Vec<String>>,

    /// File to get RSS from
    #[arg(short, long)]
    pub file: Option<String>,

    /// Path to configuration file
    #[arg(short, long)]
    pub config: Option<String>,

    /// Number of pages to fetch (specifically for Upwork feeds)
    #[arg(short, long)]
    pub upwork_pages: Option<usize>,
}
