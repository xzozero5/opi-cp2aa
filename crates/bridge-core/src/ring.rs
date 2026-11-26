//! Single-producer / single-consumer ring of H.264 access units.
//!
//! Frames are `Bytes` (ref-counted slices of the sink's receive buffer), so handing one from the
//! Android-Auto reader thread to the AirPlay writer thread never copies the payload (GUARDRAIL 3).
//! When the consumer falls behind, whole frames are dropped at delivery boundaries — never a
//! partial access unit — and the drop is counted. The newest IDR is always retained so the next
//! delivered frame can decode.

use bytes::Bytes;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

/// Active producer owning [`VideoRing`] at a given moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoSource {
    #[default]
    TestPattern,
    AndroidAuto,
    Youtube,
}

#[derive(Debug, Clone)]
pub struct Frame {
    /// AVCC-framed access unit (4-byte length prefixes).
    pub data: Bytes,
    pub is_idr: bool,
    pub pts_90khz: u64,
}

struct Inner {
    queue: VecDeque<Frame>,
    capacity: usize,
    dropped: u64,
    delivered: u64,
    closed: bool,
    woken: bool,
    last_idr: Option<Frame>,
    needs_idr_sync: bool,
    idr_resync_requested: bool,
    active_source: VideoSource,
}

#[derive(Clone)]
pub struct VideoRing {
    inner: Arc<(Mutex<Inner>, Condvar)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, Default)]
pub struct RingStats {
    pub depth: usize,
    pub dropped: u64,
    pub delivered: u64,
}

impl VideoRing {
    pub fn new(capacity: usize) -> VideoRing {
        VideoRing {
            inner: Arc::new((
                Mutex::new(Inner {
                    queue: VecDeque::with_capacity(capacity),
                    capacity: capacity.max(1),
                    dropped: 0,
                    delivered: 0,
                    closed: false,
                    woken: false,
                    last_idr: None,
                    needs_idr_sync: true,
                    idr_resync_requested: false,
                    active_source: VideoSource::TestPattern,
                }),
                Condvar::new(),
            )),
        }
    }

    pub fn active_source(&self) -> VideoSource {
        self.inner.0.lock().unwrap().active_source
    }

    /// Atomically switch the sole active video producer, clearing queued frames and `last_idr`
    /// so frames/IDRs from the previous source can never mix with the new stream.
    pub fn set_active_source(&self, source: VideoSource) {
        let mut g = self.inner.0.lock().unwrap();
        let flushed = g.queue.len() as u64;
        g.queue.clear();
        g.dropped += flushed;
        g.last_idr = None;
        g.needs_idr_sync = true;
        g.idr_resync_requested = false;
        g.active_source = source;
    }

    fn push_locked(g: &mut Inner, cv: &Condvar, frame: Frame) {
        if frame.is_idr {
            g.last_idr = Some(frame.clone());
            g.needs_idr_sync = false;
            g.idr_resync_requested = false;
        } else if g.needs_idr_sync {
            g.dropped += 1;
            return;
        }
        if g.queue.len() >= g.capacity {
            g.queue.pop_front();
            g.dropped += 1;
            while g.queue.front().is_some_and(|f| !f.is_idr) {
                g.queue.pop_front();
                g.dropped += 1;
            }
            if g.queue.is_empty() && !frame.is_idr {
                g.needs_idr_sync = true;
                g.idr_resync_requested = true;
                g.dropped += 1;
                return;
            }
        }
        g.queue.push_back(frame);
        cv.notify_one();
    }

    /// Producer: never blocks. Drops the oldest frame(s) on overflow and maintains H.264 GOP
    /// reference continuity by never delivering orphaned P-frames after a drop.
    pub fn push(&self, frame: Frame) {
        let (m, cv) = &*self.inner;
        let mut g = m.lock().unwrap();
        Self::push_locked(&mut g, cv, frame);
    }

    /// Push a frame only when `source` currently owns the ring; stale producers are ignored.
    pub fn push_from(&self, source: VideoSource, frame: Frame) {
        let (m, cv) = &*self.inner;
        let mut g = m.lock().unwrap();
        if g.active_source != source {
            return;
        }
        Self::push_locked(&mut g, cv, frame);
    }

    /// Consumer: blocks until a frame is available or the ring is closed.
    pub fn pop_blocking(&self) -> Option<Frame> {
        let (m, cv) = &*self.inner;
        let mut g = m.lock().unwrap();
        loop {
            if let Some(f) = g.queue.pop_front() {
                g.delivered += 1;
                return Some(f);
            }
            if g.closed {
                return None;
            }
            g = cv.wait(g).unwrap();
        }
    }

    /// Wake any thread blocked in [`Self::wait_pop_or_wake`] immediately (e.g. for HID input).
    pub fn wake(&self) {
        let (m, cv) = &*self.inner;
        m.lock().unwrap().woken = true;
        cv.notify_all();
    }

    /// Consumer: wait up to `timeout` for a frame, waking immediately on push or close.
    pub fn wait_pop(&self, timeout: std::time::Duration) -> Option<Frame> {
        self.wait_pop_inner(timeout, false)
    }

    /// Consumer: wait up to `timeout` for a frame, waking immediately on push, close, or [`Self::wake`].
    pub fn wait_pop_or_wake(&self, timeout: std::time::Duration) -> Option<Frame> {
        self.wait_pop_inner(timeout, true)
    }

    fn wait_pop_inner(&self, timeout: std::time::Duration, honor_wake: bool) -> Option<Frame> {
        let (m, cv) = &*self.inner;
        let mut g = m.lock().unwrap();
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(f) = g.queue.pop_front() {
                g.delivered += 1;
                if honor_wake {
                    g.woken = false;
                }
                return Some(f);
            }
            if honor_wake && g.woken {
                g.woken = false;
                return None;
            }
            if g.closed {
                return None;
            }
            let now = std::time::Instant::now();
            let rem = match deadline.checked_duration_since(now) {
                Some(d) if !d.is_zero() => d,
                _ => return None,
            };
            let (next, res) = cv.wait_timeout(g, rem).unwrap();
            g = next;
            if res.timed_out() {
                if let Some(f) = g.queue.pop_front() {
                    g.delivered += 1;
                    if honor_wake {
                        g.woken = false;
                    }
                    return Some(f);
                }
                if honor_wake && g.woken {
                    g.woken = false;
                }
                return None;
            }
        }
    }

    pub fn try_pop(&self) -> Option<Frame> {
        let (m, _) = &*self.inner;
        let mut g = m.lock().unwrap();
        let f = g.queue.pop_front();
        if f.is_some() {
            g.delivered += 1;
        }
        f
    }

    /// The most recent IDR seen, for priming a freshly (re)connected screen.
    pub fn last_idr(&self) -> Option<Frame> {
        self.inner.0.lock().unwrap().last_idr.clone()
    }

    /// Atomically flush any stale pre-connection frames from the queue, require the next queued
    /// frame to be a fresh IDR (preventing `frame_num` gaps from orphaned P-frames!), and return
    /// the latest cached IDR for immediate screen priming.
    pub fn take_idr_and_resync(&self) -> Option<Frame> {
        let mut g = self.inner.0.lock().unwrap();
        let flushed = g.queue.len() as u64;
        g.queue.clear();
        g.dropped += flushed;
        g.needs_idr_sync = true;
        g.idr_resync_requested = false;
        g.last_idr.clone()
    }

    /// Returns `true` once if overflow forced an IDR resync wait before another IDR arrived.
    pub fn take_idr_resync_requested(&self) -> bool {
        std::mem::take(&mut self.inner.0.lock().unwrap().idr_resync_requested)
    }

    pub fn close(&self) {
        let (m, cv) = &*self.inner;
        m.lock().unwrap().closed = true;
        cv.notify_all();
    }

    pub fn stats(&self) -> RingStats {
        let g = self.inner.0.lock().unwrap();
        RingStats {
            depth: g.queue.len(),
            dropped: g.dropped,
            delivered: g.delivered,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(n: u8, idr: bool) -> Frame {
        Frame {
            data: Bytes::from(vec![n]),
            is_idr: idr,
            pts_90khz: n as u64 * 3000,
        }
    }

    #[test]
    fn fifo_order_and_zero_copy() {
        let r = VideoRing::new(4);
        let src = Bytes::from_static(&[1, 2, 3, 4]);
        let frame = Frame {
            data: src.slice(1..3),
            is_idr: true,
            pts_90khz: 0,
        };
        let ptr = frame.data.as_ptr();
        r.push(frame);
        r.push(f(9, false));
        let out = r.try_pop().unwrap();
        assert_eq!(out.data.as_ptr(), ptr); // same allocation, no copy
        assert_eq!(r.try_pop().unwrap().data[0], 9);
        assert!(r.try_pop().is_none());
    }

    #[test]
    fn overflow_drops_orphaned_p_frames_and_resyncs_on_next_idr() {
        let r = VideoRing::new(2);
        r.push(f(1, true));
        r.push(f(2, false));
        r.push(f(3, false)); // overflows GOP -> drops 1, 2, and orphaned P-frame 3!
        let s = r.stats();
        assert_eq!(s.depth, 0);
        assert_eq!(s.dropped, 3);
        // Subsequent P-frame before next IDR is also suppressed so decoder never sees broken refs
        r.push(f(4, false));
        assert!(r.try_pop().is_none());
        // Last IDR is preserved even though it was dropped from the queue
        assert_eq!(r.last_idr().unwrap().data[0], 1);
        // Next IDR cleanly resumes GOP delivery
        r.push(f(5, true));
        r.push(f(6, false));
        assert_eq!(r.try_pop().unwrap().data[0], 5);
        assert_eq!(r.try_pop().unwrap().data[0], 6);

        // take_idr_and_resync flushes stale P-frames and returns last_idr
        r.push(f(7, false));
        let primed = r.take_idr_and_resync().unwrap();
        assert_eq!(primed.data[0], 5);
        assert!(r.try_pop().is_none());
        r.push(f(8, false));
        assert!(r.try_pop().is_none());
        r.push(f(9, true));
        assert_eq!(r.try_pop().unwrap().data[0], 9);
    }

    #[test]
    fn blocking_pop_wakes_on_push_and_close() {
        let r = VideoRing::new(4);
        let r2 = r.clone();
        let h = std::thread::spawn(move || r2.pop_blocking().map(|f| f.data[0]));
        std::thread::sleep(std::time::Duration::from_millis(20));
        r.push(f(7, true));
        assert_eq!(h.join().unwrap(), Some(7));

        let r3 = r.clone();
        let h = std::thread::spawn(move || r3.pop_blocking());
        std::thread::sleep(std::time::Duration::from_millis(20));
        r.close();
        assert!(h.join().unwrap().is_none());
    }

    #[test]
    fn source_isolation_drops_inactive_producer_and_clears_last_idr() {
        let r = VideoRing::new(4);
        assert_eq!(r.active_source(), VideoSource::TestPattern);
        r.push_from(VideoSource::TestPattern, f(1, true));
        r.push_from(VideoSource::TestPattern, f(2, false));
        // Inactive AndroidAuto source must be dropped without touching queue or last_idr.
        r.push_from(VideoSource::AndroidAuto, f(9, true));
        assert_eq!(r.last_idr().unwrap().data[0], 1);

        // Switching to AndroidAuto flushes TestPattern frames and clears cached TestPattern IDR.
        r.set_active_source(VideoSource::AndroidAuto);
        assert_eq!(r.active_source(), VideoSource::AndroidAuto);
        assert!(r.last_idr().is_none());
        assert!(r.take_idr_and_resync().is_none());
        assert!(r.try_pop().is_none());

        // Stale TestPattern frames and leading AA P-frames are both dropped until an AA IDR.
        r.push_from(VideoSource::TestPattern, f(3, true));
        r.push_from(VideoSource::AndroidAuto, f(4, false));
        assert!(r.try_pop().is_none());

        r.push_from(VideoSource::AndroidAuto, f(5, true));
        r.push_from(VideoSource::AndroidAuto, f(6, false));
        assert_eq!(r.try_pop().unwrap().data[0], 5);
        assert_eq!(r.try_pop().unwrap().data[0], 6);

        // Switching back to TestPattern clears the AndroidAuto last_idr cleanly.
        r.set_active_source(VideoSource::TestPattern);
        assert!(r.last_idr().is_none());

        // Switching to Youtube isolates AndroidAuto and TestPattern frames cleanly.
        r.set_active_source(VideoSource::Youtube);
        assert_eq!(r.active_source(), VideoSource::Youtube);
        r.push_from(VideoSource::AndroidAuto, f(10, true));
        assert!(r.try_pop().is_none());
        r.push_from(VideoSource::Youtube, f(11, true));
        r.push_from(VideoSource::Youtube, f(12, false));
        assert_eq!(r.try_pop().unwrap().data[0], 11);
        assert_eq!(r.try_pop().unwrap().data[0], 12);
    }

    #[test]
    fn wait_pop_wakes_on_push_and_times_out() {
        let r = VideoRing::new(4);
        assert!(r.wait_pop(std::time::Duration::from_millis(15)).is_none());

        let r2 = r.clone();
        let t0 = std::time::Instant::now();
        let handle = std::thread::spawn(move || {
            r2.wait_pop(std::time::Duration::from_millis(500))
                .map(|frame| frame.data[0])
        });
        std::thread::sleep(std::time::Duration::from_millis(20));
        r.push(f(11, true));
        assert_eq!(handle.join().unwrap(), Some(11));
        assert!(t0.elapsed() < std::time::Duration::from_millis(350));

        r.close();
        assert!(r.wait_pop(std::time::Duration::from_millis(200)).is_none());
    }

    #[test]
    fn wait_pop_or_wake_unblocks_immediately_without_frames() {
        let r = VideoRing::new(4);

        // Pre-signaled wake returns immediately even when empty.
        r.wake();
        let t_pre = std::time::Instant::now();
        assert!(r
            .wait_pop_or_wake(std::time::Duration::from_millis(200))
            .is_none());
        assert!(t_pre.elapsed() < std::time::Duration::from_millis(15));

        // Waiting thread unblocks immediately (< 15 ms from wake()) on an empty ring.
        let r2 = r.clone();
        let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started2 = started.clone();
        let handle = std::thread::spawn(move || {
            started2.store(true, std::sync::atomic::Ordering::Release);
            r2.wait_pop_or_wake(std::time::Duration::from_millis(200))
        });
        while !started.load(std::sync::atomic::Ordering::Acquire) {
            std::thread::yield_now();
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        let t_wake = std::time::Instant::now();
        r.wake();
        assert!(handle.join().unwrap().is_none());
        assert!(
            t_wake.elapsed() < std::time::Duration::from_millis(15),
            "wait_pop_or_wake wake took {:?}",
            t_wake.elapsed()
        );
    }

    #[test]
    fn overflow_without_idr_requests_idr_resync_until_idr_arrives() {
        let r = VideoRing::new(2);
        r.push(Frame {
            data: Bytes::from_static(b"I0"),
            is_idr: true,
            pts_90khz: 1,
        });
        r.push(Frame {
            data: Bytes::from_static(b"P1"),
            is_idr: false,
            pts_90khz: 2,
        });
        // Overflow with another P-frame evicts the sole IDR -> sets idr_resync_requested once
        r.push(Frame {
            data: Bytes::from_static(b"P2"),
            is_idr: false,
            pts_90khz: 3,
        });
        assert!(r.take_idr_resync_requested());
        assert!(!r.take_idr_resync_requested());

        // Subsequent P-frame also overflows into wait, re-arming until an IDR clears it
        r.push(Frame {
            data: Bytes::from_static(b"I3"),
            is_idr: true,
            pts_90khz: 4,
        });
        assert!(!r.take_idr_resync_requested());
    }
}
