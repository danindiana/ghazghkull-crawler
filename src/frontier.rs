use ahash::{AHashMap, AHashSet};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;

#[derive(Debug, Clone)]
pub struct CrawlTask {
    pub url: String,
    pub host: Arc<str>,
}

struct HostQueue {
    host_arc: Arc<str>,
    urls: VecDeque<String>,
    in_flight: usize,
    in_ready_ring: bool,
}

struct FrontierInner {
    hosts: AHashMap<Arc<str>, HostQueue>,
    ready_hosts: VecDeque<Arc<str>>,
    total_queued: usize,
    total_in_flight: usize,
    completed: bool,
    dropped_overflow: usize,
}

/// Host-aware, round-robin concurrent crawl frontier.
///
/// Guarantees:
/// - No batch-barrier head-of-line blocking (workers pull continuously).
/// - No single-host starvation: hosts at their `per_host` limit are removed from the
///   ready ring so workers immediately serve other hosts instead of blocking on a semaphore.
/// - Zero deadlocks: pushing never blocks on consumer drain.
/// - Clean automatic termination when `total_queued == 0 && total_in_flight == 0`.
/// - Live pause/resume and dynamic concurrency adjustment for the TUI.
pub struct CrawlFrontier {
    inner: Mutex<FrontierInner>,
    notify: Notify,
    per_host: usize,
    max_buffer: usize,
    running: AtomicBool,
    paused: AtomicBool,
    target_concurrency: AtomicUsize,
    queued_atomic: AtomicUsize,
    in_flight_atomic: AtomicUsize,
    active_hosts_atomic: AtomicUsize,
    seen_hosts: Mutex<AHashSet<Arc<str>>>,
}

impl CrawlFrontier {
    pub fn new(per_host: usize, max_buffer: usize, initial_concurrency: usize) -> Self {
        Self {
            inner: Mutex::new(FrontierInner {
                hosts: AHashMap::with_capacity(256),
                ready_hosts: VecDeque::with_capacity(256),
                total_queued: 0,
                total_in_flight: 0,
                completed: false,
                dropped_overflow: 0,
            }),
            notify: Notify::new(),
            per_host: per_host.max(1),
            max_buffer,
            running: AtomicBool::new(true),
            paused: AtomicBool::new(false),
            target_concurrency: AtomicUsize::new(initial_concurrency.max(1)),
            queued_atomic: AtomicUsize::new(0),
            in_flight_atomic: AtomicUsize::new(0),
            active_hosts_atomic: AtomicUsize::new(0),
            seen_hosts: Mutex::new(AHashSet::with_capacity(256)),
        }
    }

    /// Push a batch of `(url, host)` items in a single lock acquisition.
    /// Returns how many were actually queued (may be fewer if `max_buffer > 0` cap is reached).
    pub fn push_batch<I>(&self, items: I) -> usize
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let mut inner = self.inner.lock();
        if inner.completed || !self.running.load(Ordering::Relaxed) {
            return 0;
        }

        let mut pushed = 0usize;
        let mut newly_ready = 0usize;

        for (url, host_str) in items {
            if self.max_buffer > 0 && inner.total_queued >= self.max_buffer {
                inner.dropped_overflow += 1;
                continue;
            }

            if let Some(hq) = inner.hosts.get_mut(host_str.as_str()) {
                hq.urls.push_back(url);
                let should_ready = !hq.in_ready_ring && hq.in_flight < self.per_host;
                if should_ready {
                    hq.in_ready_ring = true;
                    let arc = hq.host_arc.clone();
                    inner.ready_hosts.push_back(arc);
                    newly_ready += 1;
                }
            } else {
                let host_arc: Arc<str> = Arc::from(host_str.as_str());
                let mut urls = VecDeque::with_capacity(8);
                urls.push_back(url);
                inner.ready_hosts.push_back(host_arc.clone());
                inner.hosts.insert(
                    host_arc.clone(),
                    HostQueue {
                        host_arc,
                        urls,
                        in_flight: 0,
                        in_ready_ring: true,
                    },
                );
                newly_ready += 1;
            }

            inner.total_queued += 1;
            pushed += 1;
        }

        self.queued_atomic.store(inner.total_queued, Ordering::Relaxed);
        self.active_hosts_atomic.store(inner.hosts.len(), Ordering::Relaxed);
        drop(inner);

        if newly_ready == 1 {
            self.notify.notify_one();
        } else if newly_ready > 1 {
            self.notify.notify_waiters();
        }

        pushed
    }

    /// Push a single seed URL.
    pub fn push_one(&self, url: String, host: String) -> bool {
        self.push_batch(std::iter::once((url, host))) == 1
    }

    /// Pop the next ready crawl task for `worker_id`.
    /// Returns `None` when crawling is stopped or naturally completed.
    pub async fn pop(&self, worker_id: usize) -> Option<CrawlTask> {
        loop {
            if !self.running.load(Ordering::Relaxed) {
                return None;
            }

            // Register notification BEFORE inspecting state to eliminate lost wakeups.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if !self.running.load(Ordering::Relaxed) {
                return None;
            }

            // Park if paused or above target concurrency
            let paused = self.paused.load(Ordering::Relaxed);
            let target = self.target_concurrency.load(Ordering::Relaxed);
            if paused || worker_id >= target {
                if self.is_completed() {
                    return None;
                }
                notified.await;
                continue;
            }

            let maybe_task = {
                let mut guard = self.inner.lock();
                let inner = &mut *guard;
                if inner.completed {
                    return None;
                }

                let mut picked = None;
                while let Some(host_arc) = inner.ready_hosts.pop_front() {
                    if let Some(hq) = inner.hosts.get_mut(&host_arc) {
                        hq.in_ready_ring = false;
                        if hq.in_flight < self.per_host {
                            if let Some(url) = hq.urls.pop_front() {
                                hq.in_flight += 1;
                                inner.total_queued -= 1;
                                inner.total_in_flight += 1;

                                // Round-robin fairness: if this host still has URLs and capacity,
                                // put it at the back of ready_hosts.
                                if !hq.urls.is_empty() && hq.in_flight < self.per_host {
                                    hq.in_ready_ring = true;
                                    inner.ready_hosts.push_back(host_arc.clone());
                                }

                                self.queued_atomic.store(inner.total_queued, Ordering::Relaxed);
                                self.in_flight_atomic
                                    .store(inner.total_in_flight, Ordering::Relaxed);

                                picked = Some(CrawlTask {
                                    url,
                                    host: host_arc,
                                });
                                break;
                            }
                        }
                    }
                }

                if picked.is_none() && inner.total_queued == 0 && inner.total_in_flight == 0 {
                    inner.completed = true;
                    drop(guard);
                    self.notify.notify_waiters();
                    return None;
                }

                picked
            };

            if let Some(task) = maybe_task {
                return Some(task);
            }

            // Wait until a host finishes a request or new URLs arrive
            notified.await;
        }
    }

    /// Must be called when a worker finishes processing a task popped from this frontier.
    pub fn complete(&self, host: &Arc<str>) {
        let mut wake_one = false;
        let mut wake_all = false;

        {
            let mut inner = self.inner.lock();
            inner.total_in_flight = inner.total_in_flight.saturating_sub(1);

            let mut remove_host = false;
            if let Some(hq) = inner.hosts.get_mut(host) {
                hq.in_flight = hq.in_flight.saturating_sub(1);
                if !hq.urls.is_empty() && hq.in_flight < self.per_host && !hq.in_ready_ring {
                    hq.in_ready_ring = true;
                    inner.ready_hosts.push_back(host.clone());
                    wake_one = true;
                } else if hq.urls.is_empty() && hq.in_flight == 0 {
                    remove_host = true;
                }
            }
            if remove_host {
                inner.hosts.remove(host);
            }

            if inner.total_queued == 0 && inner.total_in_flight == 0 {
                inner.completed = true;
                wake_all = true;
            }

            self.queued_atomic.store(inner.total_queued, Ordering::Relaxed);
            self.in_flight_atomic
                .store(inner.total_in_flight, Ordering::Relaxed);
            self.active_hosts_atomic.store(inner.hosts.len(), Ordering::Relaxed);
        }

        if wake_all {
            self.notify.notify_waiters();
        } else if wake_one {
            self.notify.notify_one();
        }
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn toggle_pause(&self) -> bool {
        let prev = self.paused.fetch_xor(true, Ordering::SeqCst);
        let now_paused = !prev;
        if !now_paused {
            self.notify.notify_waiters();
        }
        now_paused
    }

    pub fn is_completed(&self) -> bool {
        self.inner.lock().completed
    }

    pub fn target_concurrency(&self) -> usize {
        self.target_concurrency.load(Ordering::Relaxed)
    }

    pub fn set_target_concurrency(&self, new_val: usize) -> usize {
        let clamped = new_val.clamp(1, 512);
        self.target_concurrency.store(clamped, Ordering::SeqCst);
        self.notify.notify_waiters();
        clamped
    }

    #[inline]
    pub fn queued(&self) -> usize {
        self.queued_atomic.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn in_flight(&self) -> usize {
        self.in_flight_atomic.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn active_hosts(&self) -> usize {
        self.active_hosts_atomic.load(Ordering::Relaxed)
    }

    pub fn dropped_overflow(&self) -> usize {
        self.inner.lock().dropped_overflow
    }

    pub fn record_seen_host(&self, host: &Arc<str>) {
        let mut s = self.seen_hosts.lock();
        if s.len() < 100_000 {
            s.insert(host.clone());
        }
    }

    pub fn total_unique_hosts(&self) -> usize {
        self.seen_hosts.lock().len()
    }
}
