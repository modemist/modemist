//! The call sound as raw 8 kHz mono S16LE samples over a byte stream.

use std::path::PathBuf;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::task::AbortHandle;

use crate::{BoxFuture, Endpoint, Error, FRAME_BYTES, FRAME_SAMPLES, Frame, Source};

/// Frames buffered each way before dropping (0.5 s).
const QUEUE: usize = 25;

/// A sound stream (API §2.2): inside a module, what a program tapping the
/// call sound hands over (a local TCP port, a FIFO or a device file); the
/// far end's voice comes out of it, ours goes into it.
#[derive(Clone, Debug)]
pub struct Stream {
    spec: String,
    target: Target,
}

#[derive(Clone, Debug)]
enum Target {
    Tcp(String),
    File(PathBuf),
}

impl Stream {
    /// A stream at `tcp://host:port` or an absolute file path.
    pub fn at(spec: &str) -> Result<Stream, Error> {
        let bad = || Error::BadSpec(spec.to_string());
        let target = if let Some(addr) = spec.strip_prefix("tcp://") {
            let (host, port) = addr.rsplit_once(':').ok_or_else(bad)?;
            let host_ok = !host.is_empty() && (!host.contains(':') || (host.starts_with('[') && host.ends_with(']')));
            if !host_ok || port.parse::<u16>().is_err() {
                return Err(bad());
            }
            Target::Tcp(addr.to_string())
        } else if spec.starts_with('/') {
            Target::File(PathBuf::from(spec))
        } else {
            return Err(bad());
        };
        Ok(Stream { spec: spec.to_string(), target })
    }

    /// What it was made from.
    pub fn spec(&self) -> &str {
        &self.spec
    }
}

impl Source for Stream {
    fn name(&self) -> String {
        format!("sound stream {}", self.spec)
    }

    fn open(&self) -> BoxFuture<'_, Result<Box<dyn Endpoint>, Error>> {
        Box::pin(async move {
            let ctx = |e: std::io::Error| Error::Io(std::io::Error::new(e.kind(), format!("{}: {e}", self.name())));
            let ep = match &self.target {
                Target::Tcp(addr) => {
                    let s = tokio::net::TcpStream::connect(addr.as_str()).await.map_err(ctx)?;
                    let _ = s.set_nodelay(true);
                    let (r, w) = s.into_split();
                    StreamEndpoint::new(r, w)
                }
                Target::File(path) => {
                    let f = tokio::fs::OpenOptions::new().read(true).write(true).open(path).await.map_err(ctx)?;
                    // separate handles, so a read waiting for data does not hold up writes
                    let r = f.into_std().await;
                    let w = r.try_clone().map_err(ctx)?;
                    StreamEndpoint::new(tokio::fs::File::from_std(r), tokio::fs::File::from_std(w))
                }
            };
            Ok(Box::new(ep) as Box<dyn Endpoint>)
        })
    }
}

/// An [`Endpoint`] over any byte stream (the app can hand one over, e.g. a
/// sound card it opened): frames read from `reader`, written to `writer`,
/// 320 bytes of S16LE each. When a side is slow, frames are dropped.
pub struct StreamEndpoint {
    frames: tokio::sync::Mutex<mpsc::Receiver<Frame>>,
    out: mpsc::Sender<[u8; FRAME_BYTES]>,
    tasks: [AbortHandle; 2],
}

impl StreamEndpoint {
    /// Starts reading and writing; must be called inside a tokio runtime.
    pub fn new<R, W>(mut reader: R, mut writer: W) -> StreamEndpoint
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (ftx, frx) = mpsc::channel::<Frame>(QUEUE);
        let (otx, mut orx) = mpsc::channel::<[u8; FRAME_BYTES]>(QUEUE);
        let rd = tokio::spawn(async move {
            let mut raw = [0u8; FRAME_BYTES];
            while reader.read_exact(&mut raw).await.is_ok() {
                let mut f = [0i16; FRAME_SAMPLES];
                for (s, b) in f.iter_mut().zip(raw.as_chunks::<2>().0) {
                    *s = i16::from_le_bytes(*b);
                }
                match ftx.try_send(f) {
                    Ok(()) | Err(TrySendError::Full(_)) => {} // nobody reads fast enough: drop
                    Err(TrySendError::Closed(_)) => return,
                }
            }
        });
        let wr = tokio::spawn(async move {
            while let Some(b) = orx.recv().await {
                if writer.write_all(&b).await.is_err() || writer.flush().await.is_err() {
                    return;
                }
            }
        });
        StreamEndpoint { frames: tokio::sync::Mutex::new(frx), out: otx, tasks: [rd.abort_handle(), wr.abort_handle()] }
    }
}

impl Endpoint for StreamEndpoint {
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
        let mut b = [0u8; FRAME_BYTES];
        for (d, s) in b.as_chunks_mut::<2>().0.iter_mut().zip(frame) {
            *d = s.to_le_bytes();
        }
        let _ = self.out.try_send(b); // the stream is behind or gone: drop
    }

    fn close(&self) {
        for t in &self.tasks {
            t.abort();
        }
    }

    fn discard_queued(&self) {
        // a read in progress holds the receiver; it takes the next frame anyway
        if let Ok(mut rx) = self.frames.try_lock() {
            while rx.try_recv().is_ok() {}
        }
    }
}

impl Drop for StreamEndpoint {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn stream_over_tcp() {
        let ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = ln.local_addr().unwrap();
        // the "module program": echoes what it gets, one client after another
        tokio::spawn(async move {
            while let Ok((mut c, _)) = ln.accept().await {
                let mut buf = [0u8; 4096];
                loop {
                    match c.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if c.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });
        let src = Stream::at(&format!("tcp://{addr}")).unwrap();
        assert_eq!(src.name(), format!("sound stream tcp://{addr}"));
        let ep = tokio::time::timeout(std::time::Duration::from_secs(5), src.open()).await.unwrap().unwrap();
        let mut frame = [0i16; FRAME_SAMPLES];
        for (i, s) in frame.iter_mut().enumerate() {
            *s = i as i16 * 100;
        }
        frame[1] = -2; // the sign survives
        ep.write_frame(&frame);
        let mut got = [0i16; FRAME_SAMPLES];
        tokio::time::timeout(std::time::Duration::from_secs(5), ep.read_frame(&mut got)).await.unwrap().unwrap();
        assert_eq!((got[0], got[1], got[159]), (0, -2, 15900));
        ep.close();
        assert!(matches!(ep.read_frame(&mut got).await, Err(Error::Ended)));

        // frames heard before the call was answered are dropped
        let ep = src.open().await.unwrap();
        for v in [1i16, 2, 3] {
            ep.write_frame(&[v; FRAME_SAMPLES]);
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        ep.discard_queued();
        ep.write_frame(&[9; FRAME_SAMPLES]);
        tokio::time::timeout(std::time::Duration::from_secs(5), ep.read_frame(&mut got)).await.unwrap().unwrap();
        assert_eq!(got[0], 9, "an old frame was kept");
        ep.close();

        for bad in ["udp://x", "relative/path", "tcp://nohost", "tcp://:80", "tcp://h:port", "tcp://::1:80"] {
            assert!(Stream::at(bad).is_err(), "accepted {bad:?}");
        }
        for good in ["tcp://127.0.0.1:40100", "tcp://localhost:1", "tcp://[::1]:80", "/dev/smd9"] {
            assert!(Stream::at(good).is_ok(), "refused {good:?}");
        }
    }

    #[tokio::test]
    async fn stream_over_a_file() {
        let dir = std::env::temp_dir().join(format!("modemist-media-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sound.raw");
        // 2 frames of the far end's voice, then our voice is appended after them
        let mut raw = Vec::new();
        for v in [1000i16, -1000] {
            for _ in 0..FRAME_SAMPLES {
                raw.extend_from_slice(&v.to_le_bytes());
            }
        }
        std::fs::write(&path, &raw).unwrap();
        let ep = Stream::at(path.to_str().unwrap()).unwrap().open().await.unwrap();
        let mut got = [0i16; FRAME_SAMPLES];
        ep.read_frame(&mut got).await.unwrap();
        assert_eq!(got[0], 1000);
        ep.read_frame(&mut got).await.unwrap();
        assert_eq!(got[159], -1000);
        assert!(matches!(ep.read_frame(&mut got).await, Err(Error::Ended)), "end of file");
        ep.write_frame(&[7; FRAME_SAMPLES]);
        // the writer runs in the background
        for _ in 0..100 {
            if std::fs::metadata(&path).unwrap().len() as usize == raw.len() + FRAME_BYTES {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(std::fs::metadata(&path).unwrap().len() as usize, raw.len() + FRAME_BYTES);
        ep.close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
