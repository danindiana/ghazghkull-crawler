mod config;
mod crawler;
mod file_viewer;
mod frontier;
mod parser;
mod stats;
mod tui;
mod url_utils;
mod writer;

#[cfg(test)]
mod tests;

use clap::Parser;
use config::{Args, CrawlConfig};
use crawler::CrawlerEngine;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::signal::ctrl_c;
use tokio::time::sleep;
use tui::{ActiveTab, TuiLaunchConfig};

fn resolve_browse_dir(args: &Args) -> PathBuf {
    if let Some(ref d) = args.browse_dir {
        let p = PathBuf::from(d);
        if p.is_dir() {
            return p;
        }
    }
    // Prefer parent directory of --out if it exists (e.g. crawl_outputs)
    if let Some(parent) = Path::new(&args.out_prefix).parent() {
        if !parent.as_os_str().is_empty() && parent.is_dir() {
            return parent.to_path_buf();
        }
    }
    let default_outputs = PathBuf::from("crawl_outputs");
    if default_outputs.is_dir() {
        return default_outputs;
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let args = Args::parse();
    let browse_dir = resolve_browse_dir(&args);

    // Standalone Folder/File Viewer mode (--browse)
    if args.browse {
        let launch = TuiLaunchConfig {
            initial_tab: ActiveTab::Files,
            browse_dir,
        };
        let tui_res = tokio::task::spawn_blocking(move || tui::run_tui(None, launch)).await;
        if let Ok(Err(e)) = tui_res {
            eprintln!("TUI error: {e}");
        }
        return Ok(());
    }

    let cfg = CrawlConfig::from_args(&args);

    let use_tui = if args.tui {
        true
    } else if args.no_tui {
        false
    } else {
        io::stdout().is_terminal() && io::stdin().is_terminal()
    };

    let engine = CrawlerEngine::new(cfg.clone(), !use_tui)?;

    // Start crawling
    engine.start();

    if use_tui {
        // Run Ratatui TUI on a dedicated blocking thread so terminal polling never stalls Tokio
        let eng_tui = Arc::clone(&engine);
        let launch = TuiLaunchConfig {
            initial_tab: ActiveTab::Crawler,
            browse_dir,
        };
        let tui_res =
            tokio::task::spawn_blocking(move || tui::run_tui(Some(eng_tui), launch)).await;

        // Ensure crawler stops once user exits TUI
        engine.stop();
        engine.wait_and_flush().await?;

        if let Ok(Err(e)) = tui_res {
            eprintln!("TUI error: {e}");
        }
    } else {
        eprintln!(
            "▶ Starting crawl\n  start: {}\n  out:   {}\n  conc:  {} (per-host {})\n  host:  {}",
            cfg.start_url,
            cfg.out_prefix,
            cfg.max_concurrent,
            cfg.per_host,
            if cfg.same_host {
                cfg.start_host.as_deref().unwrap_or("same-host")
            } else {
                "all hosts"
            }
        );

        // Ctrl-C handler
        {
            let eng_sig = Arc::clone(&engine);
            tokio::spawn(async move {
                let _ = ctrl_c().await;
                eprintln!("\n⏹️  Ctrl-C received. Stopping gracefully…");
                eng_sig.stop();
            });
        }

        // Periodic stats printer
        let stats_handle = {
            let eng_st = Arc::clone(&engine);
            let iv = Duration::from_secs(cfg.stats_interval_s);
            tokio::spawn(async move {
                while eng_st.frontier.is_running() && !eng_st.frontier.is_completed() {
                    sleep(iv).await;
                    if !eng_st.frontier.is_running() || eng_st.frontier.is_completed() {
                        break;
                    }
                    print_stats(&eng_st);
                }
            })
        };

        engine.wait_and_flush().await?;
        stats_handle.abort();
    }

    print_final_summary(&engine);
    Ok(())
}

fn print_stats(engine: &CrawlerEngine) {
    let snap = engine.stats.snapshot(
        engine.frontier.in_flight(),
        engine.frontier.queued(),
        engine.frontier.active_hosts(),
    );
    eprintln!(
        "📊 crawled={} html={} discovered={} queue={} inflight={} hosts={} rate={:.1}/s ({:.2} MB/s) 2xx={} 3xx={} 4xx={} 5xx={} err={} ret={}",
        snap.total_crawled,
        snap.html_pages,
        snap.total_discovered,
        snap.queued,
        snap.in_flight,
        snap.active_hosts,
        snap.avg_pages_per_sec,
        snap.avg_mb_per_sec,
        snap.http_2xx,
        snap.http_3xx,
        snap.http_4xx,
        snap.http_5xx,
        snap.errors,
        snap.retried,
    );
}

fn print_final_summary(engine: &CrawlerEngine) {
    let snap = engine.stats.snapshot(
        engine.frontier.in_flight(),
        engine.frontier.queued(),
        engine.frontier.active_hosts(),
    );
    let mb = snap.bytes_downloaded as f64 / (1024.0 * 1024.0);
    eprintln!(
        "✅ Done in {:.2}s | crawled={} ({:.1}/s) | discovered={} ({:.0}/s) | data={:.2} MB ({:.2} MB/s) | 2xx={} 4xx={} 5xx={} err={} | out={}.{{crawled,discovered}}.tsv",
        snap.elapsed_secs,
        snap.total_crawled,
        snap.avg_pages_per_sec,
        snap.total_discovered,
        snap.avg_links_per_sec,
        mb,
        snap.avg_mb_per_sec,
        snap.http_2xx,
        snap.http_4xx,
        snap.http_5xx,
        snap.errors,
        engine.cfg.out_prefix,
    );
}
