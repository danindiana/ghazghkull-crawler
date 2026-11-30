use clap::Parser;
use crate::url_utils;

#[derive(Parser, Debug, Clone)]
#[command(
    name = "ghaz-gull-thraka",
    version,
    about = "High-performance concurrent enumerating web crawler with Ratatui TUI"
)]
pub struct Args {
    /// Starting URL (required unless --browse is passed)
    #[arg(long = "start-url", required_unless_present = "browse")]
    pub start_url: Option<String>,

    /// Output prefix (files created: <prefix>.discovered.tsv, <prefix>.crawled.tsv)
    #[arg(long = "out", default_value = "crawl_outputs/crawl")]
    pub out_prefix: String,

    /// Max total concurrency
    #[arg(long = "max-concurrent", default_value_t = 64)]
    pub max_concurrent: usize,

    /// Per-host concurrency
    #[arg(long = "per-host", default_value_t = 8)]
    pub per_host: usize,

    /// Request timeout (seconds)
    #[arg(long = "timeout", default_value_t = 6)]
    pub request_timeout_s: u64,

    /// Frontier queue capacity (URLs waiting to be crawled; 0 = unbounded)
    #[arg(long = "buffer", default_value_t = 200_000)]
    pub buffer: usize,

    /// Batch size (retained for CLI compatibility; crawler uses continuous scheduling)
    #[arg(long = "batch-size", default_value_t = 128)]
    pub batch_size: usize,

    /// Enumerate all discovered links into <out>.discovered.tsv
    #[arg(long = "enumerate-all", default_value_t = true, action = clap::ArgAction::Set)]
    pub enumerate_all: bool,

    /// Only parse HTML pages (still enumerates discovered links)
    #[arg(long = "crawl-html-only", default_value_t = true, action = clap::ArgAction::Set)]
    pub crawl_html_only: bool,

    /// Include non-HTML binaries in crawl body download
    #[arg(long = "include-binaries", default_value_t = false)]
    pub include_binaries: bool,

    /// Print stats every N seconds (in headless/non-TUI mode)
    #[arg(long = "stats-interval", default_value_t = 5)]
    pub stats_interval_s: u64,

    /// User agent string
    #[arg(
        long = "user-agent",
        default_value = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36"
    )]
    pub user_agent: String,

    /// Restrict crawling to the starting host (external links are still enumerated)
    #[arg(long = "same-host", default_value_t = false)]
    pub same_host: bool,

    /// Maximum number of pages to crawl before stopping (optional)
    #[arg(long = "max-pages")]
    pub max_pages: Option<usize>,

    /// Maximum response body bytes to read per page (default 4 MiB)
    #[arg(long = "max-body-bytes", default_value_t = 4 * 1024 * 1024)]
    pub max_body_bytes: usize,

    /// Maximum retry attempts for 429/5xx/transient network errors
    #[arg(long = "max-retries", default_value_t = 3)]
    pub max_retries: usize,

    /// Force enable the interactive Ratatui TUI
    #[arg(long = "tui", conflicts_with = "no_tui")]
    pub tui: bool,

    /// Disable the interactive Ratatui TUI (use headless CLI output)
    #[arg(long = "no-tui", conflicts_with = "tui")]
    pub no_tui: bool,

    /// Open the Ratatui TUI directly in Folder/File Viewer mode without starting a crawl
    #[arg(long = "browse", default_value_t = false)]
    pub browse: bool,

    /// Starting directory for the TUI Folder/File Viewer (defaults to crawl_outputs or .)
    #[arg(long = "browse-dir")]
    pub browse_dir: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CrawlConfig {
    pub start_url: String,
    pub start_host: Option<String>,
    pub out_prefix: String,
    pub enumerate_all: bool,
    pub crawl_html_only: bool,
    pub include_binaries: bool,
    pub same_host: bool,
    pub max_concurrent: usize,
    pub per_host: usize,
    pub buffer: usize,
    pub max_pages: Option<usize>,
    pub max_body_bytes: usize,
    pub max_retries: usize,
    pub request_timeout_s: u64,
    pub stats_interval_s: u64,
    pub user_agent: String,
}

impl CrawlConfig {
    pub fn from_args(args: &Args) -> Self {
        let raw_start = args.start_url.as_deref().unwrap_or("");
        let normalized_start =
            url_utils::normalize_url_str(raw_start).unwrap_or_else(|| raw_start.to_owned());
        let start_host = url_utils::extract_host_fast(&normalized_start).map(|s| s.to_owned());

        Self {
            start_url: normalized_start,
            start_host,
            out_prefix: args.out_prefix.clone(),
            enumerate_all: args.enumerate_all,
            crawl_html_only: args.crawl_html_only,
            include_binaries: args.include_binaries,
            same_host: args.same_host,
            max_concurrent: args.max_concurrent.max(1),
            per_host: args.per_host.max(1),
            buffer: args.buffer,
            max_pages: args.max_pages,
            max_body_bytes: args.max_body_bytes.max(1024),
            max_retries: args.max_retries,
            request_timeout_s: args.request_timeout_s.max(1),
            stats_interval_s: args.stats_interval_s.max(1),
            user_agent: args.user_agent.clone(),
        }
    }
}
