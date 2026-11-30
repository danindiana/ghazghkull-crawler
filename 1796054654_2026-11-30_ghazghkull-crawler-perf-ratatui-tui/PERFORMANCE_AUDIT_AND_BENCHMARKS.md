# Performance Audit & Benchmarks

- **Session Stamp:** `1796054654_2026-11-30_ghazghkull-crawler-perf-ratatui-tui`
- **Date:** `2026-11-30`

---

## Bottlenecks Identified in Original `src/main.rs`

### 1. Batch-Barrier Head-of-Line Blocking, Channel Deadlock, & Infinite Hang
- **Issue:** The original loop pulled up to `batch_size` (128) URLs and called `.buffer_unordered(max_concurrent).collect::<Vec<_>>().await`.
  - **Straggler Stalls:** If 127 requests finished in 40 ms and 1 request retried for 10+ seconds, all other 63 concurrency slots sat completely idle until the straggler finished.
  - **Deadlock:** Workers called `txc.send(u).await` on a bounded `mpsc::channel(20000)` while the sole consumer (`rx`) was blocked on `.collect().await`. Any batch discovering >20,000 links permanently deadlocked the crawler.
  - **No Termination:** `tx` remained alive in `main()` indefinitely, so `rx.recv().await` never returned `None` even when all work completed.
  - **Single-Host Starvation:** Naive FIFO ordering allowed 64 workers to dequeue URLs from the same host and block on that single host's `per_host` (8) semaphore, leaving 56 slots idle while other hosts waited behind them.
- **Resolution:** Built `CrawlFrontier` (`src/frontier.rs`) with per-host queues and a ready-host round-robin ring. Workers pull continuously with zero batch barriers, hosts at `per_host` capacity rotate out of the ready ring until a slot frees, pushing never blocks on consumer drain, and the frontier auto-completes cleanly when `total_queued == 0 && total_in_flight == 0`.

### 2. DOM Construction Overhead & 0-Link `scraper` Fallback Bug
- **Issue:** `extract_links_bytes` built a full `tl` DOM on every page. When a page legitimately had 0 links, `if !out.is_empty()` evaluated false and triggered a second full `html5ever`/`scraper` DOM parse + fresh `Selector::parse("a")` compilation. Pages with any non-UTF-8 byte were completely rejected.
- **Resolution:** Replaced with a zero-DOM SIMD (`memchr`) byte scanner (`src/parser.rs`) that jumps directly between `<` bytes, skips `<!-- comments -->`, `<script>`, and `<style>`, supports `<base href>`, decodes `&amp;`/`&#38;`/`&#x26;`, tolerates non-UTF-8 bytes outside `href`, and deduplicates raw `href` byte slices *before* URL resolution.

### 3. Redundant `Url::parse` Calls & Heap Allocations in Hot Loops
- **Issue:** For every link on every page:
  1. `resolve_absolute_url` re-parsed `base_url` from scratch.
  2. `is_valid_url` allocated a lowercased `String` and called `Url::parse` a second time.
  3. `is_crawlable` called `is_valid_url` (lowercasing + `Url::parse` a third time).
  4. `get_hostname` called `Url::parse` a fourth time.
  5. `normalize_url` re-stripped `www.` via `set_host()` on every relative link and always allocated/re-encoded query parameters.
- **Resolution (`src/url_utils.rs`):**
  - Parse and pre-normalize `base_url` (`www.` + default port) **once per page**.
  - Reject non-HTTP(S) schemes (`mailto:`, `javascript:`, `#`, etc.) via zero-allocation byte inspection before `base.join()`.
  - Check query strings with a zero-allocation pass and only re-serialize via `url::form_urlencoded::Serializer` when tracking params exist or params are unsorted.
  - Extract hosts with zero-allocation slice scanning (`extract_host_fast`).

### 4. Memory Overhead & Late Deduplication
- **Issue:** Stored full `String`s in both `crawled_urls: DashSet<String>` and `discovered_urls: DashSet<String>` (SipHash), and only checked/inserted `crawled_urls` *after* dequeuing—allowing popular links to be enqueued thousands of times.
- **Resolution:** Enqueue-time deduplication via `DashSet<u128, ahash::RandomState>` using dual-seed 128-bit AHash fingerprints (16 bytes/entry, zero heap allocations per entry, ~6–10× lower RAM footprint).

### 5. Blocking File I/O & Global Mutex Contention on Tokio Workers
- **Issue:** Every discovered link acquired a `std::sync::Mutex<BufWriter<File>>` (default 8 KiB buffer) inside async Tokio worker tasks, executing blocking `write()`/`flush()` syscalls directly on runtime threads.
- **Resolution:** Moved all file writing to a dedicated OS thread (`src/writer.rs`) with 256 KiB `BufWriter`s fed via lock-free `crossbeam-channel`, batching all newly discovered links for a page into a single `String` send.

### 6. Unbounded Body Reads, Missing Connect Timeout, & Slow Cancellation
- **Issue:** `resp.bytes().await` had no size cap (OOM risk on huge responses), `Client` had no `connect_timeout`, relative links used the pre-redirect URL as base, `SeqCst` atomics were used on hot counters, and `fetch_with_retry` ignored shutdown signals during backoff sleeps.
- **Resolution (`src/crawler.rs`):** Added `connect_timeout`, capped chunked body reading (`--max-body-bytes`, default 4 MiB), post-redirect base URL resolution, `Retry-After` support, `Relaxed` hot-path atomics, and `tokio::select!` cancellation on both network requests and retry sleeps.

---

## Measured Benchmark & Test Results

Command executed:
```bash
cargo test --offline --release -- --nocapture
```

### 1. HTML Link Extractor Benchmark (`bench_parser_vs_legacy`)
300 iterations on a ~46.6 KB realistic HTML page (250 links with duplicates, tracking query params, fragments, and embedded `<script>` fake links) and a ~21 KB 0-link HTML page:

| Workload | Legacy (`tl` + `scraper`) | Optimized (`memchr` zero-DOM) | Speedup |
|---|---:|---:|---:|
| 300 × 46.6 KB (250 links, 150 unique) | 153.83 ms | **46.94 ms** | **3.28× faster** |
| 300 × 21 KB (0 links) | 44.98 ms | **2.78 ms** | **16.15× faster** |

### 2. End-to-End Local HTTP Crawl (`test_end_to_end_local_http_crawl_and_throughput`)
200-page interconnected local HTTP/1.1 keep-alive graph (`max_concurrent = 32`, `per_host = 16`, TSV output enabled):

| Metric | Measured Result |
|---|---:|
| Total elapsed time | **10.09 ms** |
| Pages crawled | **200 / 200** |
| Unique links discovered | **200 / 200** |
| Sustained throughput | **20,234.2 pages/sec** |
| HTTP 2xx / Errors | **200 / 0** |
| TSV output integrity (`crawled.tsv` & `discovered.tsv`) | **200 / 200 lines verified** |
| Auto-termination (`frontier.is_completed()`) | **Passed** |

### 3. Unit & TUI Verification Suite
All 7 tests passed (`0.25s` total runtime):
- `tests::test_url_normalization_and_host_extraction` — OK
- `tests::test_parser_correctness_and_edge_cases` — OK
- `tests::test_parser_handles_non_utf8_bytes` — OK
- `tests::test_frontier_host_fairness_and_completion` — OK
- `tests::test_tui_renders_cleanly_at_multiple_sizes` (80×24, 120×35, 160×45) — OK
- `tests::bench_parser_vs_legacy` — OK
- `tests::test_end_to_end_local_http_crawl_and_throughput` — OK
