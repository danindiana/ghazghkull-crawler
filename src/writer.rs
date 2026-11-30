use crossbeam_channel::{unbounded, RecvTimeoutError, Sender};
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const BUF_CAPACITY: usize = 256 * 1024; // 256 KiB per file buffer
const FLUSH_INTERVAL: Duration = Duration::from_millis(500);

enum WriteMsg {
    Discovered(String),
    Crawled(String),
    Flush(crossbeam_channel::Sender<()>),
}

/// Non-blocking TSV writer backed by a dedicated OS thread.
///
/// Async worker tasks format an entire page's lines into a single `String` and send it
/// over a lock-free channel, completely removing blocking disk syscalls and mutex
/// contention from the Tokio worker pool.
pub struct AsyncTsvWriter {
    tx: Option<Sender<WriteMsg>>,
    handle: Option<JoinHandle<io::Result<()>>>,
}

impl AsyncTsvWriter {
    pub fn new(discovered_path: &str, crawled_path: &str) -> io::Result<Self> {
        for p in [discovered_path, crawled_path] {
            if let Some(parent) = Path::new(p).parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
        }
        let f_disc = File::create(discovered_path)?;
        let f_crawl = File::create(crawled_path)?;
        let (tx, rx) = unbounded::<WriteMsg>();

        let handle = thread::Builder::new()
            .name("tsv-writer".into())
            .spawn(move || {
                let mut w_disc = BufWriter::with_capacity(BUF_CAPACITY, f_disc);
                let mut w_crawl = BufWriter::with_capacity(BUF_CAPACITY, f_crawl);
                let mut dirty_disc = false;
                let mut dirty_crawl = false;
                let mut last_flush = Instant::now();

                loop {
                    match rx.recv_timeout(FLUSH_INTERVAL) {
                        Ok(msg) => {
                            match msg {
                                WriteMsg::Discovered(buf) => {
                                    let _ = w_disc.write_all(buf.as_bytes());
                                    dirty_disc = true;
                                }
                                WriteMsg::Crawled(buf) => {
                                    let _ = w_crawl.write_all(buf.as_bytes());
                                    dirty_crawl = true;
                                }
                                WriteMsg::Flush(ack) => {
                                    let _ = w_disc.flush();
                                    let _ = w_crawl.flush();
                                    dirty_disc = false;
                                    dirty_crawl = false;
                                    last_flush = Instant::now();
                                    let _ = ack.send(());
                                    continue;
                                }
                            }
                            // Drain any additional queued messages quickly without sleeping
                            for _ in 0..256 {
                                match rx.try_recv() {
                                    Ok(WriteMsg::Discovered(buf)) => {
                                        let _ = w_disc.write_all(buf.as_bytes());
                                        dirty_disc = true;
                                    }
                                    Ok(WriteMsg::Crawled(buf)) => {
                                        let _ = w_crawl.write_all(buf.as_bytes());
                                        dirty_crawl = true;
                                    }
                                    Ok(WriteMsg::Flush(ack)) => {
                                        let _ = w_disc.flush();
                                        let _ = w_crawl.flush();
                                        dirty_disc = false;
                                        dirty_crawl = false;
                                        last_flush = Instant::now();
                                        let _ = ack.send(());
                                        break;
                                    }
                                    Err(_) => break,
                                }
                            }

                            if last_flush.elapsed() >= FLUSH_INTERVAL {
                                if dirty_disc {
                                    let _ = w_disc.flush();
                                    dirty_disc = false;
                                }
                                if dirty_crawl {
                                    let _ = w_crawl.flush();
                                    dirty_crawl = false;
                                }
                                last_flush = Instant::now();
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            if dirty_disc {
                                let _ = w_disc.flush();
                                dirty_disc = false;
                            }
                            if dirty_crawl {
                                let _ = w_crawl.flush();
                                dirty_crawl = false;
                            }
                            last_flush = Instant::now();
                        }
                        Err(RecvTimeoutError::Disconnected) => {
                            // Channel closed: final flush & exit
                            w_disc.flush()?;
                            w_crawl.flush()?;
                            return Ok(());
                        }
                    }
                }
            })?;

        Ok(Self {
            tx: Some(tx),
            handle: Some(handle),
        })
    }

    #[inline]
    pub fn send_discovered_batch(&self, batch: String) {
        if batch.is_empty() {
            return;
        }
        if let Some(ref tx) = self.tx {
            let _ = tx.send(WriteMsg::Discovered(batch));
        }
    }

    #[inline]
    pub fn send_crawled_line(&self, line: String) {
        if line.is_empty() {
            return;
        }
        if let Some(ref tx) = self.tx {
            let _ = tx.send(WriteMsg::Crawled(line));
        }
    }

    /// Synchronously barrier-flush all previously sent writes to disk.
    pub fn flush_sync(&self) {
        if let Some(ref tx) = self.tx {
            let (ack_tx, ack_rx) = crossbeam_channel::bounded(1);
            if tx.send(WriteMsg::Flush(ack_tx)).is_ok() {
                let _ = ack_rx.recv();
            }
        }
    }

    /// Close channel, drain all remaining buffered writes, flush files, and join writer thread.
    pub fn shutdown(&mut self) -> io::Result<()> {
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            match handle.join() {
                Ok(res) => res,
                Err(_) => Ok(()),
            }
        } else {
            Ok(())
        }
    }
}

impl Drop for AsyncTsvWriter {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}
