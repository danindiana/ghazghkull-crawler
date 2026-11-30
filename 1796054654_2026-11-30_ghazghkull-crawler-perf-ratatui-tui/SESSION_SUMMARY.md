# Session Summary — Ghazghkull Crawler Performance & Ratatui TUI

- **Session Stamp:** `1796054654_2026-11-30_ghazghkull-crawler-perf-ratatui-tui`
- **Unix Timestamp:** `1796054654`
- **Date / Time:** `2026-11-30 10:04:14 CST`
- **Repository / Workspace:** `/home/jeb/programs/GhazghkullrustBFDNE`
- **Crate / Version:** `parallel_crawler` (`0.1.0` → `0.2.0`)
- **Toolchain:** `rustc 1.100.1` / `cargo 1.100.1`

---

## Session Objectives

1. Audit `parallel_crawler` (`src/main.rs` and `Cargo.toml`) for CPU, memory, concurrency, I/O, and correctness bottlenecks.
2. Refactor and optimize the crawler for high sustained throughput, bounded memory usage, deadlock freedom, and clean automatic termination.
3. Add a responsive, zero-overhead interactive terminal dashboard powered by **Ratatui** (`ratatui 0.28` + `crossterm 0.28`).
4. Verify correctness, TUI rendering, and performance improvements with automated unit, integration, and A/B parser benchmark tests.

---

## Summary of Changes

### Crate & Build Configuration
- Updated [`Cargo.toml`](../Cargo.toml):
  - Switched `reqwest` to `default-features = false` with `rustls-tls`, `http2`, `gzip`, `brotli`, `deflate`, `charset` (removed unused OpenSSL / `native-tls` linkage).
  - Added performance & TUI crates: `ahash`, `memchr`, `parking_lot`, `crossbeam-channel`, `ratatui`, `crossterm`.
  - Moved `tl`, `scraper`, and `urlencoding` to `[dev-dependencies]` for A/B parser benchmarking.
  - Added `[profile.release]` with `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `strip = true` (producing a **5.1 MB** stripped release binary at `target/release/parallel_crawler`).

### New Modular Source Structure (`src/`)
| File | Role |
|---|---|
| `src/main.rs` | CLI entry point, automatic TTY/TUI detection, graceful Ctrl-C handling, headless stats & final summary |
| `src/config.rs` | Backwards-compatible `clap` CLI `Args` + new flags (`--tui`, `--no-tui`, `--same-host`, `--max-pages`, `--max-body-bytes`, `--max-retries`) |
| `src/url_utils.rs` | Fast 128-bit dual-seed `AHash` URL fingerprinting, zero-alloc scheme filtering & host extraction, fast-path URL normalization |
| `src/parser.rs` | Zero-DOM SIMD (`memchr`) streaming HTML `<a href>` & `<base href>` extractor |
| `src/frontier.rs` | Host-aware round-robin concurrent `CrawlFrontier` with per-host fairness, pause/resume, dynamic concurrency, and clean termination |
| `src/writer.rs` | Dedicated OS writer thread (`tsv-writer`) with 256 KiB `BufWriter`s, batched page writes, and synchronous flush barriers |
| `src/stats.rs` | Lock-free atomic telemetry, per-host stats (`DashMap` with read-only fast path), and bounded recent-event ring buffer |
| `src/crawler.rs` | Continuous async worker pool, bounded response body reader, `Retry-After` + instant cancellation-aware retry loop |
| `src/tui.rs` | Interactive tabbed Ratatui dashboard (`[1] Crawler` + `[2] Files` tabs, sparklines, KPI cards, host table, scrollable feed, panic-safe terminal restoration) |
| `src/file_viewer.rs` | Fast Folder/File Viewer & 128 KiB instant previewer with directory navigation, live `/` filename filter, Name/Size/Newest sorting, and TSV/URL/Markdown highlighting |
| `src/tests.rs` | 8 unit, integration, TUI & file-viewer `TestBackend`, local HTTP server throughput, and legacy-vs-fast HTML parser benchmark tests |

### Workspace Cleanup
- Moved all **528** crawl output files (`*.txt`, `*.tsv`, and stray crawl outputs) from the repository root into [`crawl_outputs/`](../crawl_outputs/).
- Updated `--out` default to `crawl_outputs/crawl` and made `AsyncTsvWriter` auto-create parent directories so future runs keep the workspace root clean.

*(Legacy reference files `src/mainv2.rs` and `src/mainv3.rs` were left untouched.)*

---

## Headline Verification Results

- **Build:** `cargo build --offline --release` succeeded with **0 warnings** (`target/release/parallel_crawler`, 5.1 MB).
- **Tests:** `cargo test --offline --release -- --nocapture` — **7 passed, 0 failed**.
- **HTML Parser Speedup (300 iterations):**
  - 46.6 KB HTML with 250 links: **3.28× faster** (`46.94 ms` vs `153.83 ms` legacy `tl`).
  - 21 KB HTML with 0 links: **16.15× faster** (`2.78 ms` vs `44.98 ms` legacy `tl` + `scraper` fallback).
- **End-to-End Local HTTP Crawl (200-page graph, 32 workers):** **10.09 ms** (**20,234 pages/sec**, 0 errors, exact TSV output verified, automatic termination verified).

---

## Quick Start

```bash
# Launch with interactive Ratatui TUI (auto-enabled in a terminal; press Tab/2 for Files)
./target/release/parallel_crawler --start-url https://example.com --out crawl_outputs/crawl

# Open standalone Folder/File Viewer directly on crawl_outputs/ without starting a crawl
./target/release/parallel_crawler --browse

# Same-host crawl with higher concurrency and a page cap
./target/release/parallel_crawler --start-url https://example.com --same-host --max-pages 5000 --max-concurrent 128 --per-host 16

# Headless CLI mode (for scripts / pipelines)
./target/release/parallel_crawler --start-url https://example.com --no-tui --out crawl_outputs/crawl
```
