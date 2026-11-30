<div align="center">

<img src="assets/logo.png" alt="Ghazghkull Crawler Logo" width="220" />

# Ghazghkull Crawler (`ghazghkull-crawler`)

### High-Performance Concurrent Rust Web Crawler & Enumerator with Interactive Ratatui TUI

[![Rust](https://img.shields.io/badge/Rust-2021%20Edition-orange?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Tokio](https://img.shields.io/badge/Async-Tokio%201.x-000000?logo=rust&logoColor=white)](https://tokio.rs/)
[![Ratatui](https://img.shields.io/badge/TUI-Ratatui%200.28-1f6feb?logo=terminal&logoColor=white)](https://ratatui.rs/)
[![TLS](https://img.shields.io/badge/TLS-rustls%20%2B%20HTTP%2F2-238636)](https://github.com/rustls/rustls)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![GitHub repo size](https://img.shields.io/github/repo-size/danindiana/ghazghkull-crawler?color=8957e5)](https://github.com/danindiana/ghazghkull-crawler)
[![GitHub last commit](https://img.shields.io/github/last-commit/danindiana/ghazghkull-crawler?color=3fb950)](https://github.com/danindiana/ghazghkull-crawler)
[![GitHub stars](https://img.shields.io/github/stars/danindiana/ghazghkull-crawler?style=social)](https://github.com/danindiana/ghazghkull-crawler)

**20,000+ pages/sec local throughput • Zero-DOM SIMD (`memchr`) HTML link extraction • Host-aware round-robin scheduler • 128-bit AHash deduplication • Built-in interactive Ratatui dashboard & large-file browser**

</div>

---

## Table of Contents

- [Overview](#overview)
- [Key Features](#key-features)
- [System Architecture](#system-architecture)
- [How It Works — Deep Dive](#how-it-works--deep-dive)
  - [1. Host-Aware Round-Robin Frontier](#1-host-aware-round-robin-frontier)
  - [2. Zero-DOM SIMD HTML Link Extraction & URL Normalization](#2-zero-dom-simd-html-link-extraction--url-normalization)
  - [3. 128-Bit AHash Enqueue-Time Deduplication](#3-128-bit-ahash-enqueue-time-deduplication)
  - [4. Non-Blocking Batched TSV Writer Thread](#4-non-blocking-batched-tsv-writer-thread)
- [Interactive Ratatui TUI & Built-In File Viewer](#interactive-ratatui-tui--built-in-file-viewer)
  - [Keybindings](#keybindings)
- [Performance Benchmarks](#performance-benchmarks)
- [Installation & Building](#installation--building)
- [Usage Examples](#usage-examples)
- [CLI Reference](#cli-reference)
- [Output Formats](#output-formats)
- [Project Layout](#project-layout)
- [Diagrams](#diagrams)
- [Testing & Verification](#testing--verification)
- [License](#license)

---

## Overview

**Ghazghkull Crawler** (`parallel_crawler` / `ghaz-gull-thraka`) is a high-throughput, low-memory concurrent web crawler and link enumerator written in Rust. It is engineered from the ground up to sustain maximum concurrency without head-of-line blocking, bounded-channel deadlocks, DOM parser bloat, or Tokio runtime disk stalls—while providing a live, interactive **Ratatui** terminal UI for real-time observability, live concurrency tuning, and instant output file browsing.

---

## Key Features

- **Host-Aware Round-Robin Frontier (`src/frontier.rs`):** Continuously dispatches URLs across ready hosts, rotating saturated hosts (`in_flight == per_host`) out of the ready ring so workers never stall on slow servers or single-host semaphores.
- **Zero-DOM SIMD HTML Link Extractor (`src/parser.rs`):** Uses `memchr` to scan raw HTML bytes directly between `<` tags with zero DOM allocations. Skips `<!-- comments -->`, `<script>`, and `<style>`, respects `<base href>`, decodes HTML entities (`&amp;`, `&#38;`, `&#x26;`), and handles non-UTF-8 pages cleanly.
- **Fast URL Normalization & 128-Bit Fingerprinting (`src/url_utils.rs`):** Pre-normalizes base hosts once per page, strips tracking query parameters (`utm_*`, `fbclid`, `gclid`, `ref`, `source`), sorts query parameters with a zero-allocation fast path, and deduplicates at enqueue time via `DashSet<u128, ahash::RandomState>` (16 bytes/URL, zero heap allocations per seen URL).
- **Non-Blocking OS Disk Writer (`src/writer.rs`):** Batches all discovered links per page into a single buffer and sends it over a lock-free `crossbeam-channel` to a dedicated OS thread with 256 KiB `BufWriter`s and synchronous flush barriers on shutdown.
- **Hardened HTTP/2 + `rustls-tls` Engine (`src/crawler.rs`):** Zero OpenSSL dependency, connection timeouts, capped streaming body reads (`--max-body-bytes`), `Retry-After` support, post-redirect base URL resolution, and instant `tokio::select!` cancellation on `q` / `Ctrl-C`.
- **Interactive Tabbed Ratatui TUI (`src/tui.rs`, `src/file_viewer.rs`):**
  - **`[1] Crawler` Tab:** Real-time KPI cards, worker utilization gauge, 60-second `Pages/sec` & `Links/sec` sparklines, top-hosts table, scrollable activity/error feed, live pause/resume, and live `+/-` concurrency scaling.
  - **`[2] Files` Tab (or standalone `--browse`):** Built-in folder/file browser and 128 KiB instant previewer for `crawl_outputs/` (opens 35+ MB `.txt`/`.tsv` files instantaneously) with live `/` filename filtering, Name/Size/Newest sorting, binary detection, and TSV/URL/Markdown highlighting.

---

## System Architecture

Ghazghkull isolates async network I/O, disk I/O, and terminal rendering across three independent execution planes so neither disk flushes nor terminal redraws can ever block the Tokio worker pool:

<p align="center">
  <a href="diagrams/architecture.svg">
    <img src="diagrams/architecture.png" alt="Ghazghkull System Architecture" width="100%" />
  </a>
  <br/>
  <sub><em>System Architecture &amp; Threading Model — View <a href="diagrams/architecture.svg">SVG</a> | <a href="diagrams/architecture.png">PNG</a> | <a href="diagrams/architecture.dot">DOT source</a></em></sub>
</p>

---

## How It Works — Deep Dive

### 1. Host-Aware Round-Robin Frontier

Traditional async crawlers often pull fixed batches (`batch_size = 128`) and wait for `.buffer_unordered().collect().await` or use a single FIFO queue backed by per-host semaphores. That causes four classic failure modes:
1. **Tail-latency straggler stalls:** One slow retry stalls all other workers until the batch barrier completes.
2. **Bounded-channel deadlocks:** Workers awaiting `tx.send().await` block forever if a batch emits more links than the channel capacity while the consumer waits on `.collect().await`.
3. **Single-host starvation:** 500 links from one host fill the front of a FIFO queue, causing all `max_concurrent` workers to park on a single host's `per_host` semaphore while other hosts starve behind them.
4. **Infinite hang on completion:** Holding a channel sender in `main()` prevents `rx.recv().await` from ever closing.

`CrawlFrontier` (`src/frontier.rs`) solves all four cleanly using per-host `VecDeque` queues paired with a `ready_hosts` round-robin ring:

<p align="center">
  <a href="diagrams/frontier_scheduling.svg">
    <img src="diagrams/frontier_scheduling.png" alt="Host-Aware Frontier Scheduling" width="100%" />
  </a>
  <br/>
  <sub><em>Legacy Batch Barrier vs Host-Aware Round-Robin Frontier — View <a href="diagrams/frontier_scheduling.svg">SVG</a> | <a href="diagrams/frontier_scheduling.png">PNG</a> | <a href="diagrams/frontier_scheduling.dot">DOT source</a></em></sub>
</p>

- Only hosts with `!urls.is_empty() && in_flight < per_host` live in `ready_hosts`.
- Popping a URL increments `in_flight` and rotates the host to the back of `ready_hosts` (if it still has capacity), guaranteeing round-robin fairness across domains.
- Calling `complete(host)` decrements `in_flight`, re-admits the host if queued URLs remain, cleans up empty host entries, and automatically marks the crawl **completed** once `total_queued == 0 && total_in_flight == 0`.
- Uses `tokio::sync::Notify` with `.enable()` registered *before* acquiring the `parking_lot::Mutex` to guarantee zero lost wakeups.

---

### 2. Zero-DOM SIMD HTML Link Extraction & URL Normalization

Instead of constructing an entire DOM tree (`tl` / `scraper` / `html5ever`) just to find `<a href="...">` attributes, `extract_links_fast` (`src/parser.rs`) scans raw HTML bytes directly with SIMD `memchr`:

<p align="center">
  <a href="diagrams/parser_pipeline.svg">
    <img src="diagrams/parser_pipeline.png" alt="SIMD HTML Parser Pipeline" width="100%" />
  </a>
  <br/>
  <sub><em>Zero-DOM SIMD HTML Parser &amp; URL Normalization Pipeline — View <a href="diagrams/parser_pipeline.svg">SVG</a> | <a href="diagrams/parser_pipeline.png">PNG</a> | <a href="diagrams/parser_pipeline.dot">DOT source</a></em></sub>
</p>

1. **Base URL Pre-Normalization:** Parses `final_url` (post-redirect) **once** per page and strips `www.` and default ports (`:80` / `:443`) up front so every `base.join(...)` inherits the normalized host without repeating IDNA host parsing.
2. **SIMD Tag Jumping:** Jumps straight from `<` to `<` via `memchr(b'<', ...)`, skipping `<!-- comments -->`, `<script>...</script>`, and `<style>...</style>` blocks so JavaScript string literals never generate bogus URLs.
3. **Raw Slice Pre-Deduplication:** Inserts raw `&[u8]` `href` slices into a per-page `AHashSet<&[u8]>` *before* entity decoding, `Url::join`, or normalization—skipping repeated navigation/footer links in nanoseconds.
4. **Zero-Allocation Fast Paths:** Rejects non-HTTP(S) schemes (`mailto:`, `javascript:`, `tel:`, `#`, `data:`, etc.) with zero allocations, uses `Cow<'_, str>` for `&amp;` entity decoding, and inspects query strings without allocating when no tracking parameters exist and keys are already sorted.

---

### 3. 128-Bit AHash Enqueue-Time Deduplication

Storing full `String`s in two global `DashSet<String>` tables consumes ~200+ MB per million URLs and causes heavy heap fragmentation. Ghazghkull computes a **128-bit dual-seed `AHash` fingerprint** (`u128`) and stores it in `DashSet<u128, ahash::RandomState>`:
- **16 bytes per URL** with zero heap allocations per entry.
- Collision probability at $10^9$ unique URLs is $\approx 10^{-21}$.
- Deduplicates **at enqueue time** (`seen_crawl.insert(fp)`) so popular URLs are never pushed into the frontier more than once.

---

### 4. Non-Blocking Batched TSV Writer Thread

Every worker formats all newly discovered links for a crawled page into a single `String` buffer and sends one message through a lock-free `crossbeam-channel` to the dedicated `tsv-writer` OS thread (`src/writer.rs`):
- Writes into **256 KiB `BufWriter<File>`** buffers for both `<out>.discovered.tsv` and `<out>.crawled.tsv`.
- Flushes every 500 ms when idle and supports a synchronous barrier flush (`flush_sync()`) during shutdown so output files are guaranteed 100% complete on disk before exit.
- Automatically creates missing parent directories (e.g., `crawl_outputs/`).

---

## Interactive Ratatui TUI & Built-In File Viewer

The TUI automatically activates in interactive terminals (or pass `--tui` / `--no-tui`) and runs at ~12 FPS on a dedicated blocking thread, reading lock-free atomic snapshots so it adds near-zero overhead to crawl workers. A custom panic hook guarantees your terminal is always cleanly restored.

<p align="center">
  <a href="diagrams/tui_architecture.svg">
    <img src="diagrams/tui_architecture.png" alt="Ratatui TUI Architecture" width="100%" />
  </a>
  <br/>
  <sub><em>Ratatui Tabbed Dashboard &amp; File Viewer Architecture — View <a href="diagrams/tui_architecture.svg">SVG</a> | <a href="diagrams/tui_architecture.png">PNG</a> | <a href="diagrams/tui_architecture.dot">DOT source</a></em></sub>
</p>

### Keybindings

#### Global & Crawler Dashboard (`[1] Crawler`)
| Key | Action |
|---|---|
| `Tab`, `1`, `2`, `f` | Switch between **`[1] Crawler`** and **`[2] Files`** tabs |
| `Space` or `p` | Pause / Resume crawling live |
| `+` or `=` | Increase max worker concurrency live (spawns new workers dynamically up to 512) |
| `-` or `_` | Decrease max worker concurrency live (excess workers park cleanly) |
| `e` | Toggle Live Activity Feed between **All Events** and **Errors Only** |
| `↑` / `k`, `↓` / `j` | Scroll Live Activity Feed |
| `g` / `G` | Jump to top / resume auto-following bottom of Activity Feed |
| `q`, `Esc`, `Ctrl-C` | Gracefully stop crawling, barrier-flush TSV writers, and exit |

#### Folder & File Viewer (`[2] Files` or `--browse`)
| Key | Action |
|---|---|
| `↑` / `k`, `↓` / `j` | Move file selection (File List focused) or scroll preview (Preview focused) |
| `Enter`, `→`, `l` | Open directory or focus Preview pane for selected file |
| `←`, `h`, `Backspace` | Return focus to File List or navigate up to parent directory (`..`) |
| `PgUp` / `PgDn`, `Ctrl-u` / `Ctrl-d` | Scroll Preview pane by 15 lines from anywhere |
| `/` | Open live case-insensitive filename filter (`Enter` locks, `Esc` clears) |
| `s` | Cycle sort order (`Name` → `Size` → `Newest`) |
| `r` | Reload directory & refresh current file preview (inspect growing `.tsv` files live) |
| `o` | Jump back to the default `crawl_outputs/` folder |
| `g` / `G` | Jump to first / last entry (or top / bottom of preview) |

---

## Performance Benchmarks

Measured with `cargo test --offline --release -- --nocapture` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`):

| Benchmark | Legacy (`v0.1` `tl` + `scraper`) | Optimized (`v0.2` SIMD `memchr`) | Improvement |
|---|---:|---:|---:|
| HTML Parser — 300 × 46.6 KB (250 links, 150 unique) | 149.27 – 153.83 ms | **46.94 – 48.22 ms** | **3.10× – 3.28× faster** |
| HTML Parser — 300 × 21 KB (0 links, triggered `scraper`) | 43.17 – 44.98 ms | **2.52 – 2.78 ms** | **16.15× – 17.34× faster** |
| End-to-End Local HTTP Crawl (200-page graph, 32 workers) | *(blocked/hung on exit)* | **9.57 – 10.09 ms (20,234 – 21,552 pages/s)** | **0 errors, clean auto-exit** |
| Release Binary Size (`strip = true`, no OpenSSL) | — | **5.2 MB** | Lean static rustls build |

---

## Installation & Building

### Prerequisites
- Rust toolchain (`rustc` + `cargo`, Edition 2021+)
- *(Optional)* Graphviz (`dot`) only if regenerating diagrams from `diagrams/*.dot`

### Build Release Binary
```bash
git clone https://github.com/danindiana/ghazghkull-crawler.git
cd ghazghkull-crawler
cargo build --release
```

The optimized binary is written to `target/release/parallel_crawler`.

---

## Usage Examples

```bash
# 1. Crawl with interactive Ratatui TUI (auto-enabled in a TTY; outputs saved to crawl_outputs/)
./target/release/parallel_crawler --start-url https://example.com

# 2. Same-host crawl with custom output prefix, higher concurrency, and a page limit
./target/release/parallel_crawler \
  --start-url https://example.com \
  --out crawl_outputs/example \
  --same-host \
  --max-concurrent 128 \
  --per-host 16 \
  --max-pages 5000

# 3. Open the standalone Ratatui Folder/File Viewer directly without crawling
./target/release/parallel_crawler --browse
./target/release/parallel_crawler --browse --browse-dir ./crawl_outputs

# 4. Headless CLI mode for scripts, cron jobs, or log redirection
./target/release/parallel_crawler \
  --start-url https://example.com \
  --out crawl_outputs/headless_run \
  --no-tui \
  --stats-interval 5
```

---

## CLI Reference

| Option | Default | Description |
|---|---|---|
| `--start-url <URL>` | *(required unless `--browse`)* | Starting URL to seed the crawl |
| `--out <PREFIX>` | `crawl_outputs/crawl` | Output prefix for `<prefix>.discovered.tsv` and `<prefix>.crawled.tsv` |
| `--max-concurrent <N>` | `64` | Initial max concurrent worker tasks (dynamically adjustable in TUI) |
| `--per-host <N>` | `8` | Max simultaneous requests per host |
| `--timeout <SECS>` | `6` | Per-request timeout in seconds (`connect_timeout` auto-derived 2–5s) |
| `--buffer <N>` | `200000` | Max queued URLs in frontier (`0` = unbounded) |
| `--same-host` | `false` | Restrict crawling to the starting host (external links are still enumerated) |
| `--max-pages <N>` | *(none)* | Optional cap on total pages crawled before auto-stopping |
| `--max-body-bytes <N>` | `4194304` | Max response body bytes read per page (4 MiB) |
| `--max-retries <N>` | `3` | Max retry attempts on HTTP 429 / 5xx / transient transport errors |
| `--enumerate-all <BOOL>` | `true` | Record every unique discovered link to `<out>.discovered.tsv` |
| `--crawl-html-only <BOOL>` | `true` | Only download/parse HTML bodies (unless `--include-binaries` is set) |
| `--include-binaries` | `false` | Download non-HTML response bodies as well |
| `--stats-interval <SECS>` | `5` | Periodic stats interval in headless CLI mode |
| `--user-agent <UA>` | Chrome 122 UA | Custom `User-Agent` header |
| `--tui` / `--no-tui` | auto-detect TTY | Force enable or disable the interactive Ratatui TUI |
| `--browse` | `false` | Launch Ratatui directly into the Folder/File Viewer without crawling |
| `--browse-dir <DIR>` | `crawl_outputs` (or `.`) | Starting directory for the Folder/File Viewer |

---

## Output Formats

Each crawl writes two clean tab-separated (`.tsv`) files inside the configured `--out` directory (default `crawl_outputs/`):

1. **`<out>.crawled.tsv`** — Every fetched URL and its response `Content-Type`:
   ```tsv
   https://example.com/	text/html; charset=UTF-8
   https://example.com/about	text/html; charset=UTF-8
   ```
2. **`<out>.discovered.tsv`** — Every unique normalized link discovered alongside its parent source URL:
   ```tsv
   https://example.com/about	https://example.com/
   https://iana.org/domains/example	https://example.com/
   ```

---

## Project Layout

```text
ghazghkull-crawler/
├── Cargo.toml                 # Dependencies & LTO release profile
├── LICENSE                    # MIT License
├── README.md                  # Full documentation & benchmarks
├── assets/
│   └── logo.png               # Ork-themed Ghazghkull Crawler emblem logo
├── diagrams/                  # Graphviz sources (.dot) + rendered .svg & .png visuals
│   ├── architecture.{dot,svg,png}
│   ├── frontier_scheduling.{dot,svg,png}
│   ├── parser_pipeline.{dot,svg,png}
│   └── tui_architecture.{dot,svg,png}
├── src/
│   ├── main.rs                # CLI entrypoint, TTY auto-detection, headless & TUI wiring
│   ├── config.rs              # clap Args & CrawlConfig
│   ├── crawler.rs             # Worker pool, HTTP/2 client, capped body read, retry/cancel
│   ├── frontier.rs            # Host-aware round-robin concurrent CrawlFrontier
│   ├── parser.rs              # Zero-DOM SIMD memchr HTML link extractor
│   ├── url_utils.rs           # Fast normalization, host extraction & 128-bit AHash FP
│   ├── writer.rs              # Dedicated OS TSV writer thread with 256 KiB BufWriters
│   ├── stats.rs               # Lock-free atomics, host telemetry & recent event ring
│   ├── tui.rs                 # Tabbed Ratatui dashboard & live controls
│   ├── file_viewer.rs         # Fast directory browser & 128 KiB instant file previewer
│   └── tests.rs               # Unit, integration, TUI TestBackend & parser benchmarks
└── crawl_outputs/             # Default output folder (gitignored)
```

---

## Diagrams

All diagrams in [`diagrams/`](diagrams/) are generated from Graphviz `.dot` source files and committed in `.dot`, `.svg`, and `.png` formats:

- **System Architecture:** [`architecture.dot`](diagrams/architecture.dot) · [`architecture.svg`](diagrams/architecture.svg) · [`architecture.png`](diagrams/architecture.png)
- **Frontier Scheduling:** [`frontier_scheduling.dot`](diagrams/frontier_scheduling.dot) · [`frontier_scheduling.svg`](diagrams/frontier_scheduling.svg) · [`frontier_scheduling.png`](diagrams/frontier_scheduling.png)
- **SIMD Parser Pipeline:** [`parser_pipeline.dot`](diagrams/parser_pipeline.dot) · [`parser_pipeline.svg`](diagrams/parser_pipeline.svg) · [`parser_pipeline.png`](diagrams/parser_pipeline.png)
- **Ratatui TUI Architecture:** [`tui_architecture.dot`](diagrams/tui_architecture.dot) · [`tui_architecture.svg`](diagrams/tui_architecture.svg) · [`tui_architecture.png`](diagrams/tui_architecture.png)

To regenerate all images after editing any `.dot` file:
```bash
for f in diagrams/*.dot; do
  base="${f%.dot}"
  dot -Tsvg "$f" -o "${base}.svg"
  dot -Tpng -Gdpi=150 "$f" -o "${base}.png"
done
```

---

## Testing & Verification

Run the full unit, integration, TUI `TestBackend`, local HTTP throughput, and parser A/B benchmark test suite:

```bash
cargo test --release -- --nocapture
```

---

## License

Licensed under the [MIT License](LICENSE).
