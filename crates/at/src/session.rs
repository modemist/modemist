use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;

use crate::framer::{Event, Framer};
use crate::{Error, Exec, Response, is_final};

/// Lines that are unsolicited even while a command is running, unless the
/// running command asked for exactly that prefix.
const URC_PREFIXES: &[&str] = &[
    "RING", "+CRING:", "+CLIP:", "+CCWA:", "NO CARRIER",
    "+CMTI:", "+CMT:", "+CDS:", "+CDSI:", "+CBM:", "+CUSD:",
    "+CREG:", "+CGREG:", "+CEREG:", "+C5GREG:", "+CGEV:",
    "+CPIN:", "RDY", "+CFUN:", "POWERED DOWN",
    "+QIND:", "+QUSIM:", "+QSIMSTAT:", "+QNETDEVSTATUS:",
    "+SIM READY", "^SIMST:", "^MODE:", "^RSSI:", "^HCSQ:",
    "VOICE CALL:", "MISSED_CALL:", // Quectel call notices
];

/// Caps how many final results we wait for from timed-out commands.
const MAX_OWED: u32 = 3;
/// After this long, stop assuming a timed-out command will answer.
const OWED_EXPIRY: Duration = Duration::from_secs(120);
/// Unsolicited lines kept when nobody reads them (the oldest are dropped).
const URC_QUEUE: usize = 256;

/// The "+XYZ:" a command's own response starts with, e.g. "AT+CREG?" ->
/// "+CREG:", "AT+QENG=..." -> "+QENG:".
fn response_prefix(cmd: &str) -> String {
    let c = cmd.trim().to_uppercase();
    if !c.starts_with("AT") || c.len() < 4 {
        return String::new();
    }
    let c = &c[2..];
    if !matches!(c.as_bytes()[0], b'+' | b'^' | b'$' | b'#') {
        return String::new();
    }
    let end = c.find(['=', '?']).unwrap_or(c.len());
    format!("{}:", &c[..end])
}

fn looks_unsolicited(line: &str, own_prefix: &str) -> bool {
    let u = line.to_uppercase();
    if !own_prefix.is_empty() && u.starts_with(own_prefix) {
        return false;
    }
    URC_PREFIXES.iter().any(|p| u.starts_with(p))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Echo {
    Unknown,
    On,
    Off,
}

/// Whether `cmd` is a basic command that switches echo (ATE0 / ATE1,
/// possibly combined like "AT&FE0").
fn echo_command(cmd: &str) -> Option<Echo> {
    let u = cmd.trim().to_uppercase();
    if !u.starts_with("AT") || u.contains(['+', '^', '$', '#', '=']) {
        return None;
    }
    if u.contains("E0") {
        Some(Echo::Off)
    } else if u.contains("E1") {
        Some(Echo::On)
    } else {
        None
    }
}

/// Called when the module sends "> ": the text to send (Ctrl-Z is appended),
/// or `None` to cancel with ESC.
pub type PromptFn<'a> = &'a mut (dyn FnMut() -> Option<String> + Send);

struct Active {
    prefix: String,
    tx: mpsc::Sender<Event>,
}

struct State {
    cur: Option<Active>,
    closed: bool,
    err: Option<String>,
    // The module answers commands strictly in order. When a command times
    // out, its final result may still arrive later; `owed` counts those so
    // the next command does not take them as its own.
    owed: u32,
    owed_since: Instant,
    echo: Echo,
}

struct Shared {
    st: Mutex<State>,
    urcs: Mutex<VecDeque<String>>,
    urc_ready: Notify,
    closed: watch::Sender<bool>,
}

impl Shared {
    fn push_urc(&self, line: String) {
        let mut q = self.urcs.lock().unwrap();
        if q.len() >= URC_QUEUE {
            q.pop_front(); // drop the oldest to keep the port flowing
        }
        q.push_back(line);
        drop(q);
        self.urc_ready.notify_one();
    }

    fn dispatch(&self, ev: Event) {
        let st = self.st.lock().unwrap();
        if let Some(cur) = &st.cur {
            let deliver = match &ev {
                Event::Prompt => true,
                Event::Line(l) => !looks_unsolicited(l, &cur.prefix) || is_final(l),
            };
            if deliver && cur.tx.try_send(ev.clone()).is_ok() {
                return;
            }
            // else: the command already gave up; treat as unsolicited
        }
        drop(st);
        let Event::Line(line) = ev else {
            return; // a stray prompt with no command running: ignore
        };
        if is_final(&line) {
            let mut st = self.st.lock().unwrap();
            st.owed = st.owed.saturating_sub(1); // a timed-out command finally answered
        }
        self.push_urc(line);
    }

    fn close(&self, err: Option<String>) {
        let mut st = self.st.lock().unwrap();
        if !st.closed {
            st.closed = true;
            st.err = err;
        }
        drop(st);
        self.closed.send_replace(true);
        self.urc_ready.notify_one();
    }
}

type Writer = Box<dyn AsyncWrite + Send + Unpin>;

/// Owns one AT port. Commands run one at a time; everything that is not part
/// of a running command is delivered as an unsolicited line ([`Session::urc`]).
pub struct Session {
    shared: Arc<Shared>,
    writer: tokio::sync::Mutex<Writer>,
    cmd: tokio::sync::Mutex<()>,
    closed: watch::Receiver<bool>,
    reader: JoinHandle<()>,
    trace: Option<Arc<dyn Fn(&str, &[u8]) + Send + Sync>>,
}

impl Session {
    /// Starts reading from `stream` (needs a Tokio runtime).
    pub fn new<S: AsyncRead + AsyncWrite + Send + 'static>(stream: S) -> Session {
        Self::with_trace(stream, None)
    }

    /// Like `new`; `trace` sees every chunk read ("<") or written (">").
    pub fn with_trace<S: AsyncRead + AsyncWrite + Send + 'static>(
        stream: S,
        trace: Option<Arc<dyn Fn(&str, &[u8]) + Send + Sync>>,
    ) -> Session {
        let (mut rd, wr) = tokio::io::split(stream);
        let (ctx, crx) = watch::channel(false);
        let shared = Arc::new(Shared {
            st: Mutex::new(State {
                cur: None,
                closed: false,
                err: None,
                owed: 0,
                owed_since: Instant::now(),
                echo: Echo::Unknown,
            }),
            urcs: Mutex::new(VecDeque::new()),
            urc_ready: Notify::new(),
            closed: ctx,
        });
        let sh = shared.clone();
        let tr = trace.clone();
        let reader = tokio::spawn(async move {
            let mut fr = Framer::default();
            let mut buf = vec![0u8; 4096];
            loop {
                match rd.read(&mut buf).await {
                    Ok(0) => {
                        sh.close(None);
                        return;
                    }
                    Ok(n) => {
                        if let Some(t) = &tr {
                            t("<", &buf[..n]);
                        }
                        fr.feed(&buf[..n], |ev| sh.dispatch(ev));
                    }
                    Err(e) => {
                        sh.close(Some(e.to_string()));
                        return;
                    }
                }
            }
        });
        Session {
            shared,
            writer: tokio::sync::Mutex::new(Box::new(wr)),
            cmd: tokio::sync::Mutex::new(()),
            closed: crx,
            reader,
            trace,
        }
    }

    /// The next unsolicited line; `None` once the session has ended and all
    /// lines were read. Meant for one reader.
    pub async fn urc(&self) -> Option<String> {
        loop {
            if let Some(l) = self.shared.urcs.lock().unwrap().pop_front() {
                return Some(l);
            }
            if *self.closed.borrow() {
                return None;
            }
            self.shared.urc_ready.notified().await;
        }
    }

    /// Whether the session has ended (port closed or device gone).
    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// Waits until the session ends.
    pub async fn wait_closed(&self) {
        let mut c = self.closed.clone();
        let _ = c.wait_for(|v| *v).await;
    }

    /// Why the reader stopped, if it did with an error.
    pub fn err(&self) -> Option<String> {
        self.shared.st.lock().unwrap().err.clone()
    }

    /// Closes the session: the reader stops; running commands fail.
    pub async fn close(&self) {
        self.shared.close(None);
        self.reader.abort();
        let _ = self.writer.lock().await.shutdown().await;
    }

    async fn write(&self, data: &[u8]) -> Result<(), Error> {
        if let Some(t) = &self.trace {
            t(">", data);
        }
        let mut w = self.writer.lock().await;
        w.write_all(data).await.map_err(|e| Error::Io(e.to_string()))?;
        w.flush().await.map_err(|e| Error::Io(e.to_string()))
    }

    /// Runs one command and waits for its final result code. A "> " prompt
    /// is cancelled with ESC; use [`Session::exec_prompt`] for commands that
    /// take text.
    pub async fn exec(&self, cmd: &str, timeout: Duration) -> Result<Response, Error> {
        self.exec_prompt(cmd, timeout, None).await
    }

    /// Runs a command that may ask for text (AT+CMGS, AT+CMGW, …).
    pub async fn exec_prompt(
        &self,
        cmd: &str,
        timeout: Duration,
        mut on_prompt: Option<PromptFn<'_>>,
    ) -> Result<Response, Error> {
        let cmd = cmd.trim_end_matches(['\r', '\n']);
        let mut resp = Response::new(cmd);
        let _one = self.cmd.lock().await;

        let (tx, mut rx) = mpsc::channel(64);
        {
            let mut st = self.shared.st.lock().unwrap();
            if st.owed > 0 && st.owed_since.elapsed() > OWED_EXPIRY {
                st.owed = 0;
            }
            if st.closed {
                return Err(Error::Closed(st.err.clone()));
            }
            st.cur = Some(Active { prefix: response_prefix(cmd), tx });
        }
        struct Clear<'a>(&'a Shared);
        impl Drop for Clear<'_> {
            fn drop(&mut self) {
                self.0.st.lock().unwrap().cur = None;
            }
        }
        let _clear = Clear(&self.shared);

        let start = Instant::now();
        self.write(format!("{cmd}\r").as_bytes()).await?;
        let mut deadline = tokio::time::Instant::now() + timeout;
        let closed = self.closed.clone();
        let gone = async move {
            let mut c = closed;
            let _ = c.wait_for(|v| *v).await.map(|_| ());
        };
        tokio::pin!(gone);
        let (mut saw_echo, mut skipped_stale) = (false, false);
        let mut payload = String::new();

        loop {
            tokio::select! {
                ev = rx.recv() => {
                    let Some(ev) = ev else { continue };
                    let line = match ev {
                        Event::Prompt => {
                            resp.prompted = true;
                            let text = on_prompt.as_mut().and_then(|f| f());
                            match text {
                                None => self.write(b"\x1b").await?,
                                Some(t) => {
                                    payload = t;
                                    let mut b = payload.clone().into_bytes();
                                    b.push(0x1a);
                                    self.write(&b).await?;
                                }
                            }
                            deadline = tokio::time::Instant::now() + timeout;
                            continue;
                        }
                        Event::Line(l) => l,
                    };
                    if !saw_echo && line.trim().eq_ignore_ascii_case(cmd.trim()) {
                        // Our echo: the module has reached this command.
                        // Anything collected before it was left over.
                        saw_echo = true;
                        for l in resp.lines.drain(..) {
                            self.shared.push_urc(l);
                        }
                        let mut st = self.shared.st.lock().unwrap();
                        st.owed = 0;
                        st.echo = Echo::On;
                        continue;
                    }
                    if !saw_echo {
                        let (owed, echo) = {
                            let mut st = self.shared.st.lock().unwrap();
                            let v = (st.owed, st.echo);
                            if st.owed > 0 && is_final(&line) {
                                st.owed -= 1;
                            }
                            v
                        };
                        if owed > 0 {
                            self.shared.push_urc(line); // belongs to a command that timed out
                            continue;
                        }
                        if echo == Echo::On && is_final(&line) && !skipped_stale {
                            // Echo is on but this final came before our echo:
                            // it is left over (e.g. from another program).
                            skipped_stale = true;
                            for l in resp.lines.drain(..) {
                                self.shared.push_urc(l);
                            }
                            self.shared.push_urc(line);
                            continue;
                        }
                    }
                    if !payload.is_empty() && line.trim_matches([' ', '\t', '\x1a']) == payload.trim() {
                        payload.clear();
                        continue; // echo of the SMS text
                    }
                    if is_final(&line) {
                        resp.fin = line;
                        resp.elapsed = start.elapsed();
                        let mut st = self.shared.st.lock().unwrap();
                        st.echo = if saw_echo { Echo::On } else { Echo::Off };
                        if let Some(v) = echo_command(cmd) {
                            if resp.ok() {
                                st.echo = v;
                            }
                        }
                        return Ok(resp);
                    }
                    resp.lines.push(line);
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let mut st = self.shared.st.lock().unwrap();
                    if skipped_stale {
                        // The final we skipped was probably ours: echo is off now.
                        st.echo = Echo::Off;
                    } else if st.owed < MAX_OWED {
                        if st.owed == 0 {
                            st.owed_since = Instant::now();
                        }
                        st.owed += 1;
                    }
                    return Err(Error::Timeout);
                }
                _ = &mut gone => {
                    return Err(Error::Closed(self.err()));
                }
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Exec for Session {
    async fn exec(&self, cmd: &str, timeout: Duration) -> Result<Response, Error> {
        Session::exec(self, cmd, timeout).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader, duplex};

    /// A tiny module: echoes, answers a few commands, then OK.
    fn module(echo: bool) -> (Session, tokio::task::JoinHandle<()>) {
        let (a, b) = duplex(4096);
        let s = Session::new(a);
        let h = tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(b);
            let mut r = BufReader::new(r);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                if r.read_until(b'\r', &mut buf).await.unwrap_or(0) == 0 {
                    return;
                }
                let cmd = String::from_utf8_lossy(&buf).trim().to_string();
                let mut out = String::new();
                if echo {
                    out.push_str(&format!("{cmd}\r\r\n"));
                }
                match cmd.as_str() {
                    "AT+CSQ" => out.push_str("+CSQ: 24,99\r\n\r\nOK\r\n"),
                    "AT+SLOW" => continue,
                    "AT+CMGS=10" => {
                        w.write_all(out.as_bytes()).await.unwrap();
                        w.write_all(b"> ").await.unwrap();
                        buf.clear();
                        r.read_until(0x1a, &mut buf).await.unwrap();
                        out = "\r\n+CMGS: 7\r\n\r\nOK\r\n".into();
                    }
                    _ => out.push_str("OK\r\n"),
                }
                w.write_all(out.as_bytes()).await.unwrap();
            }
        });
        (s, h)
    }

    #[tokio::test]
    async fn command_with_and_without_echo() {
        for echo in [true, false] {
            let (s, _h) = module(echo);
            let r = s.exec("AT+CSQ", Duration::from_secs(2)).await.unwrap();
            assert!(r.ok());
            assert_eq!(r.lines, vec!["+CSQ: 24,99"]);
            let r = s.exec("ATI", Duration::from_secs(2)).await.unwrap();
            assert!(r.ok() && r.lines.is_empty());
        }
    }

    #[tokio::test]
    async fn prompt_and_timeout() {
        let (s, _h) = module(true);
        let mut f = || Some("0011000B91".to_string());
        let r = s.exec_prompt("AT+CMGS=10", Duration::from_secs(2), Some(&mut f)).await.unwrap();
        assert!(r.prompted && r.ok());
        assert_eq!(r.lines, vec!["+CMGS: 7"]);
        let e = s.exec("AT+SLOW", Duration::from_millis(100)).await.unwrap_err();
        assert_eq!(e, Error::Timeout);
        // The session still works afterwards.
        assert!(s.exec("ATI", Duration::from_secs(2)).await.unwrap().ok());
    }

    #[tokio::test]
    async fn unsolicited_lines_and_close() {
        let (a, mut b) = duplex(1024);
        let s = Session::new(a);
        b.write_all(b"\r\n+CMTI: \"ME\",3\r\nRING\r\n").await.unwrap();
        assert_eq!(s.urc().await.as_deref(), Some("+CMTI: \"ME\",3"));
        assert_eq!(s.urc().await.as_deref(), Some("RING"));
        drop(b);
        s.wait_closed().await;
        assert_eq!(s.urc().await, None);
        assert!(matches!(s.exec("AT", Duration::from_secs(1)).await, Err(Error::Closed(_))));
    }

    #[test]
    fn prefixes() {
        assert_eq!(response_prefix("AT+CREG?"), "+CREG:");
        assert_eq!(response_prefix("at+qeng=\"servingcell\""), "+QENG:");
        assert_eq!(response_prefix("ATI"), "");
        assert!(looks_unsolicited("+CMTI: \"ME\",1", ""));
        assert!(!looks_unsolicited("+CREG: 0,1", "+CREG:"));
    }
}
