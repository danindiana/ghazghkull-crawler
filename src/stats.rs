use ahash::RandomState;
use dashmap::DashMap;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

const MAX_RECENT_EVENTS: usize = 250;
const MAX_TRACKED_HOSTS: usize = 5_000;

#[derive(Clone, Debug)]
pub struct CrawlEvent {
    pub elapsed_secs: f64,
    pub status: Option<u16>,
    pub latency_ms: u64,
    pub links_found: usize,
    pub bytes: usize,
    pub url: String,
    pub error: Option<String>,
}

#[derive(Default)]
pub struct HostCounters {
    pub crawled: AtomicUsize,
    pub in_flight: AtomicUsize,
    pub links_found: AtomicUsize,
    pub errors: AtomicUsize,
    pub bytes: AtomicU64,
}

#[derive(Clone, Debug)]
pub struct HostSummary {
    pub host: String,
    pub crawled: usize,
    pub in_flight: usize,
    pub links_found: usize,
    pub errors: usize,
    pub bytes: u64,
}

pub struct CrawlStats {
    pub total_crawled: AtomicUsize,
    pub html_pages: AtomicUsize,
    pub total_discovered: AtomicUsize,
    pub http_2xx: AtomicUsize,
    pub http_3xx: AtomicUsize,
    pub http_4xx: AtomicUsize,
    pub http_5xx: AtomicUsize,
    pub errors: AtomicUsize,
    pub retried: AtomicUsize,
    pub bytes_downloaded: AtomicU64,
    pub total_latency_ms: AtomicU64,
    pub start_time: Instant,
    host_stats: DashMap<Arc<str>, HostCounters, RandomState>,
    recent_events: Mutex<VecDeque<CrawlEvent>>,
}

impl CrawlStats {
    pub fn new() -> Self {
        Self {
            total_crawled: AtomicUsize::new(0),
            html_pages: AtomicUsize::new(0),
            total_discovered: AtomicUsize::new(0),
            http_2xx: AtomicUsize::new(0),
            http_3xx: AtomicUsize::new(0),
            http_4xx: AtomicUsize::new(0),
            http_5xx: AtomicUsize::new(0),
            errors: AtomicUsize::new(0),
            retried: AtomicUsize::new(0),
            bytes_downloaded: AtomicU64::new(0),
            total_latency_ms: AtomicU64::new(0),
            start_time: Instant::now(),
            host_stats: DashMap::with_capacity_and_hasher(256, RandomState::new()),
            recent_events: Mutex::new(VecDeque::with_capacity(MAX_RECENT_EVENTS)),
        }
    }

    #[inline]
    pub fn classify_status(&self, status_code: u16) {
        match status_code {
            200..=299 => {
                self.http_2xx.fetch_add(1, Ordering::Relaxed);
            }
            300..=399 => {
                self.http_3xx.fetch_add(1, Ordering::Relaxed);
            }
            400..=499 => {
                self.http_4xx.fetch_add(1, Ordering::Relaxed);
            }
            500..=599 => {
                self.http_5xx.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    #[inline]
    pub fn host_start(&self, host: &Arc<str>) {
        // Read-only fast path avoids write-locking the DashMap shard
        if let Some(entry) = self.host_stats.get(host) {
            entry.in_flight.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if self.host_stats.len() < MAX_TRACKED_HOSTS {
            let entry = self
                .host_stats
                .entry(host.clone())
                .or_insert_with(HostCounters::default);
            entry.in_flight.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn host_finish(&self, host: &Arc<str>, links: usize, bytes: u64, is_err: bool) {
        if let Some(entry) = self.host_stats.get(host) {
            entry.in_flight.fetch_sub(1, Ordering::Relaxed);
            entry.crawled.fetch_add(1, Ordering::Relaxed);
            if links > 0 {
                entry.links_found.fetch_add(links, Ordering::Relaxed);
            }
            if bytes > 0 {
                entry.bytes.fetch_add(bytes, Ordering::Relaxed);
            }
            if is_err {
                entry.errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn push_event(&self, event: CrawlEvent) {
        let mut q = self.recent_events.lock();
        if q.len() >= MAX_RECENT_EVENTS {
            q.pop_front();
        }
        q.push_back(event);
    }

    pub fn recent_events(&self) -> Vec<CrawlEvent> {
        let q = self.recent_events.lock();
        q.iter().cloned().collect()
    }

    pub fn top_hosts(&self, limit: usize) -> Vec<HostSummary> {
        let mut list: Vec<HostSummary> = self
            .host_stats
            .iter()
            .map(|r| {
                let c = r.value();
                HostSummary {
                    host: r.key().to_string(),
                    crawled: c.crawled.load(Ordering::Relaxed),
                    in_flight: c.in_flight.load(Ordering::Relaxed),
                    links_found: c.links_found.load(Ordering::Relaxed),
                    errors: c.errors.load(Ordering::Relaxed),
                    bytes: c.bytes.load(Ordering::Relaxed),
                }
            })
            .collect();

        list.sort_unstable_by(|a, b| {
            b.crawled
                .cmp(&a.crawled)
                .then_with(|| b.in_flight.cmp(&a.in_flight))
                .then_with(|| a.host.cmp(&b.host))
        });
        list.truncate(limit);
        list
    }

    pub fn snapshot(&self, in_flight: usize, queued: usize, active_hosts: usize) -> StatsSnapshot {
        let elapsed_secs = self.start_time.elapsed().as_secs_f64().max(0.001);
        let crawled = self.total_crawled.load(Ordering::Relaxed);
        let html_pages = self.html_pages.load(Ordering::Relaxed);
        let discovered = self.total_discovered.load(Ordering::Relaxed);
        let bytes = self.bytes_downloaded.load(Ordering::Relaxed);
        let total_lat = self.total_latency_ms.load(Ordering::Relaxed);

        StatsSnapshot {
            elapsed_secs,
            total_crawled: crawled,
            html_pages,
            total_discovered: discovered,
            in_flight,
            queued,
            active_hosts,
            http_2xx: self.http_2xx.load(Ordering::Relaxed),
            http_3xx: self.http_3xx.load(Ordering::Relaxed),
            http_4xx: self.http_4xx.load(Ordering::Relaxed),
            http_5xx: self.http_5xx.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            retried: self.retried.load(Ordering::Relaxed),
            bytes_downloaded: bytes,
            avg_pages_per_sec: crawled as f64 / elapsed_secs,
            avg_links_per_sec: discovered as f64 / elapsed_secs,
            avg_mb_per_sec: (bytes as f64 / (1024.0 * 1024.0)) / elapsed_secs,
            avg_latency_ms: if crawled > 0 {
                total_lat as f64 / crawled as f64
            } else {
                0.0
            },
        }
    }
}

#[derive(Clone, Debug)]
pub struct StatsSnapshot {
    pub elapsed_secs: f64,
    pub total_crawled: usize,
    pub html_pages: usize,
    pub total_discovered: usize,
    pub in_flight: usize,
    pub queued: usize,
    pub active_hosts: usize,
    pub http_2xx: usize,
    pub http_3xx: usize,
    pub http_4xx: usize,
    pub http_5xx: usize,
    pub errors: usize,
    pub retried: usize,
    pub bytes_downloaded: u64,
    pub avg_pages_per_sec: f64,
    pub avg_links_per_sec: f64,
    pub avg_mb_per_sec: f64,
    pub avg_latency_ms: f64,
}
