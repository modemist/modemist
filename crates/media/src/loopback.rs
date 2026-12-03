//! A test source (fake modules): the far end plays back what it hears.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

use crate::{BoxFuture, Endpoint, Error, FRAME_DURATION, FRAME_SAMPLES, Frame, RATE, Source};

/// The far end plays back what it hears after `delay` (zero: 500 ms), with
/// a short beep every two seconds when `beep` is set, so a silent line can
/// be told from a dead one.
#[derive(Clone, Copy, Debug, Default)]
pub struct Loopback {
    pub delay: Duration,
    pub beep: bool,
}

impl Loopback {
    /// Opens an endpoint directly (no runtime needed).
    pub fn endpoint(&self) -> LoopEndpoint {
        let d = if self.delay.is_zero() { Duration::from_millis(500) } else { self.delay };
        let lag = (d.as_millis() / FRAME_DURATION.as_millis()) as usize;
        LoopEndpoint {
            st: Mutex::new(LoopState {
                queue: VecDeque::new(),
                lag,
                playing: false,
                beep: self.beep,
                frames: 0,
                next: Instant::now(),
                closed: false,
            }),
        }
    }
}

impl Source for Loopback {
    fn name(&self) -> String {
        "loopback (test)".into()
    }

    fn open(&self) -> BoxFuture<'_, Result<Box<dyn Endpoint>, Error>> {
        let ep = self.endpoint();
        Box::pin(async move { Ok(Box::new(ep) as Box<dyn Endpoint>) })
    }
}

/// The endpoint of a [`Loopback`].
pub struct LoopEndpoint {
    st: Mutex<LoopState>,
}

struct LoopState {
    queue: VecDeque<Frame>, // frames heard, oldest first
    lag: usize,             // frames held back before playing
    playing: bool,
    beep: bool,
    frames: u64,
    next: Instant,
    closed: bool,
}

impl LoopEndpoint {
    fn state(&self) -> std::sync::MutexGuard<'_, LoopState> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Endpoint for LoopEndpoint {
    fn read_frame<'a>(&'a self, buf: &'a mut Frame) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            // one frame per 20 ms, like a sound card
            let at = {
                let mut st = self.state();
                let at = st.next;
                let now = Instant::now();
                st.next += FRAME_DURATION;
                if now.saturating_duration_since(at) > Duration::from_secs(1) {
                    st.next = now + FRAME_DURATION;
                }
                at
            };
            tokio::time::sleep_until(at).await;

            let mut st = self.state();
            if st.closed {
                return Err(Error::Closed);
            }
            buf.fill(0);
            if st.queue.len() >= st.lag {
                st.playing = true;
            }
            if st.playing
                && let Some(f) = st.queue.pop_front()
            {
                *buf = f;
            } else {
                st.playing = false;
            }
            if st.beep && st.frames % 100 < 5 {
                // 100 ms of 440 Hz every 2 s
                for (i, s) in buf.iter_mut().enumerate() {
                    let t = (st.frames as f64 * FRAME_SAMPLES as f64 + i as f64) / f64::from(RATE);
                    *s = s.saturating_add((3000.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as i16);
                }
            }
            st.frames += 1;
            Ok(())
        })
    }

    fn write_frame(&self, frame: &Frame) {
        let mut st = self.state();
        st.queue.push_back(*frame);
        let max = 2 * st.lag + 10;
        while st.queue.len() > max {
            st.queue.pop_front();
        }
    }

    fn close(&self) {
        self.state().closed = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn delays_and_paces() {
        let ep = Loopback { delay: Duration::from_millis(60), beep: false }.endpoint();
        let frame = [1234i16; FRAME_SAMPLES];
        ep.write_frame(&frame);
        ep.write_frame(&frame);
        ep.write_frame(&frame);
        let mut buf = [0i16; FRAME_SAMPLES];
        let start = std::time::Instant::now();
        ep.read_frame(&mut buf).await.unwrap();
        assert_eq!(buf[0], 1234, "first frame");
        for _ in 0..4 {
            ep.read_frame(&mut buf).await.unwrap();
        }
        let d = start.elapsed();
        assert!(d >= Duration::from_millis(70), "5 frames in {d:?}: not paced");
        assert_eq!(buf[0], 0, "queue should be empty");
        ep.close();
        assert!(matches!(ep.read_frame(&mut buf).await, Err(Error::Closed)));
    }

    #[tokio::test]
    async fn beeps() {
        let ep = Loopback { delay: Duration::from_millis(20), beep: true }.endpoint();
        let mut buf = [0i16; FRAME_SAMPLES];
        ep.read_frame(&mut buf).await.unwrap();
        assert!(buf.iter().any(|&s| s > 2000), "no beep in the first frame");
        for _ in 0..5 {
            ep.read_frame(&mut buf).await.unwrap();
        }
        assert!(buf.iter().all(|&s| s == 0), "the beep lasts 100 ms");
    }
}
