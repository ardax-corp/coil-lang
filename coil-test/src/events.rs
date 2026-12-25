//! `--json`: NDJSON events on stdout, one object per line, flushed as they
//! happen so a reader can render progress live.

use std::fmt::Display;
use std::fmt::Write as _;
use std::io::Write as _;

use crate::coverage::json_str;

/// One event object, built field by field (`{"event":"…",…}`).
pub struct Event(String);

impl Event {
    pub fn new(kind: &str) -> Self {
        Event(String::from("{")).str("event", kind)
    }

    /// A plain object (nested in an event; no `event` key).
    pub fn object() -> Self {
        Event(String::from("{"))
    }

    /// A field whose value is already JSON text.
    pub fn raw(mut self, key: &str, json: &str) -> Self {
        if self.0.len() > 1 {
            self.0.push(',');
        }
        let _ = write!(self.0, "{}:{json}", json_str(key));
        self
    }

    pub fn str(self, key: &str, value: &str) -> Self {
        let v = json_str(value);
        self.raw(key, &v)
    }

    /// `null` for `None`.
    pub fn opt_str(self, key: &str, value: Option<&str>) -> Self {
        match value {
            Some(v) => self.str(key, v),
            None => self.raw(key, "null"),
        }
    }

    pub fn num(self, key: &str, value: impl Display) -> Self {
        self.raw(key, &value.to_string())
    }

    pub fn bool(self, key: &str, value: bool) -> Self {
        self.raw(key, if value { "true" } else { "false" })
    }

    /// The object as JSON text (no trailing newline).
    pub fn finish(mut self) -> String {
        self.0.push('}');
        self.0
    }

    /// Write the event as one line on stdout and flush it.
    pub fn emit(self) {
        let mut line = self.finish();
        line.push('\n');
        let mut out = std::io::stdout().lock();
        write_waiting(&mut out, line.as_bytes());
    }
}

/// Write all of `bytes`, waiting while the pipe is full. A test program
/// that opens a stream on stdout makes the descriptor it shares with the
/// harness non-blocking, and a write that fills a small pipe then stops
/// short with `WouldBlock`: the rest of the event must wait for the reader,
/// not go (#3650).
fn write_waiting(out: &mut impl std::io::Write, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        match out.write(bytes) {
            Ok(0) => return,
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => wait_writable(),
            Err(_) => return,
        }
    }
    loop {
        match out.flush() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => wait_writable(),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            _ => return,
        }
    }
}

/// Until stdout takes more.
fn wait_writable() {
    #[cfg(unix)]
    {
        let mut p = libc::pollfd { fd: 1, events: libc::POLLOUT, revents: 0 };
        // SAFETY: one pollfd on the stack.
        unsafe { libc::poll(&mut p, 1, 100) };
    }
    #[cfg(not(unix))]
    std::thread::sleep(std::time::Duration::from_millis(1));
}

/// `[a,b,…]` from JSON texts.
pub fn array(items: &[String]) -> String {
    format!("[{}]", items.join(","))
}

/// A harness error as an event.
pub fn emit_error(message: &str) {
    Event::new("error").str("message", message).emit();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_flat_objects() {
        let e = Event::new("file")
            .str("file", "tests/a \"b\".coil")
            .bool("ok", false)
            .num("n", 3)
            .opt_str("message", None)
            .raw(
                "cases",
                &array(&[Event::object().str("name", "t").finish()]),
            )
            .finish();
        assert_eq!(
            e,
            "{\"event\":\"file\",\"file\":\"tests/a \\\"b\\\".coil\",\"ok\":false,\"n\":3,\"message\":null,\"cases\":[{\"name\":\"t\"}]}"
        );
    }
}

#[cfg(test)]
mod write_tests {
    use super::write_waiting;

    /// Takes at most 3 bytes a call and refuses every other call, as a
    /// full non-blocking pipe does.
    struct Choppy {
        got: Vec<u8>,
        calls: usize,
    }

    impl std::io::Write for Choppy {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.calls += 1;
            if self.calls % 2 == 0 {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            let n = b.len().min(3);
            self.got.extend_from_slice(&b[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_full_pipe_waits_instead_of_cutting_the_event() {
        let mut w = Choppy { got: Vec::new(), calls: 0 };
        let line = b"{\"event\":\"summary\",\"passed\":12}\n";
        write_waiting(&mut w, line);
        assert_eq!(w.got, line);
    }
}
