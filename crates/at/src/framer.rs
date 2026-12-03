/// One thing the framer recognised in the byte stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A complete, non-empty line without line terminators.
    Line(String),
    /// The "> " prompt that asks for SMS text / PDU.
    Prompt,
}

/// Guards against a port that streams binary data with no newlines.
const MAX_LINE: usize = 64 * 1024;

/// Splits a byte stream into lines and prompt events.
#[derive(Default)]
pub struct Framer {
    buf: Vec<u8>,
}

impl Framer {
    /// Consumes a chunk and calls `emit` for each recognised event.
    pub fn feed(&mut self, chunk: &[u8], mut emit: impl FnMut(Event)) {
        for &b in chunk {
            match b {
                b'\r' | b'\n' => {
                    if !self.buf.is_empty() {
                        emit(Event::Line(String::from_utf8_lossy(&self.buf).into_owned()));
                        self.buf.clear();
                    }
                }
                _ => {
                    self.buf.push(b);
                    // The SMS prompt is "> " with no line terminator after it.
                    if self.buf == b"> " {
                        self.buf.clear();
                        emit(Event::Prompt);
                        continue;
                    }
                    if self.buf.len() >= MAX_LINE {
                        emit(Event::Line(String::from_utf8_lossy(&self.buf).into_owned()));
                        self.buf.clear();
                    }
                }
            }
        }
    }

    /// Bytes received after the last line break (for diagnostics).
    pub fn pending(&self) -> String {
        String::from_utf8_lossy(&self.buf).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(chunks: &[&[u8]]) -> Vec<Event> {
        let mut f = Framer::default();
        let mut out = vec![];
        for c in chunks {
            f.feed(c, |e| out.push(e));
        }
        out
    }

    #[test]
    fn lines_and_prompt() {
        let l = |s: &str| Event::Line(s.into());
        assert_eq!(run(&[b"AT\r\r\nOK\r\n"]), vec![l("AT"), l("OK")]);
        assert_eq!(run(&[b"\r\n+CSQ: 2", b"4,99\r\n\r\nOK\n"]), vec![l("+CSQ: 24,99"), l("OK")]);
        assert_eq!(run(&[b"AT+CMGS=10\r\r\n> "]), vec![l("AT+CMGS=10"), Event::Prompt]);
        assert_eq!(run(&["中文\r".as_bytes()]), vec![l("中文")]);
    }
}
