//! A pseudo-terminal whose master side is driven by Tokio.

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// The master side of a pseudo-terminal, non-blocking.
pub struct Master {
    fd: AsyncFd<OwnedFd>,
}

/// An open pseudo-terminal: the master, the terminal side (kept open in raw
/// mode so the master never sees end of file between clients), and the
/// terminal's path.
pub struct Pty {
    pub master: Master,
    pub slave: OwnedFd,
    pub name: String,
}

fn check(r: libc::c_int, what: &str) -> io::Result<libc::c_int> {
    if r < 0 {
        let e = io::Error::last_os_error();
        return Err(io::Error::new(e.kind(), format!("{what}: {e}")));
    }
    Ok(r)
}

/// Raw mode as the Go port.OpenTTY sets it: no echo, no line editing, no
/// flow control, 8N1, 115200.
fn make_raw(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: termios calls on an fd we own; t is fully written by
    // tcgetattr before it is read.
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        check(libc::tcgetattr(fd, &mut t), "tcgetattr")?;
        t.c_iflag &= !(libc::IGNBRK
            | libc::BRKINT
            | libc::PARMRK
            | libc::ISTRIP
            | libc::INLCR
            | libc::IGNCR
            | libc::ICRNL
            | libc::IXON
            | libc::IXOFF);
        t.c_oflag &= !libc::OPOST;
        t.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG | libc::IEXTEN);
        t.c_cflag &= !(libc::CSIZE | libc::PARENB | libc::CSTOPB);
        t.c_cflag |= libc::CS8 | libc::CREAD | libc::CLOCAL;
        t.c_cc[libc::VMIN] = 1;
        t.c_cc[libc::VTIME] = 0;
        libc::cfsetispeed(&mut t, libc::B115200);
        libc::cfsetospeed(&mut t, libc::B115200);
        check(libc::tcsetattr(fd, libc::TCSANOW, &t), "tcsetattr")?;
    }
    Ok(())
}

fn set_cloexec(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: fcntl on an fd we own.
    unsafe {
        let flags = check(libc::fcntl(fd, libc::F_GETFD), "fcntl")?;
        check(
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC),
            "fcntl",
        )?;
    }
    Ok(())
}

impl Pty {
    pub fn open() -> io::Result<Pty> {
        let (mut m, mut s): (libc::c_int, libc::c_int) = (-1, -1);
        // SAFETY: openpty writes two fds; no name buffer, default termios
        // and window size.
        check(
            unsafe {
                libc::openpty(
                    &mut m,
                    &mut s,
                    std::ptr::null_mut(),
                    std::ptr::null_mut::<libc::termios>(),
                    std::ptr::null_mut::<libc::winsize>(),
                )
            },
            "openpty",
        )?;
        // SAFETY: both fds were just opened and are owned by nobody else.
        let (master, slave) = unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) };
        set_cloexec(master.as_raw_fd())?;
        set_cloexec(slave.as_raw_fd())?;

        let mut buf = [0 as libc::c_char; 256];
        // SAFETY: buf is writable for its length; ttyname_r NUL-terminates.
        let r = unsafe { libc::ttyname_r(slave.as_raw_fd(), buf.as_mut_ptr(), buf.len()) };
        if r != 0 {
            return Err(io::Error::new(
                io::Error::from_raw_os_error(r).kind(),
                format!("ttyname: {}", io::Error::from_raw_os_error(r)),
            ));
        }
        // SAFETY: ttyname_r succeeded, so buf holds a NUL-terminated string.
        let name = unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();

        // Raw mode on the terminal side before any client opens it.
        make_raw(slave.as_raw_fd())?;

        // SAFETY: fcntl on our own fd.
        unsafe {
            let flags = check(libc::fcntl(master.as_raw_fd(), libc::F_GETFL), "fcntl")?;
            check(
                libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK),
                "fcntl",
            )?;
        }
        // SAFETY: OwnedFd always returns the fd it owns, which stays open
        // until the AsyncFd (and with it the OwnedFd) is dropped.
        let fd = unsafe { AsyncFd::register(master) }.map_err(io::Error::from)?;
        Ok(Pty {
            master: Master { fd },
            slave,
            name,
        })
    }
}

impl AsyncRead for Master {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let mut guard = match self.fd.poll_read_ready(cx) {
                Poll::Ready(g) => g?,
                Poll::Pending => return Poll::Pending,
            };
            let unfilled = buf.initialize_unfilled();
            let r = guard.try_io(|inner| {
                // SAFETY: reading into our own initialised buffer.
                let n = unsafe {
                    libc::read(
                        inner.get_ref().as_raw_fd(),
                        unfilled.as_mut_ptr().cast(),
                        unfilled.len(),
                    )
                };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            });
            match r {
                Ok(Ok(n)) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                // No terminal side open (cannot happen while we hold it): end of stream.
                Ok(Err(e)) if e.raw_os_error() == Some(libc::EIO) => return Poll::Ready(Ok(())),
                Ok(Err(e)) => return Poll::Ready(Err(e)),
                Err(_would_block) => continue,
            }
        }
    }
}

impl AsyncWrite for Master {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            let mut guard = match self.fd.poll_write_ready(cx) {
                Poll::Ready(g) => g?,
                Poll::Pending => return Poll::Pending,
            };
            match guard.try_io(|inner| {
                // SAFETY: writing from a valid slice to our own fd.
                let n = unsafe {
                    libc::write(
                        inner.get_ref().as_raw_fd(),
                        data.as_ptr().cast(),
                        data.len(),
                    )
                };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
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
