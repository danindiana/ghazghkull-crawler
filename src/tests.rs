use crate::config::CrawlConfig;
use crate::crawler::CrawlerEngine;
use crate::frontier::CrawlFrontier;
use crate::parser::extract_links_fast;
use crate::url_utils::{extract_host_fast, normalize_url_str, url_fingerprint};
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

// ---- Reference copy of original link extractor (for A/B performance comparison) ----
fn legacy_extract_links_bytes(body: &[u8], base_url: &str) -> Vec<String> {
    if let Ok(body_str) = std::str::from_utf8(body) {
        if let Ok(dom) = tl::parse(body_str, tl::ParserOptions::default()) {
            let mut out = Vec::new();
            for node in dom.nodes().iter() {
                if let Some(tag) = node.as_tag() {
                    if tag.name().as_utf8_str().eq_ignore_ascii_case("a") {
                        if let Some(attr) = tag.attributes().get("href").and_then(|v| v) {
                            let href_str = attr.as_utf8_str().trim().to_string();
                            if !href_str.is_empty() && !href_str.starts_with('#') {
                                let abs = legacy_resolve_absolute_url(base_url, &href_str);
                                if legacy_is_valid_url(&abs) {
                                    out.push(abs);
                                }
                            }
                        }
                    }
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }

    let Ok(body_str) = std::str::from_utf8(body) else {
        return Vec::new();
    };
    let doc = scraper::Html::parse_document(body_str);
    let a_sel = scraper::Selector::parse("a").unwrap();
    doc.select(&a_sel)
        .filter_map(|n| n.value().attr("href"))
        .filter(|h| !h.is_empty() && !h.starts_with('#'))
        .map(|href| legacy_resolve_absolute_url(base_url, href))
        .filter(|u| legacy_is_valid_url(u))
        .collect()
}

fn legacy_is_valid_url(url: &str) -> bool {
    let lu = url.to_ascii_lowercase();
    if lu.starts_with("mailto:")
        || lu.starts_with("tel:")
        || lu.starts_with("javascript:")
        || lu.starts_with("ftp:")
    {
        return false;
    }
    Url::parse(url).is_ok()
}

fn legacy_resolve_absolute_url(base_url: &str, rel: &str) -> String {
    if let Ok(b) = Url::parse(base_url) {
        if let Ok(mut abs) = b.join(rel) {
            abs.set_fragment(None);
            if let Some(port) = abs.port() {
                if (abs.scheme() == "http" && port == 80)
                    || (abs.scheme() == "https" && port == 443)
                {
                    let _ = abs.set_port(None);
                }
            }
            if let Some(h) = abs.host_str() {
                if h.starts_with("www.") {
                    let s = h[4..].to_string();
                    let _ = abs.set_host(Some(&s));
                }
            }
            if abs.path() == "/" {
                abs.set_path("");
            }
            if let Some(q) = abs.query() {
                let mut keep: Vec<(String, String)> =
                    url::form_urlencoded::parse(q.as_bytes())
                        .into_owned()
                        .filter(|(k, _)| {
                            !matches!(
                                k.as_str(),
                                "utm_source"
                                    | "utm_medium"
                                    | "utm_campaign"
                                    | "utm_term"
                                    | "utm_content"
                                    | "fbclid"
                                    | "gclid"
                                    | "ref"
                                    | "source"
                            )
                        })
                        .collect();
                if keep.is_empty() {
                    abs.set_query(None);
                } else {
                    keep.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
                    let mut s = String::new();
                    for (i, (k, v)) in keep.into_iter().enumerate() {
                        if i > 0 {
                            s.push('&');
                        }
                        s.push_str(&urlencoding::encode(&k));
                        s.push('=');
                        s.push_str(&urlencoding::encode(&v));
                    }
                    abs.set_query(Some(&s));
                }
            }
            return abs.to_string();
        }
    }
    rel.to_string()
}

#[test]
fn test_url_normalization_and_host_extraction() {
    assert_eq!(
        normalize_url_str("https://www.Example.COM:443/?utm_source=x&b=2&a=1#frag").unwrap(),
        "https://example.com/?a=1&b=2"
    );
    assert_eq!(
        normalize_url_str("http://www.example.com:80/").unwrap(),
        "http://example.com/"
    );
    assert_eq!(
        extract_host_fast("https://sub.example.com:8443/foo/bar?x=1"),
        Some("sub.example.com")
    );
    assert_eq!(
        extract_host_fast("http://127.0.0.1:8080/test"),
        Some("127.0.0.1")
    );
    assert_eq!(
        extract_host_fast("http://[::1]:8080/test"),
        Some("[::1]")
    );
    assert_ne!(
        url_fingerprint("https://example.com/a"),
        url_fingerprint("https://example.com/b")
    );
}

#[test]
fn test_parser_correctness_and_edge_cases() {
    let html = br##"
    <!DOCTYPE html>
    <html>
    <head>
        <base href="https://example.com/docs/">
        <style>/* <a href="https://evil.example/style">ignored</a> */</style>
        <script>var s = '<a href="https://evil.example/script">ignored</a>';</script>
    </head>
    <body>
        <!-- <a href="https://evil.example/comment">ignored</a> -->
        <a class="nav" HREF="page1.html?b=2&amp;a=1&amp;utm_source=foo#top">Page 1</a>
        <a href='page2.html'>Page 2</a>
        <a href=page3.html>Page 3</a>
        <a href="page1.html?a=1&b=2">Duplicate Page 1</a>
        <a href="mailto:test@example.com">Mail</a>
        <a href="javascript:void(0)">JS</a>
        <a href="#section">Anchor</a>
        <article data-href="https://evil.example/article">Not an anchor</article>
        <A href="https://www.other.org:443/path/">Other</A>
    </body>
    </html>
    "##;

    let links = extract_links_fast(html, "https://example.com/index.html");
    assert_eq!(
        links,
        vec![
            "https://example.com/docs/page1.html?a=1&b=2",
            "https://example.com/docs/page2.html",
            "https://example.com/docs/page3.html",
            "https://other.org/path/",
        ]
    );
}

#[test]
fn test_parser_handles_non_utf8_bytes() {
    let mut html = b"<html><body>latin1: ".to_vec();
    html.push(0xE9); // invalid UTF-8 byte
    html.extend_from_slice(b" <a href=\"/valid\">ok</a></body></html>");
    let links = extract_links_fast(&html, "https://example.com/");
    assert_eq!(links, vec!["https://example.com/valid"]);
}

#[tokio::test]
async fn test_frontier_host_fairness_and_completion() {
    let frontier = Arc::new(CrawlFrontier::new(2, 1000, 4));
    // Push 5 URLs for host-a and 2 URLs for host-b
    frontier.push_batch(vec![
        ("http://a.test/1".into(), "a.test".into()),
        ("http://a.test/2".into(), "a.test".into()),
        ("http://a.test/3".into(), "a.test".into()),
        ("http://a.test/4".into(), "a.test".into()),
        ("http://b.test/1".into(), "b.test".into()),
        ("http://b.test/2".into(), "b.test".into()),
    ]);

    // First two pops should round-robin across a.test and b.test
    let t1 = frontier.pop(0).await.unwrap();
    let t2 = frontier.pop(1).await.unwrap();
    assert_eq!(t1.host.as_ref(), "a.test");
    assert_eq!(t2.host.as_ref(), "b.test");

    // Next two pops take one more from each (both hit per_host=2)
    let t3 = frontier.pop(2).await.unwrap();
    let t4 = frontier.pop(3).await.unwrap();
    assert_eq!(t3.host.as_ref(), "a.test");
    assert_eq!(t4.host.as_ref(), "b.test");

    // Complete all and drain remaining 2 from a.test
    frontier.complete(&t1.host);
    frontier.complete(&t2.host);
    frontier.complete(&t3.host);
    frontier.complete(&t4.host);

    let t5 = frontier.pop(0).await.unwrap();
    let t6 = frontier.pop(1).await.unwrap();
    assert_eq!(t5.host.as_ref(), "a.test");
    assert_eq!(t6.host.as_ref(), "a.test");
    frontier.complete(&t5.host);
    frontier.complete(&t6.host);

    // Queue empty & in_flight == 0 -> must cleanly return None (no hang!)
    assert!(frontier.pop(0).await.is_none());
    assert!(frontier.is_completed());
}

#[test]
fn bench_parser_vs_legacy() {
    // Realistic ~45KB HTML document with 250 links (including duplicates & trackers)
    let mut doc = String::with_capacity(64 * 1024);
    doc.push_str("<!DOCTYPE html><html><head><title>Bench</title><script>var x='<a href=\"/no\"></a>';</script></head><body><div class=\"content\">");
    for i in 0..250 {
        doc.push_str(&format!(
            "<p>Paragraph {i} with some realistic body copy and markup <span class=\"tag\">rust</span> \
             <a class=\"btn\" href=\"/articles/post-{idx}?utm_source=feed&page={p}&sort=asc#comments\">Read more {i}</a></p>\n",
            idx = i % 150,
            p = i % 10
        ));
    }
    doc.push_str("</div></body></html>");
    let body = doc.as_bytes();
    let base = "https://www.example.com/news/";

    // Also test a 0-link HTML page (which triggered scraper fallback in legacy code!)
    let zero_link_html = format!(
        "<!DOCTYPE html><html><body>{}</body></html>",
        "<p>Just plain text without any anchors at all.</p>".repeat(400)
    );
    let zero_bytes = zero_link_html.as_bytes();

    let iters = 300;

    let t0 = Instant::now();
    let mut fast_count = 0usize;
    for _ in 0..iters {
        fast_count += extract_links_fast(body, base).len();
    }
    let fast_dur = t0.elapsed();

    let t1 = Instant::now();
    let mut legacy_count = 0usize;
    for _ in 0..iters {
        legacy_count += legacy_extract_links_bytes(body, base).len();
    }
    let legacy_dur = t1.elapsed();

    let t2 = Instant::now();
    for _ in 0..iters {
        assert!(extract_links_fast(zero_bytes, base).is_empty());
    }
    let fast_zero_dur = t2.elapsed();

    let t3 = Instant::now();
    for _ in 0..iters {
        assert!(legacy_extract_links_bytes(zero_bytes, base).is_empty());
    }
    let legacy_zero_dur = t3.elapsed();

    let speedup = legacy_dur.as_secs_f64() / fast_dur.as_secs_f64().max(1e-9);
    let zero_speedup = legacy_zero_dur.as_secs_f64() / fast_zero_dur.as_secs_f64().max(1e-9);

    eprintln!(
        "\n=== HTML Parser Benchmark ({iters} iterations x {:.1} KB) ===",
        body.len() as f64 / 1024.0
    );
    eprintln!(
        "  With 250 links: fast={:.2?} (unique={}) vs legacy={:.2?} (raw={}) => {:.2}x faster",
        fast_dur,
        fast_count / iters,
        legacy_dur,
        legacy_count / iters,
        speedup
    );
    eprintln!(
        "  With 0 links:   fast={:.2?} vs legacy(tl+scraper)={:.2?} => {:.2}x faster",
        fast_zero_dur, legacy_zero_dur, zero_speedup
    );

    assert_eq!(fast_count / iters, 150);
    assert!(speedup > 1.5, "Expected significant parser speedup, got {speedup:.2}x");
}

#[tokio::test]
async fn test_end_to_end_local_http_crawl_and_throughput() {
    // Spin up a lightweight local HTTP server serving a 200-page graph
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let total_pages: usize = 200;

    let server_handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut req_buf = [0u8; 2048];
                loop {
                    let n = match stream.read(&mut req_buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    let req_str = String::from_utf8_lossy(&req_buf[..n]);
                    let path = req_str
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");

                    let id: usize = path
                        .strip_prefix("/page/")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);

                    let mut body = String::with_capacity(512);
                    body.push_str("<html><body><h1>Page ");
                    body.push_str(&id.to_string());
                    body.push_str("</h1>");
                    // Link to 4 neighboring pages in the graph + 1 duplicate
                    for step in [1usize, 2, 7, 13] {
                        let next = (id + step) % total_pages;
                        body.push_str(&format!("<a href=\"/page/{next}\">p{next}</a>"));
                    }
                    body.push_str(&format!("<a href=\"/page/{id}#top\">self</a>"));
                    body.push_str("</body></html>");

                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    if stream.write_all(resp.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let tmp_prefix = format!("/tmp/ghaz_test_crawl_{}", std::process::id());
    let start_url = format!("http://{addr}/page/0");

    let cfg = CrawlConfig {
        start_url: start_url.clone(),
        start_host: Some("127.0.0.1".into()),
        out_prefix: tmp_prefix.clone(),
        enumerate_all: true,
        crawl_html_only: true,
        include_binaries: false,
        same_host: true,
        max_concurrent: 32,
        per_host: 16,
        buffer: 10_000,
        max_pages: None,
        max_body_bytes: 1024 * 1024,
        max_retries: 2,
        request_timeout_s: 5,
        stats_interval_s: 10,
        user_agent: "ghaz-test/0.2".into(),
    };

    let t0 = Instant::now();
    let engine = CrawlerEngine::new(cfg, false).unwrap();
    engine.start();
    engine.wait_and_flush().await.unwrap();
    let elapsed = t0.elapsed();

    server_handle.abort();

    let snap = engine.stats.snapshot(
        engine.frontier.in_flight(),
        engine.frontier.queued(),
        engine.frontier.active_hosts(),
    );

    eprintln!(
        "\n=== End-to-End Local HTTP Crawl ({total_pages} pages) ===\n  elapsed={:.2?} | crawled={} | discovered={} | rate={:.1} pages/s | 2xx={} | err={}",
        elapsed, snap.total_crawled, snap.total_discovered, snap.avg_pages_per_sec, snap.http_2xx, snap.errors
    );

    assert!(engine.frontier.is_completed(), "Frontier should terminate cleanly");
    assert_eq!(snap.total_crawled, total_pages);
    assert_eq!(snap.http_2xx, total_pages);
    assert_eq!(snap.errors, 0);

    // Verify TSV output files were flushed cleanly and contain expected lines
    let crawled_tsv = std::fs::read_to_string(format!("{tmp_prefix}.crawled.tsv")).unwrap();
    let discovered_tsv = std::fs::read_to_string(format!("{tmp_prefix}.discovered.tsv")).unwrap();
    assert_eq!(crawled_tsv.lines().count(), total_pages);
    assert_eq!(discovered_tsv.lines().count(), total_pages);

    let _ = std::fs::remove_file(format!("{tmp_prefix}.crawled.tsv"));
    let _ = std::fs::remove_file(format!("{tmp_prefix}.discovered.tsv"));
}

#[tokio::test]
async fn test_tui_renders_cleanly_at_multiple_sizes() {
    let tmp_prefix = format!("/tmp/ghaz_tui_test_{}", std::process::id());
    let cfg = CrawlConfig {
        start_url: "https://example.com/".into(),
        start_host: Some("example.com".into()),
        out_prefix: tmp_prefix.clone(),
        enumerate_all: true,
        crawl_html_only: true,
        include_binaries: false,
        same_host: false,
        max_concurrent: 64,
        per_host: 8,
        buffer: 20_000,
        max_pages: None,
        max_body_bytes: 4 * 1024 * 1024,
        max_retries: 3,
        request_timeout_s: 6,
        stats_interval_s: 5,
        user_agent: "ghaz-test/0.2".into(),
    };
    let engine = CrawlerEngine::new(cfg, false).unwrap();

    for (w, h) in [(80, 24), (120, 35), (160, 45)] {
        let backend = ratatui::backend::TestBackend::new(w, h);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                crate::tui::render_snapshot_for_test(
                    f,
                    Some(&engine),
                    crate::tui::ActiveTab::Crawler,
                    std::path::PathBuf::from("crawl_outputs"),
                )
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let mut rendered = String::new();
        for y in 0..h {
            for x in 0..w {
                rendered.push_str(buf[(x, y)].symbol());
            }
        }
        assert!(rendered.contains("GHAZGHKULL"));
        assert!(rendered.contains("Throughput"));
        assert!(rendered.contains("Top Hosts"));
        assert!(rendered.contains("Live Activity Feed"));

        // Also render the Files tab (both with crawler and standalone --browse mode)
        terminal
            .draw(|f| {
                crate::tui::render_snapshot_for_test(
                    f,
                    Some(&engine),
                    crate::tui::ActiveTab::Files,
                    std::path::PathBuf::from("crawl_outputs"),
                )
            })
            .unwrap();
        let buf_files = terminal.backend().buffer();
        let mut rendered_files = String::new();
        for y in 0..h {
            for x in 0..w {
                rendered_files.push_str(buf_files[(x, y)].symbol());
            }
        }
        assert!(rendered_files.contains("Preview:"));
        assert!(rendered_files.contains("crawl_outputs"));
        assert!(rendered_files.contains("Name"));

        terminal
            .draw(|f| {
                crate::tui::render_snapshot_for_test(
                    f,
                    None,
                    crate::tui::ActiveTab::Files,
                    std::path::PathBuf::from("crawl_outputs"),
                )
            })
            .unwrap();
        let buf_browse = terminal.backend().buffer();
        let mut rendered_browse = String::new();
        for y in 0..h {
            for x in 0..w {
                rendered_browse.push_str(buf_browse[(x, y)].symbol());
            }
        }
        assert!(rendered_browse.contains("FILE VIEWER"));
    }

    let _ = std::fs::remove_file(format!("{tmp_prefix}.crawled.tsv"));
    let _ = std::fs::remove_file(format!("{tmp_prefix}.discovered.tsv"));
}

#[test]
fn test_file_viewer_navigation_filter_and_sort() {
    let dir = std::path::PathBuf::from("crawl_outputs");
    assert!(dir.is_dir(), "crawl_outputs directory should exist");

    let mut fv = crate::file_viewer::FileViewerState::new(dir);
    assert!(fv.selected_entry().is_some());

    // Filter down to .tsv files
    fv.filter_text = ".tsv".into();
    fv.apply_filter();
    fv.sync_preview();
    let sel = fv.selected_entry().expect("expected .tsv files in crawl_outputs");
    assert!(sel.name.ends_with(".tsv"));

    // Cycle sort modes cleanly
    fv.cycle_sort();
    assert_eq!(fv.sort_mode, crate::file_viewer::SortMode::SizeDesc);
    fv.cycle_sort();
    assert_eq!(fv.sort_mode, crate::file_viewer::SortMode::ModifiedDesc);
    fv.cycle_sort();
    assert_eq!(fv.sort_mode, crate::file_viewer::SortMode::Name);
}
