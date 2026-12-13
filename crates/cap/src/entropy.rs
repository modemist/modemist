//! Random numbers soon after power-on, for HTTPS inside a module (Linux).
//!
//! A module's kernel may hand out random numbers only long after power-on:
//! the FM650's (4.14, no hardware random source) says "crng init done"
//! about 120 s after it, and HTTPS waits for that (loading its key and every
//! handshake need them). Plain HTTP works meanwhile, but the home-screen app
//! (HTTPS only) could not connect for two minutes after the box was
//! plugged in.
//!
//! Kernels from 5.4 on do not wait that long: when nothing has filled the
//! pool yet, `getrandom()` makes the entropy itself from the jitter between
//! the CPU and the timer (`try_to_generate_entropy`: the clock read again
//! and again is mixed into the pool, and 1 bit is credited for each timer
//! tick). [`seed`] does the same from user space on an older kernel, with
//! the same clock: it mixes every reading into the kernel's pool
//! (`RNDADDENTROPY`, which needs root) and credits 1 bit for every 4 ms
//! spent so, as a kernel with HZ=250 would, until the kernel is ready.

#[cfg(target_os = "linux")]
pub use linux::*;

/// Whether the steps between clock readings differ (a clock too coarse to
/// see the jitter, or stuck, gives the same step every time: no credit).
pub fn jitters(readings: &[u64]) -> bool {
    let mut steps = readings.windows(2).map(|w| w[1].wrapping_sub(w[0]));
    match steps.next() {
        Some(first) => steps.any(|s| s != first),
        None => false,
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::jitters;
    use std::time::{Duration, Instant};

    /// How long [`seed`] tries before leaving the kernel to it.
    pub const LIMIT: Duration = Duration::from_secs(20);
    /// The time worth one credited bit.
    const TICK: Duration = Duration::from_millis(4);

    /// What [`seed`] did.
    #[derive(Debug, PartialEq, Eq)]
    pub enum Seeded {
        /// The kernel had its random numbers already.
        Ready,
        /// The kernel became ready after `took`, with `bits` credited.
        Done { took: Duration, bits: u32 },
        /// It could not help (not root, a clock without jitter, the limit).
        Failed(String),
    }

    /// Whether the kernel's random numbers are ready (`getrandom` would not
    /// block); a kernel without `getrandom` (before 3.17) counts as ready.
    pub fn ready() -> bool {
        let mut b = [0u8; 1];
        // SAFETY: one byte into a one-byte buffer.
        let n = unsafe { libc::syscall(libc::SYS_getrandom, b.as_mut_ptr(), 1usize, libc::GRND_NONBLOCK) };
        n == 1 || std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOSYS)
    }

    /// Fills the kernel's pool from the clock's jitter until the kernel is
    /// ready, for at most `limit`.
    pub fn seed(limit: Duration) -> Seeded {
        if ready() {
            return Seeded::Ready;
        }
        let pool = match std::fs::OpenOptions::new().write(true).open("/dev/random") {
            Ok(f) => f,
            Err(e) => return Seeded::Failed(format!("/dev/random: {e}")),
        };
        let start = Instant::now();
        let mut tick = start;
        let mut bits = 0u32;
        let mut window: Vec<u64> = Vec::with_capacity(256);
        loop {
            window.push(now_ns());
            std::thread::yield_now();
            let tick_over = tick.elapsed() >= TICK;
            if !tick_over && window.len() < window.capacity() {
                continue;
            }
            let credit = u32::from(tick_over && jitters(&window));
            if let Err(e) = add(&pool, &window, credit) {
                return Seeded::Failed(format!("RNDADDENTROPY: {e}"));
            }
            window.clear();
            if tick_over {
                bits += credit;
                tick = Instant::now();
                if ready() {
                    return Seeded::Done { took: start.elapsed(), bits };
                }
                if start.elapsed() > limit {
                    return Seeded::Failed(format!("not ready after {} s ({bits} bits credited)", limit.as_secs()));
                }
            }
        }
    }

    fn now_ns() -> u64 {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: a valid timespec to fill.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut ts) };
        (ts.tv_sec as u64).wrapping_mul(1_000_000_000).wrapping_add(ts.tv_nsec as u64)
    }

    /// `_IOW('R', 0x03, int[2])`, the same on 32- and 64-bit ARM.
    const RNDADDENTROPY: u32 = 0x4008_5203;

    /// Mixes `readings` into the kernel's pool, crediting `bits`.
    fn add(pool: &std::fs::File, readings: &[u64], bits: u32) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        // struct rand_pool_info { int entropy_count; int buf_size; __u32 buf[]; }
        let data: Vec<u8> = readings.iter().flat_map(|r| r.to_ne_bytes()).collect();
        let mut info = Vec::with_capacity(8 + data.len());
        info.extend_from_slice(&(bits as i32).to_ne_bytes());
        info.extend_from_slice(&(data.len() as i32).to_ne_bytes());
        info.extend_from_slice(&data);
        // SAFETY: `info` is a rand_pool_info with `buf_size` bytes after it.
        let r = unsafe { libc::ioctl(pool.as_raw_fd(), RNDADDENTROPY as _, info.as_ptr()) };
        if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter() {
        assert!(!jitters(&[]));
        assert!(!jitters(&[5]));
        assert!(!jitters(&[5, 7]));
        assert!(!jitters(&[10, 20, 30, 40]));
        assert!(!jitters(&[7, 7, 7]));
        assert!(jitters(&[10, 20, 31, 40]));
        assert!(jitters(&[u64::MAX - 1, 3, 9]));
    }
}
