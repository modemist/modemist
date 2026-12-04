//! The card's side of a call, shared by the platform code: the capture
//! callback hands in whatever the card delivered, cut into 20 ms frames
//! here; the playback callback takes what the page sent, silence where
//! nothing is there in time.
//!
//! The page's voice is queued with a small cushion (40 ms before playing,
//! again after a gap) and cut back when it runs more than 120 ms ahead (the
//! page's clock a little faster than the card's), so the delay does not grow
//! over a long call. The same rules as the module's helper (module/voice/jitter.h).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use modemist_media::{BoxFuture, Endpoint, Error, FRAME_SAMPLES, Frame};
use tokio::sync::mpsc::{self, error::TrySendError};

/// Captured frames waiting to be read (0.5 s).
const QUEUE: usize = 25;
/// Queued before playing, after the start and after each gap (40 ms).
pub(crate) const PRIME: usize = 2 * FRAME_SAMPLES;
/// More queued than this is cut back to [`PRIME`] (120 ms).
pub(crate) const MAX_PLAY: usize = 6 * FRAME_SAMPLES;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What both callbacks and the endpoint share.
pub(crate) struct Shared {
    frames: Mutex<Option<mpsc::Sender<Frame>>>,
    pending: Mutex<Vec<i16>>,
    play: Mutex<Play>,
    pub(crate) counts: Counts,
}

#[derive(Default)]
struct Play {
    q: VecDeque<i16>,
    primed: bool,
}

/// Counters for the log when the endpoint closes.
#[derive(Default)]
pub(crate) struct Counts {
    pub(crate) captured: AtomicU64,
    pub(crate) dropped_in: AtomicU64,
    pub(crate) played: AtomicU64,
    pub(crate) silent: AtomicU64,
    pub(crate) gaps: AtomicU64,
    pub(crate) cut: AtomicU64,
}

impl Shared {
    pub(crate) fn new() -> (Arc<Shared>, mpsc::Receiver<Frame>) {
        let (tx, rx) = mpsc::channel(QUEUE);
        let s = Shared {
            frames: Mutex::new(Some(tx)),
            pending: Mutex::new(Vec::with_capacity(4 * FRAME_SAMPLES)),
            play: Mutex::new(Play::default()),
            counts: Counts::default(),
        };
        (Arc::new(s), rx)
    }

    /// The capture callback: whatever the card delivered.
    pub(crate) fn captured(&self, samples: &[i16]) {
        let mut pending = lock(&self.pending);
        pending.extend_from_slice(samples);
        let whole = pending.len() / FRAME_SAMPLES * FRAME_SAMPLES;
        if whole == 0 {
            return;
        }
        let tx = lock(&self.frames);
        if let Some(tx) = tx.as_ref() {
            for f in pending[..whole].as_chunks::<FRAME_SAMPLES>().0 {
                match tx.try_send(*f) {
                    Ok(()) => self.counts.captured.fetch_add(1, Ordering::Relaxed),
                    // nobody reads fast enough (or not attached yet): drop
                    Err(TrySendError::Full(_)) => self.counts.dropped_in.fetch_add(1, Ordering::Relaxed),
                    Err(TrySendError::Closed(_)) => 0,
                };
            }
        }
        drop(tx);
        pending.drain(..whole);
    }

    /// The playback callback: fills `out`, silence where nothing is queued.
    pub(crate) fn fill(&self, out: &mut [i16]) {
        let mut p = lock(&self.play);
        if !p.primed && p.q.len() >= PRIME.max(out.len()) {
            p.primed = true;
        }
        if p.primed && p.q.len() >= out.len() {
            let n = out.len();
            for (o, s) in out.iter_mut().zip(p.q.drain(..n)) {
                *o = s;
            }
            self.counts.played.fetch_add(1, Ordering::Relaxed);
        } else {
            if p.primed {
                p.primed = false;
                self.counts.gaps.fetch_add(1, Ordering::Relaxed);
            }
            out.fill(0);
            self.counts.silent.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The page's voice, to be played.
    fn queue(&self, frame: &Frame) {
        let mut p = lock(&self.play);
        p.q.extend(frame.iter().copied());
        if p.q.len() > MAX_PLAY {
            let cut = p.q.len() - PRIME;
            p.q.drain(..cut);
            self.counts.cut.fetch_add(cut as u64, Ordering::Relaxed);
        }
    }

    /// No more frames: a pending read ends (closed, or the card went away).
    pub(crate) fn end_reads(&self) {
        lock(&self.frames).take();
    }
}

/// What stops the platform's side (synchronously: no callback runs after).
pub(crate) type Stop = Box<dyn FnOnce() + Send>;

/// The module's card, open for one call.
pub struct CardEndpoint {
    shared: Arc<Shared>,
    frames: tokio::sync::Mutex<mpsc::Receiver<Frame>>,
    stop: Mutex<Option<Stop>>,
    name: String,
}

impl CardEndpoint {
    pub(crate) fn new(shared: Arc<Shared>, frames: mpsc::Receiver<Frame>, stop: Stop, name: String) -> CardEndpoint {
        CardEndpoint { shared, frames: tokio::sync::Mutex::new(frames), stop: Mutex::new(Some(stop)), name }
    }

    /// One line for the log: frames each way, silence, gaps, cuts.
    pub fn summary(&self) -> String {
        let c = &self.shared.counts;
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        format!(
            "{}: {} frames from the card ({} dropped, not read in time); into it {} periods of the page's voice, {} of silence ({} gaps), {} samples cut (ahead)",
            self.name,
            g(&c.captured),
            g(&c.dropped_in),
            g(&c.played),
            g(&c.silent),
            g(&c.gaps),
            g(&c.cut)
        )
    }
}

impl Endpoint for CardEndpoint {
    fn read_frame<'a>(&'a self, buf: &'a mut Frame) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            match self.frames.lock().await.recv().await {
                Some(f) => {
                    *buf = f;
                    Ok(())
                }
                None => Err(Error::Ended),
            }
        })
    }

    fn write_frame(&self, frame: &Frame) {
        self.shared.queue(frame);
    }

    fn close(&self) {
        let stop = lock(&self.stop).take();
        if let Some(stop) = stop {
            stop();
            self.shared.end_reads();
        }
    }

    fn discard_queued(&self) {
        if let Ok(mut rx) = self.frames.try_lock() {
            while rx.try_recv().is_ok() {}
        }
        lock(&self.shared.pending).clear();
    }
}

impl Drop for CardEndpoint {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> (CardEndpoint, Arc<Shared>, Arc<std::sync::atomic::AtomicBool>) {
        let (shared, rx) = Shared::new();
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s = stopped.clone();
        let ep = CardEndpoint::new(shared.clone(), rx, Box::new(move || s.store(true, Ordering::SeqCst)), "test".into());
        (ep, shared, stopped)
    }

    #[tokio::test]
    async fn capture_is_cut_into_frames() {
        let (ep, shared, _) = endpoint();
        let samples: Vec<i16> = (0..400).collect();
        shared.captured(&samples[..100]); // not a whole frame yet
        shared.captured(&samples[100..400]); // 400: two frames and 80 over
        let mut f = [0; FRAME_SAMPLES];
        ep.read_frame(&mut f).await.unwrap();
        assert_eq!((f[0], f[159]), (0, 159));
        ep.read_frame(&mut f).await.unwrap();
        assert_eq!((f[0], f[159]), (160, 319));
        // what it heard before the answer goes
        shared.captured(&[7; FRAME_SAMPLES]);
        ep.discard_queued();
        shared.captured(&[9; FRAME_SAMPLES]);
        ep.read_frame(&mut f).await.unwrap();
        assert_eq!(f[0], 9);
        // a slow reader: frames are dropped, not queued without end
        for _ in 0..QUEUE + 5 {
            shared.captured(&[1; FRAME_SAMPLES]);
        }
        assert_eq!(shared.counts.dropped_in.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn playback_cushion_gaps_and_cuts() {
        let (ep, shared, _) = endpoint();
        let mut out = [5i16; FRAME_SAMPLES];
        shared.fill(&mut out);
        assert!(out.iter().all(|&s| s == 0), "nothing yet: silence");
        ep.write_frame(&[1; FRAME_SAMPLES]);
        shared.fill(&mut out);
        assert_eq!(out[0], 0, "one frame is not the 40 ms cushion");
        ep.write_frame(&[2; FRAME_SAMPLES]);
        shared.fill(&mut out);
        assert_eq!(out[0], 1);
        shared.fill(&mut out);
        assert_eq!(out[0], 2);
        shared.fill(&mut out);
        assert_eq!((out[0], shared.counts.gaps.load(Ordering::Relaxed)), (0, 1), "a gap: silence");
        // far ahead (7 frames = 140 ms > 120): cut back to the cushion, newest kept
        for v in 10..17 {
            ep.write_frame(&[v; FRAME_SAMPLES]);
        }
        assert_eq!(lock(&shared.play).q.len(), PRIME);
        shared.fill(&mut out);
        assert_eq!(out[0], 15);
        // CoreAudio may ask for other sizes
        let mut odd = [0i16; 100];
        shared.fill(&mut odd);
        assert_eq!(odd[0], 16);
    }

    #[tokio::test]
    async fn close_stops_once_and_ends_reads() {
        let (ep, shared, stopped) = endpoint();
        ep.close();
        assert!(stopped.load(Ordering::SeqCst));
        let mut f = [0; FRAME_SAMPLES];
        assert!(matches!(ep.read_frame(&mut f).await, Err(Error::Ended)));
        shared.captured(&[1; FRAME_SAMPLES]); // a late callback is harmless
        ep.close();
        assert!(ep.summary().starts_with("test: 0 frames"));
    }
}
