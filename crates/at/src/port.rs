//! Opening an AT byte stream: a serial device or pseudo-terminal
//! (`/dev/cu.usbmodem…`, `/dev/ttyUSB2`, `/dev/ttys012`), a character device
//! inside a module (`/dev/smd8`), a COM port on Windows (`COM5`), or
//! `tcp://host:port` (tests, bridges).

use std::io;
#[cfg(unix)]
use std::pin::Pin;
#[cfg(unix)]
use std::task::{Context, Poll};

#[cfg(unix)]
use tokio::io::ReadBuf;
use tokio::io::{AsyncRead, AsyncWrite};

/// Any AT byte stream.
pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

/// Opens `spec`: `tcp://host:port`, a COM port on Windows, or a device path.
pub async fn open(spec: &str) -> io::Result<Box<dyn Stream>> {
    if let Some(addr) = spec.strip_prefix("tcp://") {
        let s = tokio::net::TcpStream::connect(addr).await?;
        s.set_nodelay(true)?;
        return Ok(Box::new(s));
    }
    #[cfg(unix)]
    {
        Ok(Box::new(Tty::open(spec)?))
    }
    #[cfg(windows)]
    {
        let spec = spec.to_string();
        let com = tokio::task::spawn_blocking(move || crate::com::Com::open(&spec)).await.map_err(io::Error::other)??;
        Ok(Box::new(com))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(io::Error::new(io::ErrorKind::Unsupported, format!("{spec}: serial devices are not supported on this system")))
    }
}

/// "COM5" for "COM5", "com5" or `\\.\COM5`; None for anything else.
pub fn com_port_name(spec: &str) -> Option<String> {
    let s = spec.strip_prefix(r"\\.\").unwrap_or(spec);
    let digits = s.get(..3).filter(|p| p.eq_ignore_ascii_case("com")).map(|_| &s[3..])?;
    let n: u32 = digits.parse().ok().filter(|n| *n > 0)?;
    // No sign, no leading zeros: "COM05" is not a port name.
    (digits == n.to_string()).then(|| format!("COM{n}"))
}

/// A serial device, pseudo-terminal or character device, non-blocking and
/// driven by Tokio. Terminals are put in raw mode (no echo, no line
/// editing, 8N1); other devices are used as they are.
#[cfg(unix)]
pub struct Tty {
    fd: tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
}

#[cfg(unix)]
impl Tty {
    pub fn open(path: &str) -> io::Result<Tty> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let c = std::ffi::CString::new(path).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path has a NUL byte"))?;
        // SAFETY: c is a valid C string; open returns a new fd or -1.
        let raw = unsafe { libc::open(c.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::new(io::Error::last_os_error().kind(), format!("{path}: {}", io::Error::last_os_error())));
        }
        // SAFETY: raw is a freshly opened fd that nobody else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: plain termios calls on our own fd; failures are ignored
        // for devices that are not terminals.
        unsafe {
            if libc::isatty(fd.as_raw_fd()) == 1 {
                let mut t: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(fd.as_raw_fd(), &mut t) == 0 {
                    libc::cfmakeraw(&mut t);
                    t.c_cflag |= libc::CLOCAL | libc::CREAD;
                    t.c_cc[libc::VMIN] = 1;
                    t.c_cc[libc::VTIME] = 0;
                    libc::tcsetattr(fd.as_raw_fd(), libc::TCSANOW, &t);
                }
            }
        }
        // SAFETY: OwnedFd always returns the fd it owns, which stays open
        // until the AsyncFd (and with it the OwnedFd) is dropped.
        let fd = unsafe { tokio::io::unix::AsyncFd::register(fd) }.map_err(io::Error::from)?;
        Ok(Tty { fd })
    }
}

#[cfg(unix)]
impl AsyncRead for Tty {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        use std::os::fd::AsRawFd;
        loop {
            let mut guard = match self.fd.poll_read_ready(cx) {
                Poll::Ready(g) => g?,
                Poll::Pending => return Poll::Pending,
            };
            let unfilled = buf.initialize_unfilled();
            let r = guard.try_io(|inner| {
                // SAFETY: reading into our own initialised buffer.
                let n = unsafe { libc::read(inner.get_ref().as_raw_fd(), unfilled.as_mut_ptr().cast(), unfilled.len()) };
                if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n as usize) }
            });
            match r {
                Ok(Ok(n)) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                // A pseudo-terminal whose other side closed reads EIO: end of stream.
                Ok(Err(e)) if e.raw_os_error() == Some(libc::EIO) => return Poll::Ready(Ok(())),
                Ok(Err(e)) => return Poll::Ready(Err(e)),
                Err(_would_block) => continue,
            }
        }
    }
}

#[cfg(unix)]
impl AsyncWrite for Tty {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        use std::os::fd::AsRawFd;
        loop {
            let mut guard = match self.fd.poll_write_ready(cx) {
                Poll::Ready(g) => g?,
                Poll::Pending => return Poll::Pending,
            };
            // SAFETY: writing from a valid slice to our own fd.
            match guard.try_io(|inner| {
                let n = unsafe { libc::write(inner.get_ref().as_raw_fd(), data.as_ptr().cast(), data.len()) };
                if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n as usize) }
            }) {
                Ok(r) => return Poll::Ready(r),
                Err(_would_block) => continue,
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod name_tests {
    #[test]
    fn com_port_names() {
        use super::com_port_name;
        assert_eq!(com_port_name("COM5").as_deref(), Some("COM5"));
        assert_eq!(com_port_name("com12").as_deref(), Some("COM12"));
        assert_eq!(com_port_name(r"\\.\COM3").as_deref(), Some("COM3"));
        for no in ["COM", "COM0", "COM05", "COM5x", "/dev/ttyUSB2", "tcp://1.2.3.4:5", "LPT1", ""] {
            assert_eq!(com_port_name(no), None, "{no}");
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn tcp_stream_carries_a_session() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = ln.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = ln.accept().await.unwrap();
            let mut b = [0u8; 64];
            let n = s.read(&mut b).await.unwrap();
            assert_eq!(&b[..n], b"ATI\r");
            s.write_all(b"\r\nQuectel\r\n\r\nOK\r\n").await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let st = open(&format!("tcp://{addr}")).await.unwrap();
        let s = crate::Session::new(st);
        let r = s.exec("ATI", Duration::from_secs(2)).await.unwrap();
        assert_eq!(r.lines, vec!["Quectel"]);
    }

    #[test]
    fn missing_device() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let e = open("/dev/does-not-exist-modemist").await.err().unwrap();
            assert!(e.to_string().contains("/dev/does-not-exist-modemist"));
        });
    }
}
