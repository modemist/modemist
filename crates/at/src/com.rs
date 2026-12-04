//! A COM port on Windows as an AT byte stream: the AT port of a module whose
//! vendor driver is installed, or a CDC ACM port under usbser.sys.
//!
//! The port is opened for overlapped I/O, so a pending read never holds up a
//! write (on a handle opened without it Windows runs the two one after the
//! other, and a command would wait for the read timeout). One thread reads,
//! one writes; the Tokio side talks to them through channels. Dropping the
//! stream cancels what is pending; the threads then close the handle.

use std::io;
use std::pin::Pin;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;
use windows_sys::Win32::Devices::Communication::{
    ClearCommError, EscapeCommFunction, GetCommState, PurgeComm, SetCommState, SetCommTimeouts, COMMTIMEOUTS, COMSTAT, DCB, NOPARITY, ONESTOPBIT,
    PURGE_RXCLEAR, PURGE_TXCLEAR, SETDTR, SETRTS,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, GENERIC_READ, GENERIC_WRITE,
    HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, OPEN_EXISTING};
use windows_sys::Win32::System::Threading::CreateEventW;
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

/// How long one read waits for a first byte before looking whether the port
/// is still there (and whether the stream was dropped).
const READ_WAIT_MS: u32 = 500;
/// How long one write may take before the port counts as stuck.
const WRITE_WAIT_MS: u32 = 2000;

/// An owned kernel handle (the port, or an event).
struct Handle(HANDLE);

// SAFETY: a Windows handle may be used and closed from any thread.
unsafe impl Send for Handle {}
// SAFETY: as above; overlapped calls on one handle from several threads are
// allowed, each with its own OVERLAPPED.
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: we own the handle and close it once.
        unsafe { CloseHandle(self.0) };
    }
}

/// A manual-reset event for one thread's overlapped calls.
fn event() -> io::Result<Handle> {
    // SAFETY: no security attributes, no name.
    let h = unsafe { CreateEventW(null(), 1, 0, null()) };
    if h.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(Handle(h))
}

/// Waits for an overlapped call that was just started. `ok` is what
/// ReadFile / WriteFile returned. The buffer stays borrowed until this
/// returns, so the kernel never writes into freed memory.
fn finish(port: &Handle, ov: &OVERLAPPED, ok: i32) -> io::Result<u32> {
    if ok == 0 {
        // SAFETY: plain call.
        let e = unsafe { GetLastError() };
        if e != ERROR_IO_PENDING {
            return Err(io::Error::from_raw_os_error(e as i32));
        }
    }
    let mut n = 0u32;
    // SAFETY: ov is the OVERLAPPED of the call on this handle; bWait = TRUE.
    if unsafe { GetOverlappedResult(port.0, ov, &mut n, 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n)
}

fn read(port: &Handle, ev: &Handle, buf: &mut [u8]) -> io::Result<u32> {
    // SAFETY: an all-zero OVERLAPPED is valid (offset 0, no event yet).
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = ev.0;
    // SAFETY: buf and ov outlive the call: finish waits for it to complete.
    let ok = unsafe { ReadFile(port.0, buf.as_mut_ptr(), buf.len() as u32, null_mut(), &mut ov) };
    finish(port, &ov, ok)
}

fn write(port: &Handle, ev: &Handle, buf: &[u8]) -> io::Result<u32> {
    // SAFETY: as in read.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = ev.0;
    // SAFETY: as in read.
    let ok = unsafe { WriteFile(port.0, buf.as_ptr(), buf.len() as u32, null_mut(), &mut ov) };
    finish(port, &ov, ok)
}

/// Fails when the port is gone (the module was unplugged or restarted);
/// some drivers then answer reads with nothing instead of an error.
fn still_there(port: &Handle) -> io::Result<()> {
    let mut errors = 0u32;
    // SAFETY: an all-zero COMSTAT is valid.
    let mut stat: COMSTAT = unsafe { std::mem::zeroed() };
    // SAFETY: valid pointers to our locals.
    if unsafe { ClearCommError(port.0, &mut errors, &mut stat) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// 115200 8N1 with DTR and RTS on, no flow control, reads that return as
/// soon as anything arrives (or after READ_WAIT_MS with nothing).
fn configure(port: &Handle) -> io::Result<()> {
    // USB serial drivers ignore the line settings, and some do not take
    // them at all; DTR matters (some AT ports stay quiet without it).
    // SAFETY: an all-zero DCB is valid input once its length is set.
    let mut dcb: DCB = unsafe { std::mem::zeroed() };
    dcb.DCBlength = std::mem::size_of::<DCB>() as u32;
    // SAFETY: valid pointer to our DCB.
    let set = unsafe { GetCommState(port.0, &mut dcb) } != 0 && {
        dcb.BaudRate = 115_200;
        dcb.ByteSize = 8;
        dcb.Parity = NOPARITY;
        dcb.StopBits = ONESTOPBIT;
        // fBinary (bit 0), fDtrControl = DTR_CONTROL_ENABLE (bits 4-5),
        // fRtsControl = RTS_CONTROL_ENABLE (bits 12-13); everything else
        // (parity check, CTS / DSR / XON flow control, abort on error) off.
        dcb._bitfield = 0x1 | (1 << 4) | (1 << 12);
        // SAFETY: valid pointer to our DCB.
        unsafe { SetCommState(port.0, &dcb) != 0 }
    };
    if !set {
        // SAFETY: plain calls; failures are ignored.
        unsafe {
            EscapeCommFunction(port.0, SETDTR);
            EscapeCommFunction(port.0, SETRTS);
        }
    }
    let t = COMMTIMEOUTS {
        ReadIntervalTimeout: u32::MAX,
        ReadTotalTimeoutMultiplier: u32::MAX,
        ReadTotalTimeoutConstant: READ_WAIT_MS,
        WriteTotalTimeoutMultiplier: 0,
        WriteTotalTimeoutConstant: WRITE_WAIT_MS,
    };
    // SAFETY: valid pointer to our timeouts.
    if unsafe { SetCommTimeouts(port.0, &t) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // Whatever an earlier user left in the buffers is not ours.
    // SAFETY: plain call.
    unsafe { PurgeComm(port.0, PURGE_RXCLEAR | PURGE_TXCLEAR) };
    Ok(())
}

/// A COM port, non-blocking for Tokio.
pub struct Com {
    /// "COM5".
    pub name: String,
    port: Arc<Handle>,
    stop: Arc<AtomicBool>,
    rx: mpsc::Receiver<io::Result<Vec<u8>>>,
    pending: Vec<u8>,
    pos: usize,
    tx: Option<mpsc::UnboundedSender<Vec<u8>>>,
    /// Why the writer stopped, once it has.
    write_error: Arc<Mutex<Option<String>>>,
}

impl Com {
    /// Opens "COM5" (also "com5", `\\.\COM5`). Blocks briefly; needs no
    /// runtime (the stream is then used from Tokio).
    pub fn open(spec: &str) -> io::Result<Com> {
        let name = crate::port::com_port_name(spec).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("{spec}: not a COM port name")))?;
        let path: Vec<u16> = format!(r"\\.\{name}").encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: path is NUL-terminated; exclusive access, no template.
        let h = unsafe { CreateFileW(path.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, null(), OPEN_EXISTING, FILE_FLAG_OVERLAPPED, null_mut()) };
        if h == INVALID_HANDLE_VALUE {
            // SAFETY: plain call.
            let code = unsafe { GetLastError() };
            let e = io::Error::from_raw_os_error(code as i32);
            let hint = match code {
                ERROR_ACCESS_DENIED => " (another program has the port open)",
                ERROR_FILE_NOT_FOUND => " (no such port: unplugged?)",
                _ => "",
            };
            return Err(io::Error::new(e.kind(), format!("{name}: {e}{hint}")));
        }
        let port = Arc::new(Handle(h));
        configure(&port).map_err(|e| io::Error::new(e.kind(), format!("{name}: {e}")))?;
        let read_ev = event()?;
        let write_ev = event()?;

        let stop = Arc::new(AtomicBool::new(false));
        let (in_tx, in_rx) = mpsc::channel::<io::Result<Vec<u8>>>(16);
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let write_error = Arc::new(Mutex::new(None));

        {
            let port = port.clone();
            let stop = stop.clone();
            std::thread::Builder::new().name(format!("{name} read")).spawn(move || {
                let mut buf = vec![0u8; 4096];
                loop {
                    if stop.load(Ordering::Acquire) || in_tx.is_closed() {
                        return;
                    }
                    match read(&port, &read_ev, &mut buf) {
                        Ok(0) => {
                            if let Err(e) = still_there(&port) {
                                let _ = in_tx.blocking_send(Err(e));
                                return;
                            }
                        }
                        Ok(n) => {
                            if in_tx.blocking_send(Ok(buf[..n as usize].to_vec())).is_err() {
                                return;
                            }
                        }
                        // Cancelled on purpose: the stream was dropped, or
                        // the writer gave up (it says why on the next write).
                        Err(e) if stop.load(Ordering::Acquire) && e.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32) => return,
                        Err(e) => {
                            let _ = in_tx.blocking_send(Err(e));
                            return;
                        }
                    }
                }
            })?;
        }
        {
            let port = port.clone();
            let stop = stop.clone();
            let write_error = write_error.clone();
            std::thread::Builder::new().name(format!("{name} write")).spawn(move || {
                let fail = |msg: String| {
                    *write_error.lock().unwrap() = Some(msg);
                    // End the read side too, so the session sees the
                    // stream close.
                    stop.store(true, Ordering::Release);
                    // SAFETY: cancels this process's pending I/O on the port.
                    unsafe { CancelIoEx(port.0, null()) };
                };
                while let Some(data) = out_rx.blocking_recv() {
                    let mut off = 0;
                    while off < data.len() {
                        match write(&port, &write_ev, &data[off..]) {
                            Ok(0) => return fail("write timed out (the port takes no data)".into()),
                            Ok(n) => off += n as usize,
                            Err(_) if stop.load(Ordering::Acquire) => return,
                            Err(e) => return fail(e.to_string()),
                        }
                    }
                }
            })?;
        }
        Ok(Com { name, port, stop, rx: in_rx, pending: vec![], pos: 0, tx: Some(out_tx), write_error })
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.tx = None;
        // SAFETY: cancels this process's pending I/O on the port; the
        // threads see the stop flag, return, and the last one closes it.
        unsafe { CancelIoEx(self.port.0, null()) };
    }
}

impl AsyncRead for Com {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if this.pos >= this.pending.len() {
            match this.rx.poll_recv(cx) {
                Poll::Ready(Some(Ok(data))) => {
                    this.pending = data;
                    this.pos = 0;
                }
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Err(e)),
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
        let n = (this.pending.len() - this.pos).min(buf.remaining());
        buf.put_slice(&this.pending[this.pos..this.pos + n]);
        this.pos += n;
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Com {
    fn poll_write(self: Pin<&mut Self>, _cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        if let Some(e) = self.write_error.lock().unwrap().clone() {
            return Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, format!("{}: {e}", self.name))));
        }
        let Some(tx) = &self.tx else {
            return Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, format!("{}: closed", self.name))));
        };
        // AT traffic is small; the writer thread drains this queue.
        match tx.send(data.to_vec()) {
            Ok(()) => Poll::Ready(Ok(data.len())),
            Err(_) => Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, format!("{}: closed", self.name)))),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // The writer sends what is queued, then stops.
        self.tx = None;
        Poll::Ready(Ok(()))
    }
}
