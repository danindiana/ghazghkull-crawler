# Architecture & Ratatui TUI Guide

- **Session Stamp:** `1796054654_2026-11-30_ghazghkull-crawler-perf-ratatui-tui`
- **Date:** `2026-11-30`

---

## System Architecture

```mermaid
flowchart LR
    Seed["Start URL"] --> Frontier["CrawlFrontier (Host-Aware Round-Robin)"]
    Frontier --> Workers["Async Worker Pool (Tokio, Dynamic Concurrency)"]
    Workers --> HTTP["reqwest HTTP/2 + rustls-tls (Capped Body Read)"]
    HTTP --> Parser["SIMD memchr HTML Extractor (Zero-DOM)"]
    Parser --> Dedupe["128-bit AHash DashSets (seen_discovered / seen_crawl)"]
    Dedupe -->|New Crawl Targets| Frontier
    Dedupe -->|Batched Page String| Channel["Lock-Free crossbeam-channel"]
    Workers -->|Crawled Line| Channel
    Channel --> Writer["Dedicated OS Thread (256 KiB BufWriters)"]
    Writer --> Files["<out>.discovered.tsv & <out>.crawled.tsv"]
    Workers -.->|Relaxed Atomics + Event Ring| Stats["CrawlStats"]
    Stats -.->|12 FPS Polling| TUI["Ratatui TUI (Blocking Thread)"]
    TUI -.->|Pause / Concurrency / Stop| Frontier
```

### Design Principles
1. **Zero Blocking on Tokio Threads:** File I/O lives in `tsv-writer` (`std::thread`) and terminal I/O lives in `spawn_blocking` (`src/tui.rs`).
2. **Host-Fair Scheduling:** `CrawlFrontier` tracks `in_flight` per host internally and rotates saturated hosts out of `ready_hosts`, preventing single-host head-of-line blocking.
3. **Instant Graceful Shutdown:** Stopping via `q`, `Esc`, `Ctrl-C`, or `--max-pages` fires `shutdown_notify` (cancelling in-flight requests and retry sleeps via `tokio::select!`) and runs a synchronous barrier flush (`writer.flush_sync()`) before exit.

---

## Interactive Ratatui TUI (`src/tui.rs`)

The TUI launches automatically when `stdout` and `stdin` are interactive terminals. Use `--tui` to force it or `--no-tui` to run in headless CLI mode.

### Dashboard Layout
1. **Header Bar:** App badge, live state pill (`● RUNNING`, `⏸ PAUSED`, `⏹ STOPPING`, `✓ COMPLETE`), target start URL, `HH:MM:SS` elapsed clock, live concurrency & per-host cap, and output prefix.
2. **KPI Cards Row (4 columns):**
   - **Throughput:** Crawled pages (total + HTML), live 1s rolling `pages/s` + session average, and average latency (`ms`).
   - **Frontier & Discovery:** Unique discovered links (`links/s`), current queue depth + active host count, and total unique hosts seen (plus overflow drops if `--buffer` is reached).
   - **Workers & Bandwidth:** Live worker utilization `Gauge` (`in_flight / target_concurrency`), total downloaded MB, rolling `MB/s`, and average `MB/s`.
   - **HTTP Status:** Color-coded `2xx`, `3xx`, `4xx`, `5xx`, transport `Err`, and `Ret` (retries).
3. **Charts & Top Hosts Row:**
   - **Left:** Dual 60-second `Sparkline` charts for `Pages/sec` and `Links/sec` with current & peak indicators.
   - **Right:** Top Hosts `Table` sorted by pages crawled, showing active connections (`in_flight / per_host`), links discovered, errors, and MB transferred.
4. **Live Activity Feed:** Scrollable recent fetch log showing timestamp, color-coded HTTP status badge (`200`, `404`, `500`, `ERR`), request latency, links extracted, response size (KB), and URL / error detail.
5. **Footer Bar:** Keybinding legend.

### Interactive Keybindings

#### Global & Crawler Dashboard (`[1] Crawler`)
| Key | Action |
|---|---|
| `Tab`, `1`, `2`, `f` | Switch between **`[1] Crawler`** and **`[2] Files`** tabs |
| `Space` or `p` | Pause / Resume crawling live |
| `+` or `=` | Increase max worker concurrency on the fly (spawns additional workers as needed, up to 512) |
| `-` or `_` | Decrease max worker concurrency on the fly (excess workers park cleanly) |
| `e` | Toggle Activity Feed filter between **All** and **Errors Only** |
| `↑` / `k`, `↓` / `j` | Scroll the Activity Feed up / down |
| `g` / `G` | Jump to top / resume auto-following bottom of the Activity Feed |
| `q`, `Esc`, `Ctrl-C` | Gracefully stop crawling, flush all TSV writers, and restore terminal |

#### Folder & File Viewer (`[2] Files` or `--browse`)
| Key | Action |
|---|---|
| `↑` / `k`, `↓` / `j` | Navigate files (when File List focused) or scroll preview (when Preview focused) |
| `Enter`, `→`, `l` | Open directory or focus Preview pane for selected file |
| `←`, `h`, `Backspace` | Return to File List (from Preview) or navigate up to parent directory (`..`) |
| `PgUp` / `PgDn`, `Ctrl-u` / `Ctrl-d` | Scroll Preview pane by 15 lines regardless of focus |
| `/` | Live case-insensitive filename filter (`Enter` locks filter, `Esc` clears) |
| `s` | Cycle sort order (`Name` → `Size` → `Newest`) |
| `r` | Reload directory & refresh preview (great for inspecting live `.tsv` outputs) |
| `o` | Jump back to the default `crawl_outputs/` directory |
| `g` / `G` | Jump to first / last file (or top / bottom of preview) |

*(Preview reads are capped at 128 KiB / 2,000 lines with automatic binary detection so 35+ MB crawl outputs open instantaneously. A custom panic hook restores raw mode and exits the alternate screen even on unexpected panics.)*

---

## CLI Reference

| Flag | Default | Description |
|---|---|---|
| `--start-url <URL>` | *(required unless `--browse`)* | Starting URL to seed the crawl |
| `--out <PREFIX>` | `crawl_outputs/crawl` | Output prefix for `<prefix>.discovered.tsv` and `<prefix>.crawled.tsv` |
| `--browse` | `false` | Open the Ratatui TUI directly in Folder/File Viewer mode without crawling |
| `--browse-dir <DIR>` | `crawl_outputs` (or `.`) | Starting directory for the Folder/File Viewer |
| `--max-concurrent <N>` | `64` | Initial max concurrent worker tasks |
| `--per-host <N>` | `8` | Max simultaneous requests per host |
| `--timeout <SECS>` | `6` | Per-request timeout in seconds |
| `--buffer <N>` | `200000` | Max queued URLs in frontier (`0` = unbounded) |
| `--same-host` | `false` | Restrict crawling to the starting host (external links are still enumerated) |
| `--max-pages <N>` | *(none)* | Optional cap on total pages to crawl before auto-stopping |
| `--max-body-bytes <N>` | `4194304` | Max response body bytes to read per page (4 MiB) |
| `--max-retries <N>` | `3` | Max retry attempts on 429 / 5xx / transient network errors |
| `--enumerate-all <BOOL>` | `true` | Write all discovered unique links to `<out>.discovered.tsv` |
| `--crawl-html-only <BOOL>` | `true` | Only read/parse HTML bodies (unless `--include-binaries` is set) |
| `--include-binaries` | `false` | Download non-HTML response bodies as well |
| `--stats-interval <SECS>` | `5` | Periodic stats interval in headless CLI mode |
| `--user-agent <UA>` | Chrome 122 UA | Custom `User-Agent` header |
| `--tui` / `--no-tui` | auto-detect TTY | Force enable or disable the interactive Ratatui TUI |
