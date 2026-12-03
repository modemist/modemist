//! A small ADB client: connect, run a shell command, push a file. Enough to
//! install the capability into a module whose firmware allows ADB.
//!
//! It speaks the ADB message protocol over any byte stream: a module's ADB
//! USB interface (class ff/42/01, opened by the app from user space), or
//! TCP. Each message goes out as two writes (header, then payload), as ADB
//! over USB expects. Devices that ask for key authentication are refused
//! with [`Error::AuthRequired`] for now (module firmwares do not ask).

use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const A_CNXN: u32 = 0x4e58_4e43;
const A_AUTH: u32 = 0x4854_5541;
const A_OPEN: u32 = 0x4e45_504f;
const A_OKAY: u32 = 0x5941_4b4f;
const A_CLSE: u32 = 0x4553_4c43;
const A_WRTE: u32 = 0x4554_5257;
const VERSION: u32 = 0x0100_0001;
const MAX_DATA: u32 = 256 * 1024;
/// Sync protocol: largest DATA chunk.
const SYNC_CHUNK: usize = 64 * 1024;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    /// The device wants an RSA key (not supported yet).
    AuthRequired,
    /// The device refused or closed a stream ("FAIL …" from sync, or CLSE).
    Refused(String),
    /// Something that is not ADB.
    Protocol(String),
    Timeout,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "adb: {e}"),
            Error::AuthRequired => f.write_str("adb: the device asks for key authentication (not supported yet)"),
            Error::Refused(m) => write!(f, "adb: refused: {m}"),
            Error::Protocol(m) => write!(f, "adb: protocol: {m}"),
            Error::Timeout => f.write_str("adb: timeout"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub cmd: u32,
    pub arg0: u32,
    pub arg1: u32,
    pub data: Vec<u8>,
}

fn checksum(d: &[u8]) -> u32 {
    d.iter().map(|&b| b as u32).fold(0u32, u32::wrapping_add)
}

/// Writes one message: header, then payload, each flushed (two USB transfers).
pub async fn write_message<W: AsyncWrite + Unpin>(w: &mut W, m: &Message) -> std::io::Result<()> {
    let mut h = [0u8; 24];
    for (i, v) in [m.cmd, m.arg0, m.arg1, m.data.len() as u32, checksum(&m.data), m.cmd ^ 0xffff_ffff].iter().enumerate() {
        h[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    w.write_all(&h).await?;
    w.flush().await?;
    if !m.data.is_empty() {
        w.write_all(&m.data).await?;
        w.flush().await?;
    }
    Ok(())
}

/// Reads one message.
pub async fn read_message<R: AsyncRead + Unpin>(r: &mut R) -> Result<Message> {
    let mut h = [0u8; 24];
    r.read_exact(&mut h).await?;
    let f = |i: usize| u32::from_le_bytes(h[i * 4..i * 4 + 4].try_into().unwrap());
    let (cmd, arg0, arg1, len, magic) = (f(0), f(1), f(2), f(3), f(5));
    if magic != cmd ^ 0xffff_ffff {
        return Err(Error::Protocol(format!("bad magic for command {cmd:08x}")));
    }
    if len > MAX_DATA * 4 {
        return Err(Error::Protocol(format!("payload of {len} bytes")));
    }
    let mut data = vec![0u8; len as usize];
    r.read_exact(&mut data).await?;
    Ok(Message { cmd, arg0, arg1, data })
}

/// A connected ADB device.
pub struct Adb<S> {
    s: S,
    /// What the device said about itself ("device::ro.product.name=…").
    pub banner: String,
    max_data: usize,
    next_id: u32,
    timeout: Duration,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Adb<S> {
    /// Says hello and waits for the device's CNXN.
    pub async fn connect(mut s: S, timeout: Duration) -> Result<Adb<S>> {
        let hello = Message { cmd: A_CNXN, arg0: VERSION, arg1: MAX_DATA, data: b"host::\0".to_vec() };
        write_message(&mut s, &hello).await?;
        loop {
            let m = tokio::time::timeout(timeout, read_message(&mut s)).await.map_err(|_| Error::Timeout)??;
            match m.cmd {
                A_CNXN => {
                    let banner = String::from_utf8_lossy(&m.data).trim_end_matches('\0').to_string();
                    let max_data = (m.arg1 as usize).clamp(4096, MAX_DATA as usize);
                    return Ok(Adb { s, banner, max_data, next_id: 1, timeout });
                }
                A_AUTH => return Err(Error::AuthRequired),
                _ => continue, // stray messages from an earlier session
            }
        }
    }

    async fn read(&mut self) -> Result<Message> {
        tokio::time::timeout(self.timeout, read_message(&mut self.s)).await.map_err(|_| Error::Timeout)?
    }

    async fn send(&mut self, m: Message) -> Result<()> {
        write_message(&mut self.s, &m).await.map_err(Error::Io)
    }

    /// Opens a stream to `service` ("shell:…", "sync:"); returns (local, remote) ids.
    async fn open(&mut self, service: &str) -> Result<(u32, u32)> {
        let local = self.next_id;
        self.next_id += 1;
        let mut d = service.as_bytes().to_vec();
        d.push(0);
        self.send(Message { cmd: A_OPEN, arg0: local, arg1: 0, data: d }).await?;
        loop {
            let m = self.read().await?;
            match m.cmd {
                A_OKAY if m.arg1 == local => return Ok((local, m.arg0)),
                A_CLSE if m.arg1 == local => return Err(Error::Refused(format!("{service}: closed by the device"))),
                _ => continue,
            }
        }
    }

    /// Writes on a stream and waits for the device's OKAY (ADB flow control).
    async fn write(&mut self, local: u32, remote: u32, data: &[u8]) -> Result<()> {
        for chunk in data.chunks(self.max_data) {
            self.send(Message { cmd: A_WRTE, arg0: local, arg1: remote, data: chunk.to_vec() }).await?;
            loop {
                let m = self.read().await?;
                match m.cmd {
                    A_OKAY if m.arg1 == local => break,
                    A_CLSE if m.arg1 == local => return Err(Error::Refused("stream closed while writing".into())),
                    A_WRTE if m.arg1 == local => {
                        // Data while we write (sync answers early with FAIL).
                        self.send(Message { cmd: A_OKAY, arg0: local, arg1: remote, data: vec![] }).await?;
                        if m.data.starts_with(b"FAIL") {
                            return Err(Error::Refused(sync_fail(&m.data)));
                        }
                    }
                    _ => continue,
                }
            }
        }
        Ok(())
    }

    /// Runs `cmd` with `shell:` and returns everything it printed (stdout
    /// and stderr mixed, as the old shell protocol gives them).
    pub async fn shell(&mut self, cmd: &str) -> Result<Vec<u8>> {
        let (local, remote) = self.open(&format!("shell:{cmd}")).await?;
        let mut out = vec![];
        loop {
            let m = self.read().await?;
            if m.arg1 != local {
                continue;
            }
            match m.cmd {
                A_WRTE => {
                    out.extend_from_slice(&m.data);
                    self.send(Message { cmd: A_OKAY, arg0: local, arg1: remote, data: vec![] }).await?;
                }
                A_CLSE => {
                    self.send(Message { cmd: A_CLSE, arg0: local, arg1: remote, data: vec![] }).await?;
                    return Ok(out);
                }
                _ => {}
            }
        }
    }

    /// Writes `data` to `path` on the device with file mode `mode` (e.g. 0o755).
    pub async fn push(&mut self, data: &[u8], path: &str, mode: u32, mtime: u32) -> Result<()> {
        let (local, remote) = self.open("sync:").await?;
        // Like `adb push`: the full st_mode, regular file bit included.
        let spec = format!("{path},{}", 0o100000 | (mode & 0o7777));
        let mut req = sync_header(b"SEND", spec.len() as u32);
        req.extend_from_slice(spec.as_bytes());
        self.write(local, remote, &req).await?;
        for chunk in data.chunks(SYNC_CHUNK) {
            let mut d = sync_header(b"DATA", chunk.len() as u32);
            d.extend_from_slice(chunk);
            self.write(local, remote, &d).await?;
        }
        self.write(local, remote, &sync_header(b"DONE", mtime)).await?;
        // The answer: OKAY or FAIL <message>.
        let reply = loop {
            let m = self.read().await?;
            if m.arg1 != local {
                continue;
            }
            match m.cmd {
                A_WRTE => {
                    self.send(Message { cmd: A_OKAY, arg0: local, arg1: remote, data: vec![] }).await?;
                    break m.data;
                }
                A_CLSE => return Err(Error::Refused("sync closed before answering".into())),
                _ => {}
            }
        };
        let result = if reply.starts_with(b"OKAY") { Ok(()) } else { Err(Error::Refused(sync_fail(&reply))) };
        let _ = self.write(local, remote, &sync_header(b"QUIT", 0)).await;
        self.send(Message { cmd: A_CLSE, arg0: local, arg1: remote, data: vec![] }).await?;
        result
    }

    /// Gives the stream back (e.g. to close the USB interface).
    pub fn into_inner(self) -> S {
        self.s
    }
}

fn sync_header(id: &[u8; 4], n: u32) -> Vec<u8> {
    let mut v = id.to_vec();
    v.extend_from_slice(&n.to_le_bytes());
    v
}

fn sync_fail(d: &[u8]) -> String {
    if d.len() >= 8 && &d[..4] == b"FAIL" {
        String::from_utf8_lossy(&d[8..]).into_owned()
    } else {
        String::from_utf8_lossy(d).into_owned()
    }
}

/// An in-memory ADB device for tests (feature `mock`): CNXN, `shell:` with
/// recorded commands and scripted answers, and `sync:` SEND/DATA/DONE into a
/// file map. Paths under `/ro/` refuse writes.
#[cfg(any(test, feature = "mock"))]
pub mod mock {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::io::DuplexStream;

    #[derive(Default)]
    pub struct State {
        /// path -> (content, mode)
        pub files: HashMap<String, (Vec<u8>, u32)>,
        /// Every shell command run, in order.
        pub shell: Vec<String>,
        /// Answers by command prefix (first match wins); default: empty.
        pub answers: Vec<(String, String)>,
        /// Ask for key authentication instead of connecting.
        pub auth: bool,
    }

    pub type Shared = Arc<Mutex<State>>;

    /// Starts a fake device; returns the host side of the stream.
    pub fn device(state: Shared) -> DuplexStream {
        let (a, b) = tokio::io::duplex(1 << 16);
        tokio::spawn(serve(b, state));
        a
    }

    async fn serve(s: DuplexStream, st: Shared) {
        let (mut r, mut w) = tokio::io::split(s);
        let mut sync_buf: Vec<u8> = vec![];
        let mut current: Option<(String, u32, Vec<u8>)> = None;
        while let Ok(m) = read_message(&mut r).await {
            match m.cmd {
                A_CNXN if st.lock().unwrap().auth => {
                    let _ = write_message(&mut w, &Message { cmd: A_AUTH, arg0: 1, arg1: 0, data: vec![7; 20] }).await;
                }
                A_CNXN => {
                    let d = b"device::ro.product.name=fake;\0".to_vec();
                    let _ = write_message(&mut w, &Message { cmd: A_CNXN, arg0: VERSION, arg1: 4096, data: d }).await;
                }
                A_OPEN => {
                    let svc = String::from_utf8_lossy(&m.data).trim_end_matches('\0').to_string();
                    let (local, remote) = (100, m.arg0);
                    let _ = write_message(&mut w, &Message { cmd: A_OKAY, arg0: local, arg1: remote, data: vec![] }).await;
                    if let Some(cmd) = svc.strip_prefix("shell:") {
                        let out = {
                            let mut g = st.lock().unwrap();
                            g.shell.push(cmd.to_string());
                            let scripted = g.answers.iter().find(|(p, _)| cmd.starts_with(p.as_str())).map(|(_, a)| a.clone());
                            scripted.unwrap_or_else(|| cmd.strip_prefix("echo ").map(|t| format!("{t}\n")).unwrap_or_default())
                        };
                        if !out.is_empty() {
                            let _ = write_message(&mut w, &Message { cmd: A_WRTE, arg0: local, arg1: remote, data: out.into_bytes() }).await;
                            let _ = read_message(&mut r).await; // OKAY
                        }
                        let _ = write_message(&mut w, &Message { cmd: A_CLSE, arg0: local, arg1: remote, data: vec![] }).await;
                    }
                }
                A_WRTE => {
                    let _ = write_message(&mut w, &Message { cmd: A_OKAY, arg0: 100, arg1: m.arg0, data: vec![] }).await;
                    sync_buf.extend_from_slice(&m.data);
                    while sync_buf.len() >= 8 {
                        let id: [u8; 4] = sync_buf[..4].try_into().unwrap();
                        let n = u32::from_le_bytes(sync_buf[4..8].try_into().unwrap()) as usize;
                        let body_len = if &id == b"DONE" || &id == b"QUIT" { 0 } else { n };
                        if sync_buf.len() < 8 + body_len {
                            break;
                        }
                        let body: Vec<u8> = sync_buf[8..8 + body_len].to_vec();
                        sync_buf.drain(..8 + body_len);
                        match &id {
                            b"SEND" => {
                                let spec = String::from_utf8_lossy(&body).into_owned();
                                let (p, mode) = spec.rsplit_once(',').unwrap_or((&spec, "420"));
                                current = Some((p.to_string(), mode.parse::<u32>().map(|m| m & 0o7777).unwrap_or(0o644), vec![]));
                            }
                            b"DATA" => {
                                if let Some(c) = current.as_mut() {
                                    c.2.extend_from_slice(&body);
                                }
                            }
                            b"DONE" => {
                                let Some((p, mode, data)) = current.take() else { continue };
                                let reply = if p.starts_with("/ro/") {
                                    let msg = b"Read-only file system";
                                    let mut v = b"FAIL".to_vec();
                                    v.extend_from_slice(&(msg.len() as u32).to_le_bytes());
                                    v.extend_from_slice(msg);
                                    v
                                } else {
                                    st.lock().unwrap().files.insert(p, (data, mode));
                                    b"OKAY\0\0\0\0".to_vec()
                                };
                                let _ = write_message(&mut w, &Message { cmd: A_WRTE, arg0: 100, arg1: m.arg0, data: reply }).await;
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shell_and_push() {
        let st = mock::Shared::default();
        let mut adb = Adb::connect(mock::device(st.clone()), Duration::from_secs(2)).await.unwrap();
        assert!(adb.banner.starts_with("device::"));
        assert_eq!(adb.shell("echo hello").await.unwrap(), b"hello\n");
        let blob: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        adb.push(&blob, "/data/modemist/modemist-cap", 0o755, 0).await.unwrap();
        let got = st.lock().unwrap().files.get("/data/modemist/modemist-cap").cloned().unwrap();
        assert_eq!(got.0, blob);
        assert_eq!(got.1, 0o755);
        let e = adb.push(b"x", "/ro/file", 0o644, 0).await.unwrap_err();
        assert!(e.to_string().contains("Read-only"), "{e}");
        assert_eq!(adb.shell("echo again").await.unwrap(), b"again\n");
        assert_eq!(st.lock().unwrap().shell, vec!["echo hello", "echo again"]);
    }

    #[tokio::test]
    async fn auth_is_reported() {
        let st = mock::Shared::default();
        st.lock().unwrap().auth = true;
        assert!(matches!(Adb::connect(mock::device(st), Duration::from_secs(2)).await, Err(Error::AuthRequired)));
    }
}
