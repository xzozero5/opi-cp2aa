//! In-RAM ring of recent log lines plus a broadcast channel, so the Web UI can show scrollback
//! and then stream live lines over a WebSocket. Doubles as a `tracing` layer.

use serde::Serialize;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

#[derive(Debug, Clone, Serialize)]
pub struct LogLine {
    pub seq: u64,
    pub ts_ms: u64,
    pub level: String,
    pub target: String,
    pub message: String,
}

const FILE_FLUSH_INTERVAL: Duration = Duration::from_secs(2);
const FILE_FLUSH_BYTES: usize = 4096;
pub const DAEMON_LOG_LIMIT: u64 = 2 * 1024 * 1024;

enum FileWorkerCmd {
    Line { bytes: Vec<u8>, sync_now: bool },
    Flush(mpsc::SyncSender<()>),
    Shutdown(mpsc::SyncSender<()>),
}

struct Inner {
    history: VecDeque<LogLine>,
    capacity: usize,
    next_seq: u64,
    file_tx: Option<mpsc::SyncSender<FileWorkerCmd>>,
}

#[derive(Clone)]
pub struct LogBus {
    inner: Arc<Mutex<Inner>>,
    tx: broadcast::Sender<LogLine>,
}

impl LogBus {
    pub fn new(capacity: usize) -> LogBus {
        Self::create(capacity, None)
    }

    /// Create an in-RAM log bus paired with a background wear-safe bounded file writer (`2 MiB +
    /// 2 MiB .previous`), flushing every 2 s or 4 KiB and calling `sync_data()` only on `ERROR`
    /// or explicit flush/shutdown.
    pub fn with_file(capacity: usize, path: impl Into<PathBuf>) -> LogBus {
        Self::create(capacity, Some(path.into()))
    }

    fn create(capacity: usize, file_path: Option<PathBuf>) -> LogBus {
        let (tx, _) = broadcast::channel(512);
        let file_tx = file_path.map(spawn_file_worker);
        LogBus {
            inner: Arc::new(Mutex::new(Inner {
                history: VecDeque::with_capacity(capacity),
                capacity,
                next_seq: 0,
                file_tx,
            })),
            tx,
        }
    }

    pub fn push(&self, level: &str, target: &str, message: String) {
        let ts_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let (line, file_tx) = {
            let mut g = self.inner.lock().unwrap();
            let seq = g.next_seq;
            g.next_seq += 1;
            let line = LogLine {
                seq,
                ts_ms,
                level: level.to_string(),
                target: target.to_string(),
                message,
            };
            if g.history.len() == g.capacity {
                g.history.pop_front();
            }
            g.history.push_back(line.clone());
            (line, g.file_tx.clone())
        };
        if let Some(ftx) = file_tx {
            let mut formatted = String::with_capacity(64 + line.message.len());
            let _ = writeln!(
                formatted,
                "{:>8}.{:03} {:5} {} {}",
                line.ts_ms / 1000,
                line.ts_ms % 1000,
                line.level,
                line.target,
                line.message
            );
            let _ = ftx.try_send(FileWorkerCmd::Line {
                bytes: formatted.into_bytes(),
                sync_now: line.level == "ERROR",
            });
        }
        let _ = self.tx.send(line);
    }

    /// Flush buffered daemon log lines to disk and `sync_data()`.
    pub fn flush_file(&self) {
        let ftx = self.inner.lock().unwrap().file_tx.clone();
        if let Some(tx) = ftx {
            let (ack_tx, ack_rx) = mpsc::sync_channel(1);
            if tx.send(FileWorkerCmd::Flush(ack_tx)).is_ok() {
                let _ = ack_rx.recv();
            }
        }
    }

    /// Flush, `sync_data()`, and cleanly stop the background daemon log writer before exit.
    pub fn shutdown_file(&self) {
        let ftx = self.inner.lock().unwrap().file_tx.take();
        if let Some(tx) = ftx {
            let (ack_tx, ack_rx) = mpsc::sync_channel(1);
            if tx.send(FileWorkerCmd::Shutdown(ack_tx)).is_ok() {
                let _ = ack_rx.recv();
            }
        }
    }

    pub fn history(&self) -> Vec<LogLine> {
        self.inner.lock().unwrap().history.iter().cloned().collect()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<LogLine> {
        self.tx.subscribe()
    }

    /// Render the current scrollback as a plain-text `.log` section for the diagnostic bundle.
    pub fn as_text(&self) -> String {
        use std::fmt::Write;
        let mut s = String::new();
        for l in self.history() {
            let _ = writeln!(
                s,
                "{:>8}.{:03} {:5} {} {}",
                l.ts_ms / 1000,
                l.ts_ms % 1000,
                l.level,
                l.target,
                l.message
            );
        }
        s
    }
}

/// A `tracing_subscriber` layer feeding the bus.
pub struct BusLayer {
    bus: LogBus,
}

impl BusLayer {
    pub fn new(bus: LogBus) -> BusLayer {
        BusLayer { bus }
    }
}

fn flush_file_buf(path: &Path, buf: &mut Vec<u8>, sync_data: bool) {
    if buf.is_empty() {
        return;
    }
    if let Err(e) = append_bounded_log(path, buf, DAEMON_LOG_LIMIT, sync_data) {
        eprintln!("cp2aa-daemon log write failed ({}): {e}", path.display());
    }
    buf.clear();
}

fn append_bounded_log(
    path: &Path,
    data: &[u8],
    limit: u64,
    sync_data: bool,
) -> std::io::Result<()> {
    use std::io::Write as _;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("log has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let data = &data[data.len().saturating_sub(limit as usize)..];
    let meta = std::fs::metadata(path).ok();
    let existed = meta.is_some();
    let size = meta.map(|m| m.len()).unwrap_or(0);
    let mut rotated = false;
    if size > 0 && size.saturating_add(data.len() as u64) > limit {
        std::fs::rename(path, path.with_extension("log.previous"))?;
        rotated = true;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(data)?;
    if sync_data {
        file.sync_data()?;
    }
    #[cfg(unix)]
    if !existed || rotated {
        std::fs::File::open(parent)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = (existed, rotated);
    Ok(())
}

fn spawn_file_worker(path: PathBuf) -> mpsc::SyncSender<FileWorkerCmd> {
    let (tx, rx) = mpsc::sync_channel::<FileWorkerCmd>(4096);
    std::thread::Builder::new()
        .name("cp2aa-daemon-log".into())
        .spawn(move || {
            let mut buf = Vec::with_capacity(FILE_FLUSH_BYTES * 2);
            let mut oldest_unsynced: Option<Instant> = None;
            loop {
                let cmd = if let Some(since) = oldest_unsynced {
                    let rem = FILE_FLUSH_INTERVAL.saturating_sub(since.elapsed());
                    match rx.recv_timeout(rem) {
                        Ok(c) => c,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            flush_file_buf(&path, &mut buf, false);
                            oldest_unsynced = None;
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            flush_file_buf(&path, &mut buf, true);
                            break;
                        }
                    }
                } else {
                    match rx.recv() {
                        Ok(c) => c,
                        Err(_) => break,
                    }
                };

                match cmd {
                    FileWorkerCmd::Line { bytes, sync_now } => {
                        if buf.is_empty() {
                            oldest_unsynced = Some(Instant::now());
                        }
                        buf.extend_from_slice(&bytes);
                        if sync_now {
                            flush_file_buf(&path, &mut buf, true);
                            oldest_unsynced = None;
                        } else if buf.len() >= FILE_FLUSH_BYTES {
                            flush_file_buf(&path, &mut buf, false);
                            oldest_unsynced = None;
                        }
                    }
                    FileWorkerCmd::Flush(ack) => {
                        flush_file_buf(&path, &mut buf, true);
                        oldest_unsynced = None;
                        let _ = ack.send(());
                    }
                    FileWorkerCmd::Shutdown(ack) => {
                        flush_file_buf(&path, &mut buf, true);
                        let _ = ack.send(());
                        break;
                    }
                }
            }
        })
        .expect("spawn cp2aa-daemon-log thread");
    tx
}

impl<S> tracing_subscriber::Layer<S> for BusLayer
where
    S: tracing::Subscriber,
{
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = MsgVisitor::default();
        event.record(&mut visitor);
        let meta = event.metadata();
        self.bus
            .push(meta.level().as_str(), meta.target(), visitor.message);
    }
}

#[derive(Default)]
struct MsgVisitor {
    message: String,
}

impl tracing::field::Visit for MsgVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            use std::fmt::Write;
            let _ = write!(self.message, "{value:?}");
        } else {
            use std::fmt::Write;
            let _ = write!(self.message, " {}={:?}", field.name(), value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_is_capped_and_sequenced() {
        let bus = LogBus::new(3);
        for i in 0..5 {
            bus.push("INFO", "t", format!("line {i}"));
        }
        let h = bus.history();
        assert_eq!(h.len(), 3);
        assert_eq!(h[0].message, "line 2");
        assert_eq!(h[0].seq, 2);
        assert_eq!(h[2].seq, 4);
    }

    #[tokio::test]
    async fn subscribers_get_live_lines() {
        let bus = LogBus::new(8);
        let mut rx = bus.subscribe();
        bus.push("WARN", "net", "hello".into());
        let l = rx.recv().await.unwrap();
        assert_eq!(l.level, "WARN");
        assert_eq!(l.message, "hello");
    }

    #[test]
    fn text_export_contains_lines() {
        let bus = LogBus::new(8);
        bus.push("INFO", "boot", "up".into());
        let t = bus.as_text();
        assert!(t.contains("INFO"));
        assert!(t.contains("boot up"));
    }

    #[test]
    fn file_log_batches_normal_lines_syncs_errors_and_shuts_down_cleanly() {
        let dir =
            std::env::temp_dir().join(format!("cp2aa-daemon-log-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("CP2AA-DAEMON.log");

        let bus = LogBus::with_file(16, &path);
        bus.push("INFO", "net", "buffered-info".into());
        bus.push("ERROR", "usb", "urgent-error".into());

        // ERROR triggers immediate sync_data() flush including prior buffered lines.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(content) = std::fs::read_to_string(&path) {
                if content.contains("urgent-error") {
                    assert!(content.contains("buffered-info"));
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        // Shutdown flushes and syncs trailing normal INFO lines immediately.
        bus.push("INFO", "exit", "final-trailing-line".into());
        bus.shutdown_file();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("final-trailing-line"));

        // Bounded rollover keeps current <= limit and rotates older block to .log.previous
        let prev = path.with_extension("log.previous");
        append_bounded_log(&dir.join("rot.log"), b"first\n", 10, false).unwrap();
        append_bounded_log(&dir.join("rot.log"), b"second\n", 10, false).unwrap();
        assert_eq!(
            std::fs::read(dir.join("rot.log.previous")).unwrap(),
            b"first\n"
        );
        assert_eq!(std::fs::read(dir.join("rot.log")).unwrap(), b"second\n");
        let _ = prev;

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
