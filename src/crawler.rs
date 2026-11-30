use crate::config::CrawlConfig;
use crate::frontier::{CrawlFrontier, CrawlTask};
use crate::parser::extract_links_fast;
use crate::stats::{CrawlEvent, CrawlStats};
use crate::url_utils::{extract_host_fast, url_fingerprint};
use crate::writer::AsyncTsvWriter;
use ahash::RandomState;
use dashmap::DashSet;
use parking_lot::Mutex;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE, RETRY_AFTER, USER_AGENT};
use reqwest::{Client, Response, StatusCode};
use std::fmt::Write as _;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::sleep;

pub struct CrawlerEngine {
    pub cfg: Arc<CrawlConfig>,
    pub stats: Arc<CrawlStats>,
    pub frontier: Arc<CrawlFrontier>,
    seen_crawl: DashSet<u128, RandomState>,
    seen_discovered: DashSet<u128, RandomState>,
    http_client: Client,
    writer: Arc<AsyncTsvWriter>,
    shutdown_notify: Arc<Notify>,
    pages_claimed: AtomicUsize,
    spawned_workers: AtomicUsize,
    worker_handles: Mutex<Vec<JoinHandle<()>>>,
    runtime_handle: tokio::runtime::Handle,
    log_errors_to_stderr: bool,
}

impl CrawlerEngine {
    pub fn new(cfg: CrawlConfig, log_errors_to_stderr: bool) -> io::Result<Arc<Self>> {
        let discovered_path = format!("{}.discovered.tsv", cfg.out_prefix);
        let crawled_path = format!("{}.crawled.tsv", cfg.out_prefix);
        let writer = Arc::new(AsyncTsvWriter::new(&discovered_path, &crawled_path)?);

        let connect_timeout = Duration::from_secs((cfg.request_timeout_s / 2).clamp(2, 5));
        let client = Client::builder()
            .default_headers(default_headers(&cfg.user_agent))
            .connect_timeout(connect_timeout)
            .timeout(Duration::from_secs(cfg.request_timeout_s))
            .pool_max_idle_per_host(cfg.per_host.max(32))
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(60))
            .tcp_nodelay(true)
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()
            .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("HTTP client build failed: {e}")))?;

        let frontier = Arc::new(CrawlFrontier::new(
            cfg.per_host,
            cfg.buffer,
            cfg.max_concurrent,
        ));

        let engine = Arc::new(Self {
            cfg: Arc::new(cfg),
            stats: Arc::new(CrawlStats::new()),
            frontier,
            seen_crawl: DashSet::with_capacity_and_hasher(65_536, RandomState::new()),
            seen_discovered: DashSet::with_capacity_and_hasher(131_072, RandomState::new()),
            http_client: client,
            writer,
            shutdown_notify: Arc::new(Notify::new()),
            pages_claimed: AtomicUsize::new(0),
            spawned_workers: AtomicUsize::new(0),
            worker_handles: Mutex::new(Vec::new()),
            runtime_handle: tokio::runtime::Handle::current(),
            log_errors_to_stderr,
        });

        Ok(engine)
    }

    /// Seed the frontier with the starting URL and spawn the continuous worker pool.
    pub fn start(self: &Arc<Self>) {
        let start_url = self.cfg.start_url.clone();
        let fp = url_fingerprint(&start_url);
        if self.seen_crawl.insert(fp) {
            let host = extract_host_fast(&start_url)
                .unwrap_or("unknown")
                .to_owned();
            self.frontier.push_one(start_url, host);
        }

        self.ensure_workers(self.cfg.max_concurrent);
    }

    fn ensure_workers(self: &Arc<Self>, target: usize) {
        let mut handles = self.worker_handles.lock();
        let current = self.spawned_workers.load(Ordering::Relaxed);
        if target <= current {
            return;
        }
        for worker_id in current..target {
            let eng = Arc::clone(self);
            let h = self.runtime_handle.spawn(async move {
                eng.worker_loop(worker_id).await;
            });
            handles.push(h);
        }
        self.spawned_workers.store(target, Ordering::Relaxed);
    }

    /// Live concurrency adjustment (used by TUI +/- controls).
    pub fn adjust_concurrency(self: &Arc<Self>, delta: isize) -> usize {
        let cur = self.frontier.target_concurrency() as isize;
        let desired = (cur + delta).clamp(1, 512) as usize;
        let updated = self.frontier.set_target_concurrency(desired);
        self.ensure_workers(updated);
        updated
    }

    /// Gracefully stop all workers and cancel in-flight sleeps/requests.
    pub fn stop(&self) {
        self.frontier.stop();
        self.shutdown_notify.notify_waiters();
    }

    /// Await all spawned worker tasks to exit, then flush writers cleanly.
    pub async fn wait_and_flush(&self) -> io::Result<()> {
        loop {
            let handles: Vec<JoinHandle<()>> = {
                let mut guard = self.worker_handles.lock();
                if guard.is_empty() {
                    break;
                }
                std::mem::take(&mut *guard)
            };
            for h in handles {
                let _ = h.await;
            }
        }

        // Synchronously drain & flush all pending TSV lines to disk
        let writer = Arc::clone(&self.writer);
        let _ = tokio::task::spawn_blocking(move || writer.flush_sync()).await;
        Ok(())
    }

    async fn worker_loop(self: Arc<Self>, worker_id: usize) {
        while let Some(task) = self.frontier.pop(worker_id).await {
            self.process_task(&task).await;
            self.frontier.complete(&task.host);
        }
    }

    async fn process_task(&self, task: &CrawlTask) {
        if !self.frontier.is_running() {
            return;
        }

        if let Some(limit) = self.cfg.max_pages {
            let claimed = self.pages_claimed.fetch_add(1, Ordering::Relaxed);
            if claimed >= limit {
                self.stop();
                return;
            }
        }

        self.frontier.record_seen_host(&task.host);
        self.stats.host_start(&task.host);
        let t0 = Instant::now();

        match self.fetch_with_retry(&task.url).await {
            Ok(resp) => {
                let status = resp.status();
                let status_u16 = status.as_u16();
                self.stats.classify_status(status_u16);

                let final_url = resp.url().as_str().to_owned();
                if final_url != task.url {
                    // Mark redirected destination as seen so we don't crawl it twice
                    self.seen_crawl.insert(url_fingerprint(&final_url));
                }

                let content_type = resp
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();

                let is_html = is_html_content_type(&content_type);
                let should_read_body = is_html || !self.cfg.crawl_html_only || self.cfg.include_binaries;

                let mut body_len = 0usize;
                let mut links_found = 0usize;

                if should_read_body {
                    match read_body_capped(resp, self.cfg.max_body_bytes, &self.shutdown_notify).await {
                        Ok(bytes) => {
                            body_len = bytes.len();
                            self.stats
                                .bytes_downloaded
                                .fetch_add(body_len as u64, Ordering::Relaxed);

                            if is_html && !bytes.is_empty() {
                                self.stats.html_pages.fetch_add(1, Ordering::Relaxed);
                                let links = extract_links_fast(&bytes, &final_url);
                                links_found = links.len();
                                self.handle_discovered_links(&task.url, links);
                            }
                        }
                        Err(e) => {
                            let lat = t0.elapsed().as_millis() as u64;
                            self.stats.errors.fetch_add(1, Ordering::Relaxed);
                            self.stats.host_finish(&task.host, 0, 0, true);
                            self.stats.push_event(CrawlEvent {
                                elapsed_secs: self.stats.start_time.elapsed().as_secs_f64(),
                                status: Some(status_u16),
                                latency_ms: lat,
                                links_found: 0,
                                bytes: 0,
                                url: task.url.clone(),
                                error: Some(format!("body read error: {e}")),
                            });
                            return;
                        }
                    }
                }

                // Log crawled line (single batched write)
                let mut crawled_line = String::with_capacity(task.url.len() + content_type.len() + 2);
                let _ = writeln!(crawled_line, "{}\t{}", task.url, content_type);
                self.writer.send_crawled_line(crawled_line);

                let lat = t0.elapsed().as_millis() as u64;
                self.stats.total_crawled.fetch_add(1, Ordering::Relaxed);
                self.stats.total_latency_ms.fetch_add(lat, Ordering::Relaxed);
                self.stats
                    .host_finish(&task.host, links_found, body_len as u64, false);

                self.stats.push_event(CrawlEvent {
                    elapsed_secs: self.stats.start_time.elapsed().as_secs_f64(),
                    status: Some(status_u16),
                    latency_ms: lat,
                    links_found,
                    bytes: body_len,
                    url: task.url.clone(),
                    error: None,
                });
            }
            Err(err_msg) => {
                if !self.frontier.is_running() {
                    self.stats.host_finish(&task.host, 0, 0, false);
                    return;
                }
                let lat = t0.elapsed().as_millis() as u64;
                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                self.stats.host_finish(&task.host, 0, 0, true);

                if self.log_errors_to_stderr {
                    eprintln!("✗ {} -> {}", task.url, err_msg);
                }

                self.stats.push_event(CrawlEvent {
                    elapsed_secs: self.stats.start_time.elapsed().as_secs_f64(),
                    status: None,
                    latency_ms: lat,
                    links_found: 0,
                    bytes: 0,
                    url: task.url.clone(),
                    error: Some(err_msg),
                });
            }
        }
    }

    fn handle_discovered_links(&self, parent_url: &str, links: Vec<String>) {
        if links.is_empty() {
            return;
        }

        let mut disc_buf = if self.cfg.enumerate_all {
            String::with_capacity(links.len().min(256) * 80)
        } else {
            String::new()
        };
        let mut newly_discovered = 0usize;
        let mut to_enqueue: Vec<(String, String)> = Vec::with_capacity(links.len().min(128));

        let same_host_filter = if self.cfg.same_host {
            self.cfg.start_host.as_deref()
        } else {
            None
        };

        for link in links {
            let fp = url_fingerprint(&link);

            // 1. Enumeration: record every newly discovered link once into a single page buffer
            if self.cfg.enumerate_all && self.seen_discovered.insert(fp) {
                let _ = writeln!(disc_buf, "{}\t{}", link, parent_url);
                newly_discovered += 1;
            }

            // 2. Crawl target filtering + enqueue-time deduplication
            let Some(host) = extract_host_fast(&link) else {
                continue;
            };
            if let Some(allowed) = same_host_filter {
                if !host.eq_ignore_ascii_case(allowed) {
                    continue;
                }
            }

            if self.seen_crawl.insert(fp) {
                let host_owned = host.to_owned();
                to_enqueue.push((link, host_owned));
            }
        }

        if newly_discovered > 0 {
            self.stats
                .total_discovered
                .fetch_add(newly_discovered, Ordering::Relaxed);
            self.writer.send_discovered_batch(disc_buf);
        }

        if !to_enqueue.is_empty() && self.frontier.is_running() {
            self.frontier.push_batch(to_enqueue);
        }
    }

    async fn fetch_with_retry(&self, url: &str) -> Result<Response, String> {
        let mut delay_ms: u64 = 200;
        let max_attempts = self.cfg.max_retries + 1;

        for attempt in 0..max_attempts {
            if !self.frontier.is_running() {
                return Err("cancelled".into());
            }

            let req_fut = self.http_client.get(url).send();
            let res = tokio::select! {
                biased;
                _ = self.shutdown_notify.notified() => return Err("cancelled".into()),
                r = req_fut => r,
            };

            let is_last = attempt + 1 >= max_attempts;
            let mut retry_after_ms: Option<u64> = None;

            match res {
                Ok(r) if r.status().is_success() => return Ok(r),
                Ok(r)
                    if r.status() == StatusCode::TOO_MANY_REQUESTS
                        || r.status().is_server_error() =>
                {
                    if is_last {
                        return Ok(r);
                    }
                    retry_after_ms = r
                        .headers()
                        .get(RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .map(|secs| (secs * 1000).min(5_000));
                    self.stats.retried.fetch_add(1, Ordering::Relaxed);
                }
                Ok(r) => return Ok(r), // 404/403/etc — do not retry
                Err(e) => {
                    if is_last {
                        return Err(e.to_string());
                    }
                    self.stats.retried.fetch_add(1, Ordering::Relaxed);
                }
            }

            let wait_ms = retry_after_ms.unwrap_or_else(|| delay_ms + fastrand::u64(0..120));
            tokio::select! {
                biased;
                _ = self.shutdown_notify.notified() => return Err("cancelled".into()),
                _ = sleep(Duration::from_millis(wait_ms)) => {}
            }
            delay_ms = ((delay_ms as f64) * 1.8) as u64;
            delay_ms = delay_ms.min(2_000);
        }

        Err("max retries exceeded".into())
    }
}

#[inline]
fn is_html_content_type(ct: &str) -> bool {
    let media_type = ct.split(';').next().unwrap_or("").trim();
    media_type.eq_ignore_ascii_case("text/html")
        || media_type.eq_ignore_ascii_case("application/xhtml+xml")
}

async fn read_body_capped(
    mut resp: Response,
    max_bytes: usize,
    shutdown: &Notify,
) -> Result<Vec<u8>, String> {
    let hint = resp
        .content_length()
        .map(|n| (n as usize).min(max_bytes))
        .unwrap_or(16 * 1024)
        .min(max_bytes);
    let mut buf = Vec::with_capacity(hint);

    loop {
        let chunk_res = tokio::select! {
            biased;
            _ = shutdown.notified() => return Err("cancelled".into()),
            c = resp.chunk() => c,
        };
        match chunk_res {
            Ok(Some(chunk)) => {
                let remaining = max_bytes.saturating_sub(buf.len());
                if remaining == 0 {
                    break;
                }
                if chunk.len() <= remaining {
                    buf.extend_from_slice(&chunk);
                } else {
                    buf.extend_from_slice(&chunk[..remaining]);
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => return Err(e.to_string()),
        }
    }

    Ok(buf)
}

fn default_headers(ua: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    let ua_val = HeaderValue::from_str(ua)
        .unwrap_or_else(|_| HeaderValue::from_static("ghaz-gull-thraka/0.2"));
    h.insert(USER_AGENT, ua_val);
    h.insert(
        ACCEPT,
        HeaderValue::from_static(
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        ),
    );
    h.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip, deflate, br"));
    h
}
